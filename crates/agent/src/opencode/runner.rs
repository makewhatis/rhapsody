//! The opencode subprocess runner (STUDIO-902). Rhapsody-only.
//!
//! Owns one `opencode serve --pure` executor per turn (STUDIO-1208), with
//! authenticated private-loopback HTTP control and scoped pre-prompt SSE observation.
//! Completed parts retain the historical JSONL transcript and normalized [`crate::Event`].
//! It follows `crate::claude::runner`'s shape
//! deliberately — same process-group discipline, same `proctree::kill_tree` arming, same capped
//! stderr, same containment invariant — and departs from it only where the STUDIO-869 spike
//! measured a real difference:
//!
//! | | claude | opencode |
//! |---|---|---|
//! | prompt delivery | one stream-json message on stdin | host-issued HTTP request |
//! | child stdin | ⚠️ HELD OPEN as the INF-250 operator mailbox | ⚠️ **CLOSED at start** |
//! | turn end | a terminal `result` line | stop + root idle + prompt success |
//! | per-turn usage | authoritative, on the result line | per-STEP; the adapter SUMS |
//! | state directory | none | ⚠️ a PRIVATE `XDG_DATA_HOME` per session, or turns are LOST |
//! | billing guard | `apiKeySource == "none"` | none exists; see below |
//!
//! **stdin stays closed at start.** The legacy spike's argv/stdin contract is now
//! lowered into owned HTTP requests, without adding mid-turn steering. The
//! orchestrator queues messages durably and
//! prepends them to the next turn's prompt (STUDIO-1209), including a later ticket dispatch.
//! The receiver is left untouched here: consuming it without delivery would lose guidance.
//!
//! **No billing guard, on purpose.** Claude's guard exists to force subscription billing and is
//! verified from `apiKeySource` on each `system/init`; opencode emits no such signal and the entire
//! point of this backend is to bill a DIFFERENT provider deliberately. So the billing env scrub is
//! not applied here — scrubbing provider variables could silently unauthenticate a provider an
//! operator configured by environment. ⚠️ The TRACKER credential scrub still is, by name AND by
//! value, exactly as for claude (design §15.5): withholding the Linear key from the agent is not a
//! billing decision.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use rhapsody_core::Issue;
use rhapsody_provider_broker::BrokerTurnAttempt;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::claude::{
    TRACKER_ENV_VARS, append_compose_env, append_me_env, append_review_env, scrub_env,
    split_command,
};
use crate::harness::{
    EventFidelity, Harness, HarnessCapabilities, HarnessId, McpSandboxCoupling, Resume, Sandbox,
    StdinPolicy, Steering, ToolEventGranularity, ToolNaming, UsageDetail,
    check_brokered_opencode_controls,
};
use crate::opencode::args::{Config, build_args};
use crate::opencode::brokered::{
    BrokeredMaterial, CapabilityRedactor, InternalProviderId, build_brokered_args,
};
use crate::opencode::manager;
use crate::opencode::mcpinject::{
    SERVER_KEY, daemon_mcp_server, inject_daemon_mcp, rewrite_tool_names,
};
use crate::opencode::parse::{Failure, add_usage, classify};
use crate::opencode::probe;
use crate::opencode::resume::{self, ResumeDecision, ResumeRecord};
use crate::opencode::state::RunState;
use crate::proctree::{KillTreeOnDrop, kill_tree};
use crate::scratch::ScratchDir;
use crate::{
    AgentError, EVENT_NOTIFICATION, EVENT_SESSION_STARTED, EVENT_STARTUP_FAILED,
    EVENT_TURN_COMPLETED, EVENT_TURN_FAILED, Event, Session, TURN_FAILED, TURN_SUCCEEDED,
    TURN_TIMED_OUT, Transcript, TurnResult, Usage,
};

/// Mirrors the claude runner's bounds so a pathological stream is capped the same way on both.
const MAX_STDOUT_LINE: usize = 10 * 1024 * 1024;
const MAX_STDERR_CAPTURE: usize = 256 * 1024;
const READ_CHUNK: usize = 64 * 1024;
/// How many times one turn may start its executor. The runner reserves a free port and RELEASES it
/// for the executor to bind, so anything else (in the daemon: another turn's executor) can take it
/// in between; the losing executor then cannot serve this turn. Nothing has reached any session
/// before the listener is proven this turn's own, so a lost port is relaunched on a fresh one —
/// bounded, so an executor that never claims its port still fails the turn (STUDIO-1913).
const MAX_EXECUTOR_LAUNCHES: usize = 3;
const MAX_STDERR_MESSAGE: usize = 2048;
/// Bounds the final result text (the `HANDOFF:` marker is at the END, so the TAIL is kept).
const MAX_RESULT_TEXT: usize = 4096;

/// Prepended to the FIRST turn's prompt when the session was resumed from a retained directory
/// (STUDIO-1043), so the agent knows its prior investigation is intact and continues rather than
/// restarting. The session history itself is already open to it.
const RESUME_NOTE: &str = "[Resuming a cut-off attempt: this continues the same OpenCode session \
from a previous interrupted run of this ticket. Your earlier work and the session history are \
intact — continue from where you left off rather than starting over. If you had completed an \
investigation and recorded findings, act on them now.]";

/// Appended to [`RESUME_NOTE`] when the resumed turn's prompt is byte-identical to the last one the
/// session received in full, which is then NOT sent again (STUDIO-1374). Re-sending it on every
/// resumed attempt appended one whole copy per failed retry: STUDIO-1363's 113 retries left 113
/// copies in its session and the first working model call re-read ~921K tokens of them.
const RESUME_PROMPT_UNCHANGED: &str = "[Your task prompt is unchanged: it is the one already \
earlier in this session history, so it is not repeated here. Follow it.]";

/// The hex SHA-256 of a prompt as sent (after the tool-name rewrite), the identity a retained
/// session's last full prompt is compared by.
fn prompt_digest(prompt: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(prompt.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Builds opencode sessions.
pub struct Runner {
    cfg: Config,
    force_fresh: bool,
}

impl Runner {
    /// Materializes the zero-value defaults the config layer does not supply: an empty command
    /// becomes `"opencode"`, and a zero turn timeout becomes one hour.
    ///
    /// ⚠️ The turn-timeout default is deliberately the SAME materialization
    /// [`crate::claude::Runner::new`] does, because the value is reachable from config and the two
    /// backends must not read one operator input two different ways. `decode` defaults an ABSENT
    /// `opencode.turn_timeout_ms` to 3600000, but an EXPLICIT `0` (the natural way to write "no
    /// limit", and where a negative value also lands via `.max(0)` in the orchestrator's config
    /// mapping) arrives here as [`Duration::ZERO`] — which would make the turn deadline already
    /// expired when the `select!` is entered, killing every turn of every run and reporting it as
    /// `turn_timeout`.
    pub fn new(mut cfg: Config) -> Runner {
        if cfg.command.is_empty() {
            cfg.command = "opencode".to_string();
        }
        if cfg.turn_timeout.is_zero() {
            cfg.turn_timeout = Duration::from_secs(3600);
        }
        Runner {
            cfg,
            force_fresh: false,
        }
    }

    /// Resolves the private state directory for a dispatch of `issue`, preferring a session
    /// retained by a cut-off earlier attempt (STUDIO-1043).
    ///
    /// A matching record is adopted, and its opencode session id returned so the first turn can
    /// continue it (`-s <id>`). Otherwise `provision` makes a fresh directory — the cold start
    /// this backend has always done — and the reason a record was rejected is logged exactly once.
    ///
    /// The resume key is the harness-config model (`self.cfg.model`). A per-teammate `--model`
    /// override (`Session::set_model_override`, applied after this call) is deliberately NOT part
    /// of the key: the override changes the `-m` of the resumed turn, but opencode continues the
    /// session regardless, and folding an override in would make a teammate's own retry unable to
    /// resume itself.
    ///
    /// Returns the state, the session id to continue (empty for a cold start), the digest of the
    /// last prompt that session received in full (empty when unknown), whether it was adopted, and
    /// the scratch directory the adopted run used (STUDIO-1993), when the record names one.
    fn resolve_state(
        &self,
        workspace_path: &str,
        issue: &Issue,
        provision: impl FnOnce() -> Result<RunState, AgentError>,
    ) -> Result<(RunState, String, String, bool, Option<PathBuf>), AgentError> {
        if self.force_fresh {
            resume::discard(&self.cfg.state_root, &issue.identifier);
            return provision().map(|state| (state, String::new(), String::new(), false, None));
        }
        let now = Utc::now().timestamp_millis();
        match resume::select(
            &self.cfg.state_root,
            &issue.identifier,
            resume::HARNESS,
            &self.cfg.model,
            workspace_path,
            now,
        ) {
            ResumeDecision::Resume(rec) => {
                let state = RunState::adopt(PathBuf::from(&rec.dir))?;
                tracing::info!(
                    issue = %issue.identifier, session = %rec.session_id, dir = %rec.dir,
                    "opencode: resuming the retained session of a cut-off attempt"
                );
                let scratch = adopted_scratch(&self.cfg.scratch_root, &rec.scratch_dir);
                Ok((state, rec.session_id, rec.prompt_sha256, true, scratch))
            }
            ResumeDecision::Cold(reason) => {
                if !reason.is_empty() {
                    tracing::info!(
                        issue = %issue.identifier, reason = %reason,
                        "opencode: not resuming a previous attempt; starting a cold session"
                    );
                }
                provision().map(|state| (state, String::new(), String::new(), false, None))
            }
        }
    }

    /// The brokered preparation sequence (see [`start_brokered_session`]). Every refusal here is
    /// typed and happens before a credential could be read: brokered mode never reads one, and the
    /// version probe is credential-free.
    fn start_brokered(
        &self,
        workspace_path: &str,
        issue: Issue,
        transcript: Option<Transcript>,
    ) -> Result<Box<dyn Session>, AgentError> {
        if self.cfg.model.is_empty() {
            return Err(AgentError::Other(
                "opencode_model_missing: brokered mode requires an exact selected model"
                    .to_string(),
            ));
        }
        // The brokered compatibility row refuses unsupported agent/variant/approval knobs, a
        // non-empty extra_args, and a command that is not exactly one executable — all BEFORE any
        // probe or credential contact (`§9.2`).
        check_brokered_opencode_controls(
            &self.cfg.agent,
            &self.cfg.variant,
            self.cfg.auto_approve,
            &self.cfg.extra_args,
            &self.cfg.command,
        )
        .map_err(|e| AgentError::Other(format!("unsupported_brokered_opencode: {e}")))?;

        // A brokered command is exactly one executable; `split_command` must therefore yield no
        // embedded base arguments. Checked (not asserted) so the invariant is a typed refusal even
        // if the compatibility check above ever drifts.
        let (name, base_args) = split_command(&self.cfg.command)?;
        if !base_args.is_empty() {
            return Err(AgentError::Other(
                "unsupported_brokered_opencode: command must be exactly one executable".to_string(),
            ));
        }

        // The exact supported version is probed before anything is provisioned (`§9.1`). Unknown,
        // unparseable, or unreachable versions refuse with their own typed reason.
        probe::probe(&self.cfg.command)
            .map_err(|e| AgentError::Other(format!("{}: {}", e.reason(), e.message())))?;

        // A credential-FREE private state directory: no auth.json is created or copied. A retained
        // brokered session is resumed from its kept directory (STUDIO-1043), which likewise holds
        // no reusable credential — only what the per-turn capabilities left behind.
        let (state, resume_session, held_prompt, adopted, scratch) =
            self.resolve_state(workspace_path, &issue, || {
                RunState::provision_brokered(
                    &self.cfg.state_root,
                    &issue.identifier,
                    &self.cfg.workspace_root,
                )
            })?;
        // A fresh brokered provision creates it; an adopted one may predate it.
        state.ensure_config_dir()?;
        let provider_id = InternalProviderId::generate()?;

        Ok(Box::new(OpencodeSession {
            cfg: self.cfg.clone(),
            cmd_name: name,
            cmd_args: base_args,
            ws_path: workspace_path.to_string(),
            issue,
            state,
            config_path: String::new(),
            brokered: Some(BrokeredParams {
                provider_id,
                model: self.cfg.model.clone(),
                command: self.cfg.command.clone(),
            }),
            session_id: Mutex::new(resume_session),
            held_prompt: Mutex::new(held_prompt),
            turn_n: AtomicI64::new(0),
            transcript: Mutex::new(transcript),
            transcript_warned: AtomicBool::new(false),
            run_id: AtomicI64::new(0),
            review_head: Mutex::new(String::new()),
            model_override: Mutex::new(crate::ModelOverride::default()),
            onepassword_token: Mutex::new(None),
            github_auth: Mutex::new(None),
            poisoned: AtomicBool::new(false),
            adopted,
            last_turn_failed: AtomicBool::new(false),
            auth_failed: AtomicBool::new(false),
            manager: None,
            account_oauth: std::sync::OnceLock::new(),
            scratch: Mutex::new(None),
            adopted_scratch: Mutex::new(scratch),
        }))
    }
}

/// One brokered session's non-secret, per-session invariants (PB6): the internal provider id stable
/// for this session, the resolved exact model, and the trusted single-executable command whose
/// version is re-probed before every turn.
struct BrokeredParams {
    provider_id: InternalProviderId,
    model: String,
    command: String,
}

/// Holds one turn's live [`TurnAccess`] and pins its revocation ordering. Declared AFTER the turn's
/// `KillTreeOnDrop`, so a cancelled turn drops this first: the capability is revoked before
/// process-tree teardown can block. The explicit [`BrokerTurnGuard::finish`]/[`BrokerTurnGuard::revoke`]
/// calls pin the same ordering on the normal path.
struct BrokerTurnGuard {
    access: Option<rhapsody_provider_broker::TurnAccess>,
}

impl BrokerTurnGuard {
    /// Declare normal completion. The following drop finalizes the receipt as `completed`.
    fn finish(&mut self) {
        if let Some(access) = self.access.take() {
            access.finish();
        }
    }

    /// Revoke the capability now (turn error, timeout, or Stop) rather than waiting for drop.
    fn revoke(&mut self) {
        drop(self.access.take());
    }
}

impl Drop for BrokerTurnGuard {
    fn drop(&mut self) {
        // A guard dropped without an explicit finish/revoke (a cancelled future) still revokes.
        self.revoke();
    }
}

/// One turn's teardown, owning its capability guard and its process-tree guard. Its [`Drop`]
/// delegates to [`teardown_turn`], which revokes the capability BEFORE the process-tree kill can
/// block (`§9.4`) — a property pinned by a unit test, not by the field declaration order a comment
/// used to describe (the old code's two `let` bindings could be reordered with every test green).
struct TurnTeardown {
    access: BrokerTurnGuard,
    tree: KillTreeOnDrop,
}

impl TurnTeardown {
    /// Declare normal completion. The following drop finalizes the receipt as `completed`.
    fn finish(&mut self) {
        self.access.finish();
    }

    /// Revoke the capability now (turn error, timeout, or Stop) rather than waiting for drop.
    fn revoke(&mut self) {
        self.access.revoke();
    }

    /// Stand the process-tree kill down once the child has been reaped (the normal path).
    fn disarm_tree(&mut self) {
        self.tree.disarm();
    }
}

impl Drop for TurnTeardown {
    fn drop(&mut self) {
        // Take both guards out and run them through the one ordering function, so the
        // revoke-then-kill order is a tested property rather than an implicit field-drop order.
        let access = std::mem::replace(&mut self.access, BrokerTurnGuard { access: None });
        let tree = std::mem::replace(&mut self.tree, KillTreeOnDrop::new(0));
        teardown_turn(|| drop(access), || drop(tree));
    }
}

/// Runs the two teardown actions in the pinned order (`§9.4`): revoke the turn capability FIRST,
/// then tear down the process tree. [`KillTreeOnDrop`]'s kill shells out to `ps` and can block for
/// the sweep's whole bounded budget; a capability left live across that window is replayable. Kept a
/// pure function so a unit test can pin the order with two recording closures — swapping the two
/// lines reds the test and flips the production order, because [`TurnTeardown::drop`] delegates here.
fn teardown_turn(revoke: impl FnOnce(), kill_tree: impl FnOnce()) {
    revoke();
    kill_tree();
}

/// Prepares a BROKERED OpenCode session (STUDIO-1001 / PB6).
///
/// Fail-closed ordering, all before any credential contact: unsupported brokered knobs refuse, then
/// the exact supported OpenCode version is probed, then a credential-free private state directory
/// (no `auth.json`) is provisioned and the per-session internal provider id is minted. The returned
/// session consumes a per-turn `BrokerTurnAttempt` through [`Session::run_turn_brokered`].
pub async fn start_brokered_session(
    cfg: Config,
    workspace_path: &str,
    issue: Issue,
    transcript: Option<Transcript>,
) -> Result<Box<dyn Session>, AgentError> {
    Runner::new(cfg).start_brokered(workspace_path, issue, transcript)
}

/// opencode's declared capabilities, each matching what this file actually does and what the
/// STUDIO-869 spike measured, never the CLI's documentation.
///
/// * `events` / `tool_naming` — `[RAN]`: typed `read`/`edit`/`bash` tool events (so `FileLevel`,
///   the granularity codex cannot reach), and `symphony_symphony_state` in
///   `harness/harness-spike/opencode/happy.jsonl` (so `ServerUnderscoreTool`).
/// * `steering: BetweenTurns` — stdin is closed at start; there is no mid-turn channel (module doc).
/// * `resume: Protocol` — verify/get the retained ID before the next HTTP prompt.
///   The pinned credential-free canary proves same-ID continuation across executors.
/// * `mcp: true` — `[RAN]`, the daemon's own tool was called in the happy capture.
/// * `sandbox: None` — opencode has permission approval (`--auto`), not a sandbox mode or a tool
///   allowlist, so neither existing variant describes it and `None` is the honest value. The
///   mcp/sandbox exclusivity that `crate::harness` defers to slice 5 is a codex constraint and does
///   not apply: this harness honours both at once, as the capture proves.
/// * `usage: TokensAndCost` — `[RAN]` `step_finish.part.cost` alongside a full token breakdown.
///   The adapter sums per-step cost into `Event::cost_usd` for USD accounting (STUDIO-1124).
/// * `budgets: false` — the turn deadline below is the daemon's, not a CLI-enforced budget;
///   opencode has no budget flag at all (design §7.2).
/// * `stdin: ClosedAtStart` — the measured difference from claude (module doc).
pub(crate) const CAPABILITIES: HarnessCapabilities = HarnessCapabilities {
    events: EventFidelity::Structured {
        tool_level: ToolEventGranularity::FileLevel,
    },
    steering: Steering::BetweenTurns,
    resume: Resume::Protocol,
    mcp: true,
    sandbox: Sandbox::None,
    mcp_sandbox: McpSandboxCoupling::Independent,
    usage: UsageDetail::TokensAndCost,
    budgets: false,
    tool_naming: ToolNaming::ServerUnderscoreTool,
    stdin: StdinPolicy::ClosedAtStart,
};

impl Runner {
    fn start_manager_session_in(
        &self,
        req: crate::manager::ManagerSessionStart,
        issue: Issue,
        transcript: Option<Transcript>,
        real_home: String,
    ) -> Result<Box<dyn Session>, AgentError> {
        use std::os::unix::fs::DirBuilderExt;
        if req.model.is_empty() {
            return Err(AgentError::Other(
                "manager_model_missing: OpenCode requires an explicit model".to_string(),
            ));
        }
        let (name, base_args) = split_command(&self.cfg.command)?;
        if base_args.iter().any(|arg| arg == "--auto") {
            return Err(AgentError::InvalidCommand);
        }
        rhapsody_workspace::validate_launch(&self.cfg.workspace_root, &req.cwd, &req.cwd)
            .map_err(|e| AgentError::Other(e.to_string()))?;
        let operator_auth = if self.cfg.auth_source.is_empty() {
            manager::operator_auth_path().ok_or_else(|| {
                AgentError::AuthFailed(
                    "operator has no OpenAI login; run opencode auth login".to_string(),
                )
            })?
        } else {
            PathBuf::from(&self.cfg.auth_source)
        };
        // Credential-free provisioning: never use provision_legacy, which copies every provider
        // and leaves refresh enabled. RunState's drop cleans up even a half-built manager tree.
        let state = RunState::provision_brokered(
            &self.cfg.state_root,
            &issue.identifier,
            &self.cfg.workspace_root,
        )?;
        let home = state.xdg_data_home().join("home");
        let xdg = state.xdg_data_home().join("xdg");
        for dir in [
            &home,
            &xdg,
            &xdg.join("config"),
            &xdg.join("data"),
            &xdg.join("cache"),
            &xdg.join("state"),
        ] {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(dir)
                .map_err(|e| AgentError::Other(format!("manager_private_dir_failed: {e}")))?;
        }
        manager::seed_manager_catalogue(Path::new(&real_home), &xdg.join("cache"))?;
        manager::seed_manager_credential(&operator_auth, &xdg.join("data"))?;
        let mut cfg = self.cfg.clone();
        cfg.model = req.model;
        cfg.variant = req.effort;
        if req.run_timeout_ms > 0 {
            cfg.turn_timeout = Duration::from_millis(req.run_timeout_ms);
        }
        Ok(Box::new(OpencodeSession {
            cfg,
            cmd_name: name,
            cmd_args: base_args,
            ws_path: req.cwd,
            issue,
            state,
            config_path: String::new(),
            brokered: None,
            session_id: Mutex::new(String::new()),
            held_prompt: Mutex::new(String::new()),
            turn_n: AtomicI64::new(0),
            transcript: Mutex::new(transcript),
            transcript_warned: AtomicBool::new(false),
            run_id: AtomicI64::new(0),
            review_head: Mutex::new(String::new()),
            model_override: Mutex::new(crate::ModelOverride::default()),
            onepassword_token: Mutex::new(None),
            github_auth: Mutex::new(None),
            poisoned: AtomicBool::new(false),
            adopted: false,
            last_turn_failed: AtomicBool::new(false),
            auth_failed: AtomicBool::new(false),
            manager: Some(ManagerParams {
                real_home,
                home,
                xdg,
            }),
            account_oauth: std::sync::OnceLock::new(),
            scratch: Mutex::new(None),
            adopted_scratch: Mutex::new(None),
        }))
    }
}

impl Harness for Runner {
    fn id(&self) -> HarnessId {
        HarnessId::Opencode
    }

    fn capabilities(&self) -> &HarnessCapabilities {
        &CAPABILITIES
    }

    /// The configured `opencode` command (default `"opencode"`), the subject of the pre-dispatch CLI
    /// version gate (STUDIO-1468): every mode drives the pinned 1.18.30 HTTP API, not only the
    /// brokered path that already probes it.
    fn cli_command(&self) -> Option<String> {
        Some(self.cfg.command.clone())
    }

    /// The manager uses the ordinary stream runner with a separate, daemon-controlled posture.
    /// Its credential can never refresh, retry from a copy, or survive the run for resume.
    fn start_manager_session(
        &self,
        req: crate::manager::ManagerSessionStart,
        issue: Issue,
        transcript: Option<Transcript>,
    ) -> Result<Box<dyn Session>, AgentError> {
        let real_home = std::env::var("HOME")
            .ok()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| {
                AgentError::Other(
                    "manager_home_missing: daemon HOME is required for the manager MCP server"
                        .to_string(),
                )
            })?;
        self.start_manager_session_in(req, issue, transcript, real_home)
    }

    /// The brokered materialization (PB7, STUDIO-1002): provision a credential-FREE run state and a
    /// managed session whose turns mint a per-turn capability from the broker attempt. This is the
    /// one entry point a prepared provider dispatch uses; it never reads a harness-native credential.
    fn start_brokered_session(
        &self,
        workspace_path: &str,
        issue: Issue,
        transcript: Option<Transcript>,
    ) -> Result<Box<dyn Session>, AgentError> {
        self.start_brokered(workspace_path, issue, transcript)
    }
}

#[async_trait]
impl crate::Runner for Runner {
    async fn start_fresh_session(
        &self,
        workspace_path: &str,
        issue: Issue,
        transcript: Option<Transcript>,
    ) -> Result<Box<dyn Session>, AgentError> {
        let fresh = Runner {
            cfg: self.cfg.clone(),
            force_fresh: true,
        };
        fresh.start_session(workspace_path, issue, transcript).await
    }
    /// ⚠️ Provisions the session's private state directory BEFORE returning, so a missing
    /// credential is refused here — at dispatch, with a message naming the fix — rather than
    /// surfacing mid-turn as a 401 indistinguishable from a real provider problem. This is the
    /// "fail loudly and early" path this backend has until slice 5's refusal path exists.
    async fn start_session(
        &self,
        workspace_path: &str,
        issue: Issue,
        transcript: Option<Transcript>,
    ) -> Result<Box<dyn Session>, AgentError> {
        let (name, base_args) = split_command(&self.cfg.command)?;
        // A retained session is resumed from its kept directory; otherwise a fresh one is
        // provisioned, refusing a missing credential before anything is spawned.
        let (state, resume_session, held_prompt, adopted, scratch) =
            self.resolve_state(workspace_path, &issue, || {
                RunState::provision_legacy(
                    &self.cfg.state_root,
                    &self.cfg.auth_source,
                    &issue.identifier,
                    &self.cfg.workspace_root,
                )
            })?;
        // ⚠️ An adopted directory's `auth.json` is a copy taken when it was FIRST provisioned — up
        // to an hour of retries earlier. An operator who has since re-run `opencode auth login`
        // only updated their own file, so the copy is re-seeded from it now, before anything spawns
        // (STUDIO-1118). Without this a resumed run keeps 401ing on the stale login however often
        // the operator logs in. Only when the operator's login is the NEWER of the two, though: a
        // copy opencode refreshed in place holds the rotated token, and clobbering it with the
        // operator's older one would replay a spent refresh token (`legacy_login_is_newer`).
        if adopted && !state.legacy_login_is_newer(&self.cfg.auth_source) {
            tracing::info!(
                issue = %issue.identifier,
                "opencode: kept the resumed session's own auth.json; it is not older than the \
                 operator's login"
            );
        } else if adopted {
            match state.reseed_legacy(&self.cfg.auth_source) {
                Ok(r) => tracing::info!(
                    issue = %issue.identifier, changed = r.changed(),
                    before = %r.before_prefix(), after = %r.after_prefix(),
                    "opencode: re-seeded the resumed session's auth.json from the operator's login"
                ),
                Err(e) => {
                    // `adopt` does not mark the directory kept; keep it so this refusal does not
                    // delete the very session the next dispatch would resume.
                    state.keep();
                    return Err(e);
                }
            }
        }

        // MCP injection is best-effort, exactly as it is for claude: on any failure the run
        // proceeds without the daemon's server rather than not running at all.
        let mut config_path = String::new();
        if self.cfg.inject_mcp {
            match inject_daemon_mcp(
                state.xdg_data_home(),
                workspace_path,
                &self.cfg.daemon_bin,
                &self.cfg.workflow_path,
            ) {
                Ok(Some(path)) => config_path = path.to_string_lossy().into_owned(),
                Ok(None) => tracing::warn!(
                    issue = %issue.identifier,
                    "mcp injection: the workspace already defines a `symphony` MCP server; keeping theirs"
                ),
                Err(e) => tracing::warn!(
                    issue = %issue.identifier, err = %e,
                    "mcp injection failed; proceeding without the daemon's MCP server"
                ),
            }
        }

        Ok(Box::new(OpencodeSession {
            cfg: self.cfg.clone(),
            cmd_name: name,
            cmd_args: base_args,
            ws_path: workspace_path.to_string(),
            issue,
            state,
            config_path,
            brokered: None,
            session_id: Mutex::new(resume_session),
            held_prompt: Mutex::new(held_prompt),
            turn_n: AtomicI64::new(0),
            transcript: Mutex::new(transcript),
            transcript_warned: AtomicBool::new(false),
            run_id: AtomicI64::new(0),
            review_head: Mutex::new(String::new()),
            model_override: Mutex::new(crate::ModelOverride::default()),
            onepassword_token: Mutex::new(None),
            github_auth: Mutex::new(None),
            poisoned: AtomicBool::new(false),
            adopted,
            last_turn_failed: AtomicBool::new(false),
            auth_failed: AtomicBool::new(false),
            manager: None,
            account_oauth: std::sync::OnceLock::new(),
            scratch: Mutex::new(None),
            adopted_scratch: Mutex::new(scratch),
        }))
    }
}

/// Validates a resume record's scratch directory (STUDIO-1993): it must be a direct child of the
/// configured scratch root and still exist. A hand-edited or corrupt record must never be able to
/// point the cleanup at an arbitrary path, so anything else is refused and the resumed run provisions
/// a fresh scratch directory instead.
fn adopted_scratch(root: &str, rec_dir: &str) -> Option<PathBuf> {
    if root.is_empty() || rec_dir.is_empty() {
        return None;
    }
    let dir = PathBuf::from(rec_dir);
    if dir.parent() == Some(Path::new(root)) && dir.is_dir() {
        Some(dir)
    } else {
        tracing::warn!(
            dir = %dir.display(), root,
            "opencode: a retained-session record names a scratch directory outside the scratch \
             root; refusing to adopt it"
        );
        None
    }
}

/// One live opencode conversation for one issue.
struct OpencodeSession {
    cfg: Config,
    cmd_name: String,
    cmd_args: Vec<String>,
    ws_path: String,
    issue: Issue,
    /// The private `XDG_DATA_HOME` for this session. Dropping the session removes it.
    state: RunState,
    /// The injected `OPENCODE_CONFIG` path; empty when nothing was injected.
    config_path: String,
    /// `Some` for a brokered session (PB6), `None` for the legacy native-login path. An explicit
    /// provider selects brokered mode; a legacy run always selects legacy — the two never infer
    /// their behavior from an empty path (`§9.1`).
    brokered: Option<BrokeredParams>,
    /// opencode's `ses_…` id, captured from the first line that carries one.
    session_id: Mutex<String>,
    /// [`prompt_digest`] of the last prompt this session is known to have received IN FULL, empty
    /// when none is (STUDIO-1374). Seeded from an adopted record, updated by every turn that sent a
    /// full prompt opencode then reported on, and written back into the resume record, so a resumed
    /// turn whose prompt is unchanged sends only the resume note.
    held_prompt: Mutex<String>,
    turn_n: AtomicI64,
    transcript: Mutex<Option<Transcript>>,
    transcript_warned: AtomicBool,
    run_id: AtomicI64,
    review_head: Mutex<String>,
    model_override: Mutex<crate::ModelOverride>,
    /// The 1Password service-account token for this run (STUDIO-1584), set once by the worker via
    /// [`Session::set_onepassword_token`] before the first turn; `None` for every project that binds
    /// no credential. Injected as `OP_SERVICE_ACCOUNT_TOKEN` into the executor child env only —
    /// never logged, never recorded. Behind a `Mutex` for the same reason `review_head` is.
    onepassword_token: Mutex<Option<String>>,
    github_auth: Mutex<Option<Arc<rhapsody_workspace::github::RunAuth>>>,
    /// Set when a re-probe between turns finds the command changed: the already prepared session is
    /// dropped (its state removed) and every later turn refuses before minting or spawning (`§9.1`).
    poisoned: AtomicBool,
    /// Whether this session was adopted from a retained record (`resolve_state`). An adopted session
    /// that ends BEFORE its first turn leaves the retained directory and record untouched rather than
    /// deleting the very session the resume feature exists to keep (STUDIO-1043).
    adopted: bool,
    /// Whether the most recent turn ended in a retryable failure (STUDIO-1043). Set `true` as a
    /// turn begins and cleared only on the successful return, so every early return and a cancelled
    /// future leave it set. [`OpencodeSession::end_of_run`] retains the state directory and writes
    /// the resume record when it is set, and cleans up when it is not.
    last_turn_failed: AtomicBool,
    /// Whether the most recent LEGACY turn ended in an in-band credential rejection
    /// ([`Failure::is_auth`], STUDIO-1118). Cleared as every turn begins; read by
    /// [`OpencodeSession::run_turn_legacy`] to decide between one re-seeded retry and the
    /// auth-needed outcome.
    auth_failed: AtomicBool,
    /// Manager-only environment and private dirs; never participates in legacy retry/resume.
    manager: Option<ManagerParams>,
    /// Kind read from this session's selected-provider login once, before its first turn.
    account_oauth: std::sync::OnceLock<Option<bool>>,
    /// This run's private scratch directory (STUDIO-1993), provisioned lazily on the first turn once
    /// the run id is known, or adopted from a resumed session's record. Removed at run end unless
    /// retained for a resume. `None` when the feature is off.
    scratch: Mutex<Option<ScratchDir>>,
    /// The scratch tree a resumed session's record named, adopted (and renamed to this run's id) on
    /// the first turn. `None` for a fresh run or a record that named no scratch directory.
    adopted_scratch: Mutex<Option<PathBuf>>,
}

struct ManagerParams {
    real_home: String,
    home: PathBuf,
    xdg: PathBuf,
}

impl OpencodeSession {
    /// A poisoned lock is recovered from rather than propagated: a panic in another thread must not
    /// turn into a panic here, on a production path. Mirrors the claude session's handling.
    fn locked_session_id(&self) -> std::sync::MutexGuard<'_, String> {
        self.session_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn locked_held_prompt(&self) -> std::sync::MutexGuard<'_, String> {
        self.held_prompt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn locked_review_head(&self) -> std::sync::MutexGuard<'_, String> {
        self.review_head
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn locked_model_override(&self) -> std::sync::MutexGuard<'_, crate::ModelOverride> {
        self.model_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// This turn's config, with the routed teammate's profile model/effort applied (STUDIO-868).
    /// An empty override field inherits the installation-wide value, so a teammate whose profile
    /// names neither produces a byte-identical argv.
    ///
    /// `effort` maps onto opencode's `--variant`, its provider-specific reasoning-effort knob —
    /// the counterpart of `claude --effort`, under a different flag name.
    fn turn_cfg(&self) -> Config {
        let over = self.locked_model_override().clone();
        let mut cfg = self.cfg.clone();
        if !over.model.is_empty() {
            cfg.model = over.model;
        }
        if !over.effort.is_empty() {
            cfg.variant = over.effort;
        }
        cfg
    }

    /// Names whose model a turn ran on, for a failure that the CLI's own stderr attributes to
    /// nobody. Empty for every run with no override — see the claude session's equivalent.
    fn model_attribution(&self) -> String {
        let over = self.locked_model_override();
        if over.is_empty() || over.identity.is_empty() {
            return String::new();
        }
        format!(
            "{}'s profile asked for model={:?} effort={:?}: ",
            over.identity, over.model, over.effort
        )
    }

    fn tee_stdout(&self, line: &[u8]) {
        let mut guard = self
            .transcript
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(t) = guard.as_mut()
            && let Some(w) = t.stdout.as_mut()
            && (w.write_all(line).is_err() || w.write_all(b"\n").is_err())
        {
            drop(guard);
            self.warn_transcript_once();
        }
    }

    fn tee_stderr(&self, chunk: &[u8]) {
        let mut guard = self
            .transcript
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(t) = guard.as_mut()
            && let Some(w) = t.stderr.as_mut()
            && w.write_all(chunk).is_err()
        {
            drop(guard);
            self.warn_transcript_once();
        }
    }

    fn warn_transcript_once(&self) {
        if !self.transcript_warned.swap(true, Ordering::SeqCst) {
            tracing::warn!(
                issue = %self.issue.identifier,
                "transcript write failed; continuing without local raw logging"
            );
        }
    }

    /// The end-of-run disposition of the private state directory (STUDIO-1043).
    ///
    /// A run whose last turn FAILED (or that was cancelled) retains its directory and records the
    /// session for the next dispatch; a run whose last turn succeeded — or a FRESH run that never ran
    /// a turn — removes the directory and clears any record, exactly as before. An ADOPTED session
    /// that ends before its first turn (a launch refusal, a daemon shutdown between dispatch and the
    /// first turn) is the one case that does neither: it keeps the retained directory and the record
    /// exactly as they were, because deleting them would throw away the session this feature exists
    /// to keep. Called from [`Session::stop`] on the normal path and from [`Drop`] on cancellation.
    fn end_of_run(&self) {
        if self.manager.is_some() {
            self.state.cleanup();
            self.finish_scratch(false);
            return;
        }
        let ran_a_turn = self.turn_n.load(Ordering::SeqCst) > 0;
        if ran_a_turn && self.last_turn_failed.load(Ordering::SeqCst) {
            self.persist_resume();
        } else if self.adopted && !ran_a_turn {
            // `adopt` does not mark the directory kept, so mark it here or `Drop` (which also runs
            // this method) would remove it after this returns.
            self.state.keep();
        } else {
            self.state.cleanup();
            resume::clear(&self.cfg.state_root, &self.issue.identifier);
        }
        // The scratch directory follows the state directory (STUDIO-1993): kept with a retained
        // session, removed otherwise. A kept tree is named by the resume record so the resumed run
        // adopts and eventually removes it.
        self.finish_scratch(self.state.is_kept());
    }

    /// Provisions (or adopts) this run's scratch directory and returns its path (STUDIO-1993). Off
    /// when no scratch root is configured or no run id is known yet.
    fn scratch_path(&self) -> Option<PathBuf> {
        let mut guard = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            let run_id = self.run_id.load(Ordering::SeqCst);
            let adopted = self
                .adopted_scratch
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            *guard = match adopted {
                Some(old) => ScratchDir::adopt_renamed(&self.cfg.scratch_root, run_id, &old),
                None => ScratchDir::provision(&self.cfg.scratch_root, run_id),
            };
        }
        guard.as_ref().map(|s| s.path().to_path_buf())
    }

    /// The end-of-run disposition of the scratch directory: keep it (a retained session's tree,
    /// removed when the resume ends) or remove it now. Idempotent — the `stop` and `Drop` paths both
    /// reach it, and the second pass finds nothing to do.
    fn finish_scratch(&self, keep: bool) {
        let taken = self
            .scratch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        // Dropping `dir` removes the directory unless it was kept.
        if let Some(dir) = taken
            && keep
        {
            dir.keep();
        }
    }

    /// Writes the resume record for this issue and marks the state directory retained. Best-effort:
    /// a write failure logs and lets the directory be removed rather than leaking one that nothing
    /// can find. Idempotent, so the `stop` path and the `Drop` path can both reach it.
    fn persist_resume(&self) {
        if self.state.is_kept() {
            return;
        }
        let session_id = self.locked_session_id().clone();
        let dir = self.state.xdg_data_home().to_path_buf();
        if session_id.is_empty() || !dir.is_dir() {
            return;
        }
        let scratch_dir = self
            .scratch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|s| s.path().to_string_lossy().into_owned())
            .unwrap_or_default();
        let rec = ResumeRecord {
            harness: resume::HARNESS.to_string(),
            model: self.cfg.model.clone(),
            workspace: self.ws_path.clone(),
            session_id,
            dir: dir.to_string_lossy().into_owned(),
            scratch_dir,
            saved_at_ms: Utc::now().timestamp_millis(),
            prompt_sha256: self.locked_held_prompt().clone(),
        };
        match resume::save(&self.cfg.state_root, &self.issue.identifier, &rec) {
            Ok(()) => self.state.keep(),
            Err(e) => tracing::warn!(
                issue = %self.issue.identifier, err = %e,
                "opencode: could not record the session for resume; its state directory will be \
                 removed rather than left unreachable"
            ),
        }
    }
}

impl Drop for OpencodeSession {
    fn drop(&mut self) {
        // A cancelled run (an operator Stop, or a daemon shutdown dropping the worker future) never
        // reaches `stop`, so the retention decision is repeated here (STUDIO-1043). A run that
        // completed a successful turn already cleaned up in `stop`; `persist_resume`'s idempotence
        // and `cleanup`'s make the second pass a no-op for it.
        self.end_of_run();
    }
}

#[async_trait]
impl Session for OpencodeSession {
    fn reset_conversation(&self) -> Result<(), AgentError> {
        self.locked_session_id().clear();
        // A new conversation holds no prompt yet.
        self.locked_held_prompt().clear();
        self.turn_n.store(0, Ordering::SeqCst);
        Ok(())
    }
    fn resume_from(&self, thread_id: &str) -> Result<(), AgentError> {
        if thread_id.is_empty() || *self.locked_session_id() != thread_id {
            return Err(AgentError::ResumeUnavailable);
        }
        Ok(())
    }

    fn retain_for_limit(&self) {
        self.last_turn_failed.store(true, Ordering::SeqCst);
        self.persist_resume();
    }
    fn account_oauth(&self) -> Option<bool> {
        self.account_oauth.get().copied().flatten()
    }
    fn id(&self) -> String {
        format!(
            "{}-{}",
            self.locked_session_id(),
            self.turn_n.load(Ordering::SeqCst)
        )
    }

    fn thread_id(&self) -> String {
        self.locked_session_id().clone()
    }

    fn set_run_id(&self, id: i64) {
        self.run_id.store(id, Ordering::SeqCst);
    }

    fn set_review_head(&self, sha: &str) {
        *self.locked_review_head() = sha.to_string();
    }

    fn set_model_override(&self, over: crate::ModelOverride) {
        *self.locked_model_override() = over;
    }

    /// Stores the 1Password service-account token for this run (STUDIO-1584), applied to the child
    /// env by [`crate::onepassword::append_onepassword_env`] every turn. `None` means the project
    /// binds no credential; biometric unlock is still disabled so an unbound `op` call fails fast.
    fn set_onepassword_token(&self, token: Option<String>) {
        *self
            .onepassword_token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = token;
    }

    fn set_github_auth(&self, auth: Option<Arc<rhapsody_workspace::github::RunAuth>>) {
        if self.manager.is_none() {
            *self.github_auth.lock().unwrap_or_else(|e| e.into_inner()) = auth;
        }
    }

    /// Releases the session's private state directory. Unlike claude's no-op `stop`, this backend
    /// really does hold a resource past the turn — but a run that ended in a retryable failure
    /// KEEPS it and records the session, so the next dispatch of the same issue resumes rather than
    /// starting cold (STUDIO-1043). A run whose last turn succeeded (including one that resumed)
    /// cleans up as before.
    async fn stop(&self) -> Result<(), AgentError> {
        self.end_of_run();
        Ok(())
    }

    async fn run_turn(
        &self,
        prompt: &str,
        attempt: Option<i64>,
        messages: Option<&mut mpsc::Receiver<String>>,
        on_event: &(dyn Fn(Event) + Send + Sync),
    ) -> (TurnResult, Option<AgentError>) {
        self.run_turn_entry(prompt, attempt, messages, on_event, None)
            .await
    }

    /// A brokered turn: see [`Session::run_turn_brokered`]. A brokered session requires its
    /// per-turn attempt — a missing one refuses rather than silently running an unbrokered child.
    async fn run_turn_brokered(
        &self,
        prompt: &str,
        attempt: Option<i64>,
        messages: Option<&mut mpsc::Receiver<String>>,
        on_event: &(dyn Fn(Event) + Send + Sync),
        broker: Option<BrokerTurnAttempt>,
    ) -> (TurnResult, Option<AgentError>) {
        self.run_turn_entry(prompt, attempt, messages, on_event, broker)
            .await
    }
}

impl OpencodeSession {
    /// Where both trait entry points land. A brokered session runs its turn as-is; a legacy one goes
    /// through [`OpencodeSession::run_turn_legacy`], which owns the credential-rejection outcome.
    async fn run_turn_entry(
        &self,
        prompt: &str,
        attempt: Option<i64>,
        messages: Option<&mut mpsc::Receiver<String>>,
        on_event: &(dyn Fn(Event) + Send + Sync),
        broker: Option<BrokerTurnAttempt>,
    ) -> (TurnResult, Option<AgentError>) {
        // A session adopted from a retained record (STUDIO-1043) seeds `session_id`, so its FIRST
        // turn continues the recorded id and is told it is resuming. Decided once here, so the
        // legacy path's immediate auth retry of that same turn is told too.
        let resume_note = self.turn_n.load(Ordering::SeqCst) == 0 && !self.thread_id().is_empty();
        if self.brokered.is_some() || self.manager.is_some() {
            return self
                .run_turn_inner(prompt, attempt, messages, on_event, broker, resume_note)
                .await;
        }
        drop(broker);
        self.run_turn_legacy(prompt, attempt, messages, on_event, resume_note)
            .await
    }

    /// One LEGACY turn, plus the credential-rejection outcome (STUDIO-1118).
    ///
    /// A turn the provider refuses for its credential ([`Failure::is_auth`]) is not an ordinary
    /// failure: retrying it on the same `auth.json` fails identically, and before this the daemon
    /// did exactly that every few minutes for an hour. Instead the run directory is re-seeded from
    /// the operator's login, and then:
    ///
    /// - the copy CHANGED (the operator has logged in since it was taken) ⇒ the turn is retried
    ///   ONCE, immediately, on the fresh login;
    /// - the copy is byte-IDENTICAL to the one just rejected (by SHA-256 digest), or the immediate
    ///   retry is rejected too, or the source is gone ⇒ [`AgentError::AuthNeeded`], with a WARN. No
    ///   retry can help until a human runs `opencode auth login`, and the orchestrator holds the
    ///   issue for them rather than scheduling one.
    ///
    /// Only digest prefixes are ever logged; the credential's contents never are.
    async fn run_turn_legacy(
        &self,
        prompt: &str,
        attempt: Option<i64>,
        mut messages: Option<&mut mpsc::Receiver<String>>,
        on_event: &(dyn Fn(Event) + Send + Sync),
        resume_note: bool,
    ) -> (TurnResult, Option<AgentError>) {
        let (tr, err) = self
            .run_turn_inner(
                prompt,
                attempt,
                messages.as_deref_mut(),
                on_event,
                None,
                resume_note,
            )
            .await;
        if !self.auth_failed.load(Ordering::SeqCst) {
            return (tr, err);
        }
        // Unlike adopting a retained directory, this re-seed deliberately skips the mtime guard: the
        // copy in the directory is the one the provider just rejected, so a "newer" copy is no
        // reason to keep it. Only the digest comparison below decides whether a retry can help.
        match self.state.reseed_legacy(&self.cfg.auth_source) {
            Ok(r) if r.changed() => {
                tracing::info!(
                    issue = %self.issue.identifier, harness = resume::HARNESS,
                    before = %r.before_prefix(), after = %r.after_prefix(),
                    "opencode: the provider rejected the run's login, and the operator's login has \
                     changed since it was copied; retrying the turn once on the fresh copy"
                );
                on_event(Event {
                    event_type: EVENT_NOTIFICATION.to_string(),
                    timestamp: Some(Utc::now()),
                    message: "the provider rejected this run's opencode login; re-seeded it from \
                              the operator's newer login and retrying the turn once"
                        .to_string(),
                    ..Default::default()
                });
                let (tr, err) = self
                    .run_turn_inner(prompt, attempt, messages, on_event, None, resume_note)
                    .await;
                if !self.auth_failed.load(Ordering::SeqCst) {
                    return (tr, err);
                }
                let why = "the provider rejected the freshly re-seeded login too";
                self.auth_needed(tr, err, why, Some(&r), on_event)
            }
            Ok(r) => {
                let why = "the operator's current login is byte-identical to the one the \
                           provider just rejected";
                self.auth_needed(tr, err, why, Some(&r), on_event)
            }
            Err(e) => {
                let why = format!("the operator's login could not be re-seeded ({e})");
                self.auth_needed(tr, err, &why, None, on_event)
            }
        }
    }

    /// Builds the auth-needed outcome: a WARN naming the issue, the harness and (digest prefixes
    /// only) the rejected login, a notification on the run's own event stream, and the typed
    /// [`AgentError::AuthNeeded`]. The original `turn_failed: …` text is carried verbatim at the end
    /// so the provider's own reason is never lost.
    fn auth_needed(
        &self,
        tr: TurnResult,
        err: Option<AgentError>,
        why: &str,
        reseed: Option<&super::state::Reseed>,
        on_event: &(dyn Fn(Event) + Send + Sync),
    ) -> (TurnResult, Option<AgentError>) {
        let turn = err.map(|e| e.to_string()).unwrap_or_default();
        let whose = self.locked_model_override().identity.clone();
        let login = reseed
            .map(|r| r.after_prefix())
            .unwrap_or_else(|| "-".to_string());
        tracing::warn!(
            issue = %self.issue.identifier, identity = %whose, harness = resume::HARNESS,
            login = %login, reason = %why,
            "opencode: the provider rejected the run's login and no retry can fix it; operator \
             must run `opencode auth login` as the daemon's user"
        );
        let msg = format!(
            "opencode_auth_needed: operator must run `opencode auth login` as the daemon's user \
             ({why}); not retrying. {turn}"
        );
        on_event(Event {
            event_type: EVENT_NOTIFICATION.to_string(),
            timestamp: Some(Utc::now()),
            message: msg.clone(),
            ..Default::default()
        });
        (tr, Some(AgentError::AuthNeeded(msg)))
    }

    /// The one turn implementation both trait entry points delegate to. `broker` is `Some` only for
    /// a brokered turn; a legacy session's entry point passes `None`. `resume_note` marks the first
    /// turn of an adopted session ([`OpencodeSession::run_turn_entry`]).
    async fn run_turn_inner(
        &self,
        prompt: &str,
        attempt: Option<i64>,
        _messages: Option<&mut mpsc::Receiver<String>>,
        on_event: &(dyn Fn(Event) + Send + Sync),
        broker: Option<BrokerTurnAttempt>,
        resume_note: bool,
    ) -> (TurnResult, Option<AgentError>) {
        self.auth_failed.store(false, Ordering::SeqCst);
        let cfg_for_auth = self.turn_cfg();
        let provider = cfg_for_auth
            .model
            .split_once('/')
            .map(|(p, _)| p)
            .unwrap_or("");
        let login_path = self.manager.as_ref().map_or_else(
            || self.state.xdg_data_home().join("opencode/auth.json"),
            |m| m.xdg.join("data/opencode/auth.json"),
        );
        self.account_oauth.get_or_init(|| {
            if self.brokered.is_some() {
                Some(false)
            } else {
                super::limits::auth_kind(&login_path, provider)
            }
        });
        // Classification is known before exec; a silent child must still bind its live account.
        if let Some(oauth) = self.account_oauth() {
            on_event(Event {
                event_type: crate::EVENT_ACCOUNT_AUTH.into(),
                message: if oauth { "oauth" } else { "api" }.into(),
                ..Default::default()
            });
        }
        // The same containment invariant the claude runner enforces before every exec (§9.5): the
        // workspace must be inside the root and equal to the cwd.
        if let Err(e) = rhapsody_workspace::validate_launch(
            &self.cfg.workspace_root,
            &self.ws_path,
            &self.ws_path,
        ) {
            return (
                failed(Usage::default()),
                Some(AgentError::Other(e.to_string())),
            );
        }
        let turn_n = self.turn_n.fetch_add(1, Ordering::SeqCst) + 1;
        let resume = self.thread_id();
        // Assume failure until the successful return below: an early refusal, a deadline, an
        // in-band error, or a cancelled future must all leave the state directory retained for the
        // next dispatch to resume (STUDIO-1043).
        self.last_turn_failed.store(true, Ordering::SeqCst);
        tracing::info!(
            issue = %self.issue.identifier,
            turn = turn_n,
            attempt = attempt.unwrap_or(-1),
            resume = !resume.is_empty(),
            kubeconfig = (!self.cfg.kubeconfig.is_empty()).then_some(self.cfg.kubeconfig.as_str()),
            "opencode turn start"
        );
        // A session adopted from a retained record (STUDIO-1043) seeds `session_id`, so turn 1
        // carries the recorded id as its `-s` continuation AND is told it is resuming.
        let resumed_first_turn = resume_note && !resume.is_empty();

        // ⚠️ The prompt is rewritten into opencode's tool-name spelling before it is sent. Rhapsody's
        // prompts name tools literally, including the one that ends the run.
        let prompt = rewrite_tool_names(prompt);
        let digest = prompt_digest(&prompt);
        // The resumed session already holds this exact prompt from an earlier attempt: send only
        // the note, so N failed attempts do not leave N copies in the session (STUDIO-1374). A
        // prompt that changed since — a route-back's REVIEW FEEDBACK — is sent in full, below.
        let prompt_held = resumed_first_turn && *self.locked_held_prompt() == digest;
        // Whether this turn sends the prompt itself, and so may become the session's held prompt.
        let sends_prompt = !prompt_held;
        let prompt = if prompt_held {
            on_event(Event {
                event_type: EVENT_NOTIFICATION.to_string(),
                timestamp: Some(Utc::now()),
                message: format!(
                    "resumed the cut-off opencode session {resume}; its prompt is unchanged and was \
                     not re-sent"
                ),
                ..Default::default()
            });
            format!("{RESUME_NOTE}\n\n{RESUME_PROMPT_UNCHANGED}")
        } else if resumed_first_turn {
            // A daemon-authored notice on the run's own event stream, so the attempt records that it
            // continued the previous one (the console's run detail reads these events).
            on_event(Event {
                event_type: EVENT_NOTIFICATION.to_string(),
                timestamp: Some(Utc::now()),
                message: format!("resumed the cut-off opencode session {resume}"),
                ..Default::default()
            });
            format!("{RESUME_NOTE}\n\n{prompt}")
        } else {
            prompt
        };
        let cfg = self.turn_cfg();
        let turn_deadline = Instant::now() + cfg.turn_timeout;
        let control = match super::server::Control::new() {
            Ok(control) => control,
            Err(e) => return (failed(Usage::default()), Some(e)),
        };

        // Resolve the brokered inputs for THIS turn. A brokered session without its per-turn attempt
        // refuses; a legacy session drops any attempt (fail-closed: the capability is never minted).
        let brokered = match (self.brokered.as_ref(), broker) {
            (Some(params), Some(attempt)) => Some((params, attempt)),
            (Some(_), None) => {
                return (
                    failed(Usage::default()),
                    Some(AgentError::Other(
                        "opencode_broker_attempt_missing: a brokered session requires a per-turn \
                         broker attempt"
                            .to_string(),
                    )),
                );
            }
            (None, attempt) => {
                drop(attempt);
                None
            }
        };

        // The live turn's capability, held until after the loop so its `finish`/drop ordering is
        // explicit, and the two per-stream redactors (`§9.4`). A redactor is applied to raw child
        // chunks BEFORE parsing, transcript teeing, event extraction, or error construction.
        let mut brokered_access: Option<rhapsody_provider_broker::TurnAccess> = None;
        let mut stdout_redactor: Option<CapabilityRedactor> = None;
        let mut stderr_redactor: Option<CapabilityRedactor> = None;
        let mut brokered_material: Option<BrokeredMaterial> = None;

        let args = if self.manager.is_some() {
            drop(brokered);
            let mut args = self.cmd_args.clone();
            let mut managed =
                manager::manager_args(&self.ws_path, &cfg.model, &cfg.variant, &prompt);
            if !resume.is_empty() {
                let pos = managed.len() - 1;
                managed.splice(pos..pos, ["-s".to_string(), resume]);
            }
            args.extend(managed);
            args
        } else if let Some((params, attempt)) = brokered {
            if self.poisoned.load(Ordering::SeqCst) {
                return (
                    failed(Usage::default()),
                    Some(AgentError::Other(
                        "opencode_command_changed: the prepared opencode session was dropped"
                            .to_string(),
                    )),
                );
            }
            // ⚠️ Re-probe BEFORE minting. A command changed after preparation fails this turn with no
            // new capability and no child, and the already prepared session is dropped (`§9.1`).
            if let Err(e) = probe::probe(&params.command) {
                self.poisoned.store(true, Ordering::SeqCst);
                self.state.cleanup();
                on_event(Event {
                    event_type: EVENT_STARTUP_FAILED.to_string(),
                    timestamp: Some(Utc::now()),
                    message: e.message(),
                    ..Default::default()
                });
                return (
                    failed(Usage::default()),
                    Some(AgentError::Other(format!(
                        "{}: {}",
                        e.reason(),
                        e.message()
                    ))),
                );
            }
            let access = match attempt.mint_access() {
                Ok(access) => access,
                Err(e) => {
                    return (
                        failed(Usage::default()),
                        Some(AgentError::Other(format!(
                            "opencode_broker_mint_failed: {e}"
                        ))),
                    );
                }
            };
            let base_url = access.base_url.clone();
            let capability = access.api_key.expose_for_child(str::to_owned);
            let mcp = if self.cfg.inject_mcp {
                Some(serde_json::json!({
                    SERVER_KEY: daemon_mcp_server(&self.cfg.daemon_bin, &self.cfg.workflow_path),
                }))
            } else {
                None
            };
            let material = match BrokeredMaterial::build(
                &params.provider_id,
                &params.model,
                &base_url,
                &capability,
                self.state.config_dir(),
                self.state.xdg_data_home().to_path_buf(),
                mcp,
            ) {
                Ok(material) => material,
                Err(e) => {
                    // Dropping the access revokes the capability before any child exists.
                    drop(access);
                    return (failed(Usage::default()), Some(e));
                }
            };
            stdout_redactor = Some(CapabilityRedactor::new(&capability, &base_url));
            stderr_redactor = Some(CapabilityRedactor::new(&capability, &base_url));
            brokered_access = Some(access);
            brokered_material = Some(material);
            build_brokered_args(
                &self.ws_path,
                &resume,
                &prompt,
                &params.provider_id,
                &params.model,
            )
        } else {
            let mut args = self.cmd_args.clone();
            args.extend(build_args(&cfg, &self.ws_path, &resume, &prompt));
            args
        };

        let run_pos = if self.brokered.is_some() {
            0
        } else {
            self.cmd_args.len()
        };
        let mut request = match super::server::Request::from_args(&args[run_pos..]) {
            Ok(request) => request,
            Err(e) => return (failed(Usage::default()), Some(e)),
        };
        if let Err(e) = rhapsody_workspace::validate_launch(
            &cfg.workspace_root,
            &self.ws_path,
            &request.directory,
        ) {
            return (
                failed(Usage::default()),
                Some(AgentError::Other(e.to_string())),
            );
        }
        // Instance/session ownership uses the real directory, including macOS's
        // /var -> /private/var alias, just like validate_launch above.
        request.directory = match std::fs::canonicalize(&request.directory) {
            Ok(path) => path.to_string_lossy().into_owned(),
            Err(_) => {
                return (
                    failed(Usage::default()),
                    Some(AgentError::Other(
                        "opencode_instance_directory_unavailable".into(),
                    )),
                );
            }
        };
        let mut api_redactor = stdout_redactor.as_ref().map_or_else(
            || CapabilityRedactor::new("", ""),
            CapabilityRedactor::fresh,
        );
        api_redactor.add_control(&control.password, &control.url);
        let err_redactor = stderr_redactor.get_or_insert_with(|| CapabilityRedactor::new("", ""));
        err_redactor.add_control(&control.password, &control.url);

        // Env: withhold the tracker credential by name AND by value (always), then add the "me"
        // identity so the injected MCP server can default its tools to this run. No billing scrub —
        // see the module doc.
        let base_env: Vec<String> = std::env::vars_os()
            .map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy()))
            .collect();
        let scrubbed = scrub_env(
            &base_env,
            TRACKER_ENV_VARS,
            &[self.cfg.tracker_api_key.as_str()],
        );
        let env = append_me_env(
            scrubbed,
            &self.issue.identifier,
            self.run_id.load(Ordering::SeqCst),
        );
        let env = append_review_env(env, &self.locked_review_head());
        // STUDIO-2316: compose resources the agent starts are attributable to this run.
        let env = append_compose_env(env, self.run_id.load(Ordering::SeqCst));
        let env = if let Some(params) = self.manager.as_ref() {
            let run_id = self.run_id.load(Ordering::SeqCst).to_string();
            let content = manager::manager_config_content(
                &cfg.model,
                &cfg.daemon_bin,
                &cfg.workflow_path,
                &params.real_home,
                &run_id,
            );
            manager::manager_env(
                &params.home,
                &params.xdg,
                &content,
                &run_id,
                &std::env::var("PATH").unwrap_or_default(),
            )
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect()
        } else if let Some(material) = brokered_material.as_ref() {
            // ⚠️ Brokered mode strips every inherited OPENCODE_*/XDG_DATA_HOME BEFORE appending the
            // authoritative managed allow-list (`§9.2`), and size-checks the result before spawn.
            match material.apply_env(env) {
                Ok(env) => env,
                Err(e) => {
                    drop(brokered_access.take());
                    return (failed(Usage::default()), Some(e));
                }
            }
        } else {
            let mut env = env;
            // ⚠️ The isolation that stops concurrent turns being LOST (see `super::state`). Pushed
            // AFTER the scrub so it cannot be filtered out, and set unconditionally so an operator's
            // own XDG_DATA_HOME is overridden rather than merged with.
            env.retain(|kv| !kv.starts_with("XDG_DATA_HOME="));
            env.push(format!(
                "XDG_DATA_HOME={}",
                self.state.xdg_data_home().to_string_lossy()
            ));
            if !self.config_path.is_empty() {
                env.retain(|kv| !kv.starts_with("OPENCODE_CONFIG="));
                env.push(format!("OPENCODE_CONFIG={}", self.config_path));
            }
            env
        };
        // STUDIO-1993: point the child at this run's daemon-owned scratch directory. Applied to
        // every posture, after the posture-specific env is chosen (so a manager/brokered allow-list
        // cannot drop it) and before the size check below (so it counts).
        let mut env = env;
        if let Some(dir) = self.scratch_path() {
            crate::scratch::apply_env(&mut env, &dir);
        }
        // STUDIO-1584: the run's 1Password service-account token (when the project binds one) plus
        // the always-on biometric-disable variable, applied to EVERY posture (legacy, manager,
        // brokered) so an `op` call in any of them fails fast instead of prompting. Injected into
        // the executor child env only; never logged.
        {
            let token = self
                .onepassword_token
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            crate::onepassword::append_onepassword_env(&mut env, token.as_deref());
        }
        if let Some(auth) = self
            .github_auth
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            auth.apply(&mut env);
        }
        crate::cluster::apply_env(&mut env, &cfg.kubeconfig);
        if !cfg.kubeconfig.is_empty() {
            let home = match crate::cluster::credential_home() {
                Ok(home) => home,
                Err(e) => return (failed(Usage::default()), Some(e)),
            };
            if let Err(e) = crate::cluster::opencode_env(
                &mut env,
                &cfg.kubeconfig,
                &home,
                std::path::Path::new(&request.directory),
            ) {
                return (failed(Usage::default()), Some(e));
            }
        }
        let control_env_bytes = control.password.len()
            + "OPENCODE_SERVER_PASSWORD=".len()
            + "OPENCODE_SERVER_USERNAME=opencode".len()
            + 2;
        request.inherit_share = self.brokered.is_none() && self.manager.is_none();
        if request.inherit_share {
            request.share |= env.iter().any(|kv| {
                matches!(
                    kv.as_str(),
                    "OPENCODE_AUTO_SHARE=1" | "OPENCODE_AUTO_SHARE=true"
                )
            });
        }
        if env
            .iter()
            .map(|kv| kv.len() + 1)
            .sum::<usize>()
            .saturating_add(control_env_bytes)
            > super::brokered::MAX_ENV_BYTES
        {
            return (
                failed(Usage::default()),
                Some(AgentError::Other(
                    "opencode_env_too_large: complete executor environment exceeds the limit"
                        .into(),
                )),
            );
        }
        let server_flags = request.server_flags.clone();
        // One executor command per launch: only the reserved port differs between launches.
        let executor = |control: &super::server::Control| {
            let mut cmd = Command::new(&self.cmd_name);
            cmd.args(&self.cmd_args)
                .args(control.args())
                .args(&server_flags);
            cmd.current_dir(&self.ws_path);
            cmd.env_clear();
            for kv in &env {
                if let Some((k, v)) = kv.split_once('=') {
                    if matches!(k, "OPENCODE_SERVER_PASSWORD" | "OPENCODE_SERVER_USERNAME") {
                        continue;
                    }
                    cmd.env(k, v);
                }
            }
            cmd.env("OPENCODE_SERVER_PASSWORD", &control.password);
            cmd.env("OPENCODE_SERVER_USERNAME", "opencode");

            // Own process group so a deadline kill can signal it. Necessary but NOT sufficient: the
            // spike measured opencode's tool shell escaping into a group of its own (2 survivors of
            // 3 descendants, `harness/harness-spike/opencode/killtest.txt`), which is why every kill
            // below is `kill_tree` (STUDIO-871) and never a bare group kill.
            cmd.process_group(0);
            cmd.stdin(std::process::Stdio::piped());
            cmd.stdout(std::process::Stdio::piped());
            cmd.stderr(std::process::Stdio::piped());
            cmd
        };

        // Armed before the first spawn, and re-pointed at each launch's leader right after its
        // spawn, before any error-path await. Capability revocation precedes tree teardown even if
        // pipe acquisition fails.
        let mut teardown = TurnTeardown {
            access: BrokerTurnGuard {
                access: brokered_access.take(),
            },
            tree: KillTreeOnDrop::new(0),
        };
        let mut stderr_buf = CappedBuffer::new(MAX_STDERR_CAPTURE);
        let mut err_chunk = vec![0u8; READ_CHUNK];
        let mut timed_out = false;
        let deadline = tokio::time::sleep_until(turn_deadline);
        tokio::pin!(deadline);
        let mut control = control;
        let mut launch = 0;
        let (mut child, pid, mut stderr, mut stderr_open, _stdout_drain, connected) = loop {
            launch += 1;
            let mut child = match executor(&control).spawn() {
                Ok(c) => c,
                Err(e) => {
                    on_event(Event {
                        event_type: EVENT_STARTUP_FAILED.to_string(),
                        timestamp: Some(Utc::now()),
                        message: e.to_string(),
                        ..Default::default()
                    });
                    let err = if e.kind() == std::io::ErrorKind::NotFound {
                        AgentError::AgentNotFound
                    } else {
                        AgentError::StartupFailed
                    };
                    return (failed(Usage::default()), Some(err));
                }
            };
            let pid = child.id().unwrap_or(0);
            teardown.tree = KillTreeOnDrop::new(pid);
            let (stdin, mut server_stdout, mut stderr) =
                match (child.stdin.take(), child.stdout.take(), child.stderr.take()) {
                    (Some(i), Some(o), Some(e)) => (i, o, e),
                    _ => {
                        teardown.revoke();
                        kill_tree(pid);
                        if child.wait().await.is_ok() {
                            teardown.disarm_tree();
                        }
                        return (failed(Usage::default()), Some(AgentError::StartupFailed));
                    }
                };
            // CLOSED AT START (`StdinPolicy::ClosedAtStart`). The prompt goes over HTTP; a
            // held-open stdin is claude's mailbox, not this harness's contract.
            drop(stdin);

            let stdout_drain = super::server::Task(tokio::spawn(async move {
                let mut buf = [0u8; READ_CHUNK];
                while let Ok(n) = server_stdout.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                }
            }));

            // Prove the listener is this launch's own before anything is sent, draining stderr
            // meanwhile. An executor that exits first never bound its port (a server that loses
            // the bind exits); with launches left that is relaunched at once rather than waiting
            // out the startup timeout. The last launch keeps the original startup behaviour.
            let relaunchable = launch < MAX_EXECUTOR_LAUNCHES;
            let mut stderr_open = true;
            // Set once `child.wait()` has REAPED this launch: its pid may then be reused, so it
            // must never be signalled again.
            let mut reaped = false;
            let outcome = {
                let connect = super::server::connect(
                    control.clone(),
                    request.directory.clone(),
                    &api_redactor,
                );
                tokio::pin!(connect);
                loop {
                    tokio::select! {
                        _ = &mut deadline => break None,
                        result = &mut connect => break Some(result),
                        _ = child.wait(), if relaunchable => {
                            reaped = true;
                            break Some(Err(super::server::Unproven {
                                error: AgentError::Other(
                                    "opencode_control_failed: executor exited before its listener was ready".into(),
                                ),
                                port_lost: true,
                            }));
                        }
                        r = stderr.read(&mut err_chunk), if stderr_open => {
                            match r {
                                // Not `finish`ed here: a relaunch keeps using the redactor.
                                Ok(0) | Err(_) => stderr_open = false,
                                Ok(n) => {
                                    let redacted = match stderr_redactor.as_mut() {
                                        Some(redactor) => redactor.push(&err_chunk[..n]),
                                        None => err_chunk[..n].to_vec(),
                                    };
                                    stderr_buf.write(&redacted);
                                    self.tee_stderr(&redacted);
                                }
                            }
                        }
                    }
                }
            };
            let connected = match outcome {
                None => {
                    // The deadline passed before the listener was ready: a timed-out turn.
                    teardown.revoke();
                    kill_tree(pid);
                    timed_out = true;
                    Err(AgentError::Other(
                        "opencode_control_failed: turn deadline before listener readiness".into(),
                    ))
                }
                Some(Ok(listener)) => Ok(listener),
                Some(Err(unproven)) if unproven.port_lost && relaunchable => {
                    tracing::warn!(
                        launch,
                        reason = %unproven.error,
                        "opencode: the executor did not claim its reserved port; relaunching it on a fresh one"
                    );
                    if !reaped {
                        kill_tree(pid);
                        reaped = child.wait().await.is_ok();
                    }
                    if reaped {
                        teardown.disarm_tree();
                    }
                    // A fresh password as well as a fresh port: `connect` sent the old one to
                    // whatever answered on the lost port.
                    control = match super::server::Control::new() {
                        Ok(control) => control,
                        Err(e) => return (failed(Usage::default()), Some(e)),
                    };
                    api_redactor.add_control(&control.password, &control.url);
                    if let Some(redactor) = stderr_redactor.as_mut() {
                        redactor.add_control(&control.password, &control.url);
                    }
                    continue;
                }
                Some(Err(unproven)) => Err(unproven.error),
            };
            break (child, pid, stderr, stderr_open, stdout_drain, connected);
        };
        if !stderr_open {
            // The final launch's stderr ended before its listener was ready. Its redactor could
            // not be finished then (a relaunch would have needed it), so flush its tail now.
            if let Some(redactor) = stderr_redactor.as_mut() {
                let tail = redactor.finish();
                stderr_buf.write(&tail);
                self.tee_stderr(&tail);
            }
        }
        let (mut stdout, _observer) =
            super::server::stream_connected(connected, request, api_redactor);

        let mut usage = Usage::default();
        let mut cost_usd = Some(0.0);
        let mut result_text = String::new();
        let mut terminal_seen = false;
        let mut failure: Option<Failure> = None;
        // Whether the line that set `failure` was ALREADY emitted as an `EVENT_TURN_FAILED` in the
        // loop below, which for an `error` line it is (its classifier sets `ok`). Claude reports a
        // failed turn exactly ONCE — `claude/parse.rs` classifies the terminal `result` line as
        // `EVENT_TURN_FAILED`, the loop emits it, and the post-loop path returns the error without a
        // second event — and this keeps that true here without the post-loop path having to assume
        // how the classifier flags an error line. A duplicate is not cosmetic: `agentupdate.rs`
        // appends every event to `re.recent_events` and `persist` writes it, so the console and the
        // run history would show each provider failure twice.
        let mut failure_surfaced = false;
        let mut scan_err: Option<String> = None;
        // ⚠️ Per TURN, not per session — always starting `false`. The consumer counts turns off this
        // event: `agentupdate.rs` does `re.turn_count += 1` and rebuilds `re.session_id` on every
        // `EVENT_SESSION_STARTED` (design §1.5's "session_id is derived from the turn counter").
        // Claude satisfies that because each of its turns is a fresh process emitting its own
        // `system/init`, and opencode likewise spawns one executor per turn — so one event per
        // turn is the matching behaviour. Seeding this from `thread_id` instead (announce only when
        // the session is new) would emit it once per RUN, and every multi-turn opencode run would
        // report as a single turn for its whole life.
        let mut session_announced = false;
        // Whether opencode reported on the session at all — any session line beyond the host's own
        // pre-prompt marker — which is the evidence the prompt was stored in it (STUDIO-1374).
        // Whatever the turn's outcome, the session then holds this prompt, so it becomes the held
        // digest AT ONCE: a turn cancelled after this point (an operator Stop, a shutdown, a stall
        // kill) never reaches the end of `run_turn`, but `Drop` still retains the session and
        // writes the digest into its record. Without that evidence the held digest is left alone:
        // eliding a prompt that never landed would leave the agent without one.
        let mut prompt_landed = false;
        let mut acc: Vec<u8> = Vec::with_capacity(READ_CHUNK);
        let mut out_chunk = vec![0u8; READ_CHUNK];

        // Extracted so it can run both on every stdout chunk AND once more after the redactor's
        // `finish()` flushes its retained prefix on EOF. A macro (not a closure) so it can mutate
        // the captured turn accumulators directly.
        macro_rules! scan_stdout_lines {
            () => {{
                let mut abort = false;
                loop {
                    let Some(pos) = acc.iter().position(|&b| b == b'\n') else {
                        if acc.len() > MAX_STDOUT_LINE {
                            scan_err = Some("token too long".to_string());
                            abort = true;
                        }
                        break;
                    };
                    let mut line: Vec<u8> = acc.drain(..=pos).collect();
                    line.pop();
                    if line.len() > MAX_STDOUT_LINE {
                        scan_err = Some("token too long".to_string());
                        abort = true;
                        break;
                    }
                    crate::cluster::log_refusal(&self.cfg.kubeconfig, &line);
                    let c = classify(&line);
                    if !c.progress { self.tee_stdout(&line); }
                    // Every line carries the session id and there is no announcement line, so seed
                    // from whichever arrives first — on the measured captures that is a
                    // `step_start`, which is not surfaced as an event at all.
                    if !c.session_id.is_empty() {
                        let mut sid = self.locked_session_id();
                        if sid.is_empty() {
                            *sid = c.session_id.clone();
                        }
                    }
                    if !prompt_landed && !c.session_id.is_empty() && !c.host_marker {
                        prompt_landed = true;
                        if sends_prompt {
                            *self.locked_held_prompt() = digest.clone();
                        }
                    }
                    // Synthesize the session event opencode never emits (design §6.1's
                    // `SessionEstablished`, once per process).
                    if !session_announced && !c.session_id.is_empty() {
                        session_announced = true;
                        on_event(Event {
                            event_type: EVENT_SESSION_STARTED.to_string(),
                            timestamp: Some(Utc::now()),
                            pid: pid as i64,
                            message: c.session_id.clone(),
                            ..Default::default()
                        });
                    }
                    if let Some(step) = c.step_usage {
                        // Per-STEP: summed, never replaced (see `super::parse`).
                        add_usage(&mut usage, &step);
                    }
                    let mut ev = c.event.clone();
                    if c.step_usage.is_some() {
                        cost_usd = match (cost_usd, c.event.cost_usd) {
                            (Some(total), Some(step)) if step.is_finite() && step >= 0.0 => Some(total + step),
                            _ => None,
                        };
                        ev.cost_usd = cost_usd;
                    }
                    ev.pid = pid as i64;
                    if let Some(obs) = ev.limit.take() {
                        on_event(Event::limit_observed(obs));
                    }
                    // ⚠️ A usage-bearing NOTIFICATION must carry the RUNNING TURN TOTAL, not this
                    // step's own figures. The orchestrator's live estimate is LAST-WINS, not
                    // additive (`agentupdate.rs`: "the assistant message.usage is
                    // CUMULATIVE-within-the-turn, so the LATEST snapshot already IS the current turn
                    // total"). Claude satisfies that because its per-message usage really is
                    // cumulative; opencode's `step_finish.tokens` is PER STEP and resets every step,
                    // so passing it through unchanged would make the dashboard's live token count
                    // jump DOWN at each step boundary and finish reporting one step instead of the
                    // turn. Substituting the accumulator restores the contract the consumer
                    // documents.
                    if c.step_usage.is_some() {
                        ev.usage = Some(usage);
                    }
                    if !c.text.is_empty() {
                        result_text = c.text.clone();
                    }
                    if let Some(f) = c.failure.clone() {
                        // First error wins: later ones are consequences of it, so the `surfaced`
                        // flag tracks THAT line's emit (just below).
                        if failure.is_none() {
                            failure = Some(f);
                            failure_surfaced = c.ok;
                        }
                    }
                    if c.ok {
                        on_event(ev);
                    }
                    if c.terminal {
                        terminal_seen = true;
                    }
                    if self.manager.is_some() && failure.is_some() {
                        // No manager retry is useful after a credential rejection. End even if
                        // the CLI keeps its pipes open for a retry; MH1 owns harness fallback.
                        abort = true;
                        break;
                    }
                }
                abort
            }};
        }

        'outer: while !timed_out {
            tokio::select! {
                _ = &mut deadline => {
                    teardown.revoke();
                    kill_tree(pid);
                    timed_out = true;
                    break 'outer;
                }
                r = stdout.read(&mut out_chunk) => {
                    match r {
                        Ok(0) => {
                            // ⚠️ EOF: flush the redactor's retained prefix FIRST, so a capability
                            // split across the final read boundary is still redacted before the last
                            // line is parsed or teed (`§9.4`).
                            if let Some(redactor) = stdout_redactor.as_mut() {
                                let tail = redactor.finish();
                                acc.extend_from_slice(&tail);
                            }
                            if scan_stdout_lines!() {
                                break 'outer;
                            }
                            break 'outer; // EOF — the terminal condition for this harness
                        }
                        Ok(n) => {
                            // Redact the raw chunk before it can reach the line accumulator,
                            // transcript, or classifier.
                            let redacted = match stdout_redactor.as_mut() {
                                Some(redactor) => redactor.push(&out_chunk[..n]),
                                None => out_chunk[..n].to_vec(),
                            };
                            acc.extend_from_slice(&redacted);
                            if scan_stdout_lines!() {
                                break 'outer;
                            }
                        }
                        Err(e) => {
                            scan_err = Some(e.to_string());
                            break 'outer;
                        }
                    }
                }
                r = stderr.read(&mut err_chunk), if stderr_open => {
                    match r {
                        Ok(0) => {
                            if let Some(redactor) = stderr_redactor.as_mut() {
                                let tail = redactor.finish();
                                stderr_buf.write(&tail);
                                self.tee_stderr(&tail);
                            }
                            stderr_open = false;
                        }
                        Ok(n) => {
                            let redacted = match stderr_redactor.as_mut() {
                                Some(redactor) => redactor.push(&err_chunk[..n]),
                                None => err_chunk[..n].to_vec(),
                            };
                            stderr_buf.write(&redacted);
                            self.tee_stderr(&redacted);
                        }
                        Err(_) => stderr_open = false,
                    }
                }
            }
        }

        // ⚠️ §9.4 ordering: declare normal completion (or revoke) for the turn capability BEFORE
        // process-tree teardown can block. `finish` marks a clean turn; dropping without it revokes
        // the grant and records the turn as revoked. Either way no capability remains valid between
        // outer turns.
        if terminal_seen && failure.is_none() && !timed_out && scan_err.is_none() {
            teardown.finish();
        } else {
            teardown.revoke();
        }
        // serve does not exit on root idle. Capability is already closed before
        // killing its tool/MCP tree; neither listener nor observer survives a turn.
        kill_tree(pid);

        let drain_out = async {
            let mut buf = [0u8; 4096];
            while let Ok(n) = stdout.read(&mut buf).await {
                if n == 0 {
                    break;
                }
            }
        };
        let drain_err = async {
            let mut buf = [0u8; 4096];
            if stderr_open {
                loop {
                    match stderr.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            // Redact the post-loop drain too: it reaches the error buffer.
                            let redacted = match stderr_redactor.as_mut() {
                                Some(redactor) => redactor.push(&buf[..n]),
                                None => buf[..n].to_vec(),
                            };
                            stderr_buf.write(&redacted);
                            self.tee_stderr(&redacted);
                        }
                    }
                }
                if let Some(redactor) = stderr_redactor.as_mut() {
                    let tail = redactor.finish();
                    stderr_buf.write(&tail);
                    self.tee_stderr(&tail);
                }
            }
        };
        let wait_res = if self.manager.is_some() {
            // EOF is not process exit. A manager child that closes stdout but hangs with stderr
            // open must still obey the same run deadline while draining and reaping.
            tokio::select! {
                result = async {
                    tokio::join!(drain_out, drain_err);
                    child.wait().await
                } => result,
                _ = &mut deadline => {
                    kill_tree(pid);
                    timed_out = true;
                    child.wait().await
                }
            }
        } else {
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(drain_out, drain_err);
            })
            .await;
            child.wait().await
        };
        teardown.disarm_tree();

        // A stop part is not a successful drain: observer loss or a deadline before
        // root idle / prompt success must still fail the observation-dependent turn.
        if terminal_seen && failure.is_none() && !timed_out && scan_err.is_none() {
            // A clean turn: the run may keep going (a continuation) or end, but it is no longer a
            // cut-off one — `end_of_run` cleans up unless a LATER turn fails (STUDIO-1043).
            self.last_turn_failed.store(false, Ordering::SeqCst);
            let tr = TurnResult {
                status: TURN_SUCCEEDED.to_string(),
                usage,
                result_text: truncate_tail(&result_text, MAX_RESULT_TEXT),
            };
            on_event(Event {
                event_type: EVENT_TURN_COMPLETED.to_string(),
                timestamp: Some(Utc::now()),
                pid: pid as i64,
                usage: Some(usage),
                cost_usd,
                ..Default::default()
            });
            return (tr, None);
        }
        // An in-band error line. opencode is the only measured harness that reports an HTTP status
        // and an `isRetryable` boolean directly, so both are carried into the message rather than
        // re-derived from its text (design §7.1).
        if let Some(f) = failure {
            if f.name == "ResumeUnavailable" && !session_announced {
                return (failed(usage), Some(AgentError::ResumeUnavailable));
            }
            // Only the legacy path owns a credential to re-seed; a brokered 401 is the broker's.
            self.auth_failed
                .store(self.brokered.is_none() && f.is_auth(), Ordering::SeqCst);
            if !failure_surfaced {
                on_event(Event {
                    event_type: EVENT_TURN_FAILED.to_string(),
                    timestamp: Some(Utc::now()),
                    pid: pid as i64,
                    message: f.summary(),
                    ..Default::default()
                });
            }
            return (
                failed_with_text(usage, &result_text),
                Some(if self.manager.is_some() && f.is_auth() {
                    AgentError::AuthFailed(format!("turn_failed: {}", f.summary()))
                } else {
                    AgentError::Other(format!("turn_failed: {}", f.summary()))
                }),
            );
        }
        if timed_out {
            on_event(Event {
                event_type: EVENT_TURN_FAILED.to_string(),
                timestamp: Some(Utc::now()),
                pid: pid as i64,
                message: "turn timeout".to_string(),
                ..Default::default()
            });
            return (timed_out_result(usage), Some(AgentError::TurnTimeout));
        }
        if let Some(e) = scan_err {
            return (
                failed(usage),
                Some(AgentError::Other(format!(
                    "turn_failed: stream read error: {e}"
                ))),
            );
        }

        // ⚠️ No terminal `step_finish{reason:"stop"}`. For this harness that is a FIRST-CLASS
        // failure, not an impossible state: a turn that loses the `database is locked` race exits 1
        // in under a second with a COMPLETELY EMPTY event stream and the reason only on stderr
        // (spike README, "a turn can fail with zero events"). Reporting the stderr verbatim is what
        // makes that case diagnosable instead of anonymous.
        let mut msg = truncate_stderr(stderr_buf.bytes());
        if stderr_buf.truncated {
            msg.push_str(" (stderr capped)");
        }
        let detail = match &wait_res {
            Ok(s) => format!("{s}"),
            Err(e) => format!("{e}"),
        };
        let whose = self.model_attribution();
        let empty = if session_announced {
            ""
        } else {
            " (no events were emitted at all — if stderr names `database is locked`, two turns \
              shared one opencode state directory)"
        };
        (
            failed_with_text(usage, &result_text),
            Some(AgentError::Other(format!(
                "turn_failed: stream ended without a terminal step_finish: {detail}: {whose}{msg}{empty}"
            ))),
        )
    }
}

fn failed(usage: Usage) -> TurnResult {
    TurnResult {
        status: TURN_FAILED.to_string(),
        usage,
        result_text: String::new(),
    }
}

/// A failed turn that still carries whatever the agent said. A failure after real work must not
/// discard the agent's own account of it.
fn failed_with_text(usage: Usage, text: &str) -> TurnResult {
    TurnResult {
        status: TURN_FAILED.to_string(),
        usage,
        result_text: truncate_tail(text, MAX_RESULT_TEXT),
    }
}

fn timed_out_result(usage: Usage) -> TurnResult {
    TurnResult {
        status: TURN_TIMED_OUT.to_string(),
        usage,
        result_text: String::new(),
    }
}

/// Keeps the TAIL of the result text: the `HANDOFF:` marker is on the last line.
fn truncate_tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

fn truncate_stderr(b: &[u8]) -> String {
    let s = String::from_utf8_lossy(b);
    let t = s.trim();
    if t.len() <= MAX_STDERR_MESSAGE {
        return t.to_string();
    }
    let mut end = MAX_STDERR_MESSAGE;
    while end > 0 && !t.is_char_boundary(end) {
        end -= 1;
    }
    t[..end].to_string()
}

/// A bounded sink that records whether it dropped anything — the mirror of the claude runner's.
struct CappedBuffer {
    buf: Vec<u8>,
    cap: usize,
    truncated: bool,
}

impl CappedBuffer {
    fn new(cap: usize) -> CappedBuffer {
        CappedBuffer {
            buf: Vec::new(),
            cap,
            truncated: false,
        }
    }

    fn write(&mut self, p: &[u8]) {
        if self.buf.len() >= self.cap {
            self.truncated = true;
            return;
        }
        let room = self.cap - self.buf.len();
        if p.len() <= room {
            self.buf.extend_from_slice(p);
        } else {
            self.buf.extend_from_slice(&p[..room]);
            self.truncated = true;
        }
    }

    fn bytes(&self) -> &[u8] {
        &self.buf
    }
}

#[cfg(test)]
mod manager_tests {
    use super::*;
    use crate::manager::ManagerSessionStart;
    use crate::opencode::{manager, testdir::TempDir};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::path::Path;

    const SUCCESS: &str = r#"
printf '%s\n' '{"type":"text","sessionID":"ses_manager","part":{"text":"thinking"}}'
printf '%s\n' '{"type":"text","sessionID":"ses_manager","part":{"text":"final decision"}}'
printf '%s\n' '{"type":"text","sessionID":"ses_manager","part":{"text":" "}}'
printf '%s\n' '{"type":"step_finish","sessionID":"ses_manager","part":{"reason":"stop"}}'
"#;

    struct Setup {
        root: TempDir,
        state: TempDir,
        runner: Runner,
        req: ManagerSessionStart,
    }

    impl Setup {
        fn new(output: &str) -> Self {
            let root = TempDir::new();
            let state = TempDir::new();
            let cwd = root.path().join("cwd");
            let config = root.path().join("config");
            std::fs::create_dir(&cwd).unwrap();
            std::fs::create_dir(&config).unwrap();
            let auth = root.path().join("operator-auth.json");
            let cache = root.path().join("operator-home/.cache/opencode");
            std::fs::create_dir_all(&cache).unwrap();
            std::fs::write(
                cache.join("models.json"),
                r#"{"openai":{"models":{"gpt-6.1-sol":{}}}}"#,
            )
            .unwrap();
            std::fs::write(&auth, json!({"openai":{"type":"oauth","access":"test-only-access","refresh":"test-only-refresh","expires":4102444800000_i64},"other":{"key":"test-only-other"}}).to_string()).unwrap();
            let script = root.path().join("fake.sh");
            std::fs::write(
                &script,
                format!(
                    r#"
set -eu
capture='{}'
label="${{@: -1}}"
mkdir "$capture/$label"
printf '%s\n' "$@" > "$capture/$label/argv"
/usr/bin/env > "$capture/$label/env"
printf '%s' "$OPENCODE_CONFIG_CONTENT" > "$capture/$label/config"
if test -z "$(ls -A .)"; then printf 'empty' > "$capture/$label/cwd-empty"; fi
test -f "$XDG_DATA_HOME/opencode/auth.json"
if test -f "$XDG_CACHE_HOME/opencode/models.json"; then cp "$XDG_CACHE_HOME/opencode/models.json" "$capture/$label/models.json"; fi
# Reproduce shared-state failure rather than hiding it behind an always-successful fake.
mkdir "$XDG_DATA_HOME/opencode/.lock" || exit 1
{}
"#,
                    root.path().display(),
                    output
                ),
            )
            .unwrap();
            let runner = Runner::new(Config {
                command: format!("bash {}", script.display()),
                workspace_root: root.path().to_string_lossy().into_owned(),
                state_root: state.path().to_string_lossy().into_owned(),
                auth_source: auth.to_string_lossy().into_owned(),
                daemon_bin: "/bin/rhapsodyd".to_string(),
                workflow_path: "/repo/WORKFLOW.md".to_string(),
                auto_approve: Some(true),
                extra_args: vec!["--auto".to_string()],
                agent: "plan".to_string(),
                model: "wrong-install-model".to_string(),
                variant: "wrong-effort".to_string(),
                turn_timeout: Duration::from_secs(5),
                ..Default::default()
            });
            let body = std::fs::read_to_string(&script).unwrap();
            let bridge = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../harness/stubs/fake-opencode-server.py");
            std::fs::write(
                &script,
                format!(
                    "if [ \"$1\" = serve ]; then exec python3 '{}' \"$0\" \"$@\"; fi\n{body}",
                    bridge.display()
                ),
            )
            .unwrap();
            let req = ManagerSessionStart {
                cwd: cwd.to_string_lossy().into_owned(),
                config_dir: config.to_string_lossy().into_owned(),
                run_timeout_ms: 2000,
                model: "openai/gpt-6.1-sol".to_string(),
                effort: "xhigh".to_string(),
                model_credential: Some("claude-token-must-not-leak".to_string()),
            };
            Self {
                root,
                state,
                runner,
                req,
            }
        }

        fn start(&self) -> Box<dyn Session> {
            self.runner
                .start_manager_session_in(
                    self.req.clone(),
                    Issue::default(),
                    None,
                    self.real_home(),
                )
                .unwrap()
        }

        fn real_home(&self) -> String {
            self.root
                .path()
                .join("operator-home")
                .to_string_lossy()
                .into_owned()
        }

        // Caller holds ENV_GUARD.write(); restore HOME before any assertion or await.
        fn start_public(&self) -> Result<Box<dyn Session>, AgentError> {
            let saved = std::env::var_os("HOME");
            unsafe { std::env::set_var("HOME", self.real_home()) };
            let result =
                self.runner
                    .start_manager_session(self.req.clone(), Issue::default(), None);
            unsafe {
                match saved {
                    Some(home) => std::env::set_var("HOME", home),
                    None => std::env::remove_var("HOME"),
                }
            }
            result
        }

        fn env(&self, label: &str) -> BTreeMap<String, String> {
            std::fs::read_to_string(self.root.path().join(label).join("env"))
                .unwrap()
                .lines()
                .filter_map(|line| {
                    line.split_once('=')
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                })
                // bash itself contributes these variables, after exec's allow-list.
                // Python's test-only HTTP bridge adds locale/runtime metadata.
                .filter(|(k, _)| {
                    ![
                        "PWD",
                        "SHLVL",
                        "_",
                        "LC_CTYPE",
                        "__CF_USER_TEXT_ENCODING",
                        "OPENCODE_SERVER_USERNAME",
                        "OPENCODE_SERVER_PASSWORD",
                    ]
                    .contains(&k.as_str())
                })
                .collect()
        }

        fn assert_state_gone(&self) {
            assert_eq!(
                std::fs::read_dir(self.state.path()).unwrap().count(),
                0,
                "private run tree (including credential) leaked"
            );
        }
    }

    #[tokio::test]
    async fn manager_session_posture() {
        let _env = crate::ENV_GUARD.write().await;
        let keys = [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "OPENCODE_CONFIG",
            "OPENCODE_CONFIG_CONTENT",
            "OPENCODE_AUTH_CONTENT",
            "LINEAR_API_KEY",
        ];
        let saved: Vec<_> = keys.iter().map(|k| (*k, std::env::var_os(k))).collect();
        for k in keys {
            unsafe { std::env::set_var(k, "parent-trap") };
        }
        let s = Setup::new(SUCCESS);
        let session = s.start();
        session.set_run_id(42);
        let (tr, err) = session.run_turn("posture", None, None, &|_| {}).await;
        for (k, v) in saved {
            unsafe {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            };
        }
        assert!(err.is_none(), "{err:?}");
        assert_eq!(tr.status, TURN_SUCCEEDED);
        let env = s.env("posture");
        let home = Path::new(&env["HOME"]);
        let xdg = Path::new(&env["XDG_DATA_HOME"]).parent().unwrap();
        assert!(home.starts_with(s.state.path()));
        // STUDIO-1584: the 1Password biometric-disable variable is appended to EVERY posture,
        // including the manager allow-list, so an unbound `op` call fails fast instead of prompting.
        let mut expected: std::collections::BTreeMap<String, String> = manager::manager_env(
            home,
            xdg,
            &env["OPENCODE_CONFIG_CONTENT"],
            "42",
            &std::env::var("PATH").unwrap_or_default(),
        )
        .into_iter()
        .collect();
        expected.insert(
            "OP_BIOMETRIC_UNLOCK_ENABLED".to_string(),
            "false".to_string(),
        );
        assert_eq!(env, expected);
        let cfg: Value = serde_json::from_str(
            &std::fs::read_to_string(s.root.path().join("posture/config")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            cfg,
            serde_json::from_str::<Value>(&manager::manager_config_content(
                &s.req.model,
                "/bin/rhapsodyd",
                "/repo/WORKFLOW.md",
                &s.real_home(),
                "42"
            ))
            .unwrap()
        );
        let args: Vec<_> = std::fs::read_to_string(s.root.path().join("posture/argv"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            args,
            manager::manager_args(&s.req.cwd, &s.req.model, &s.req.effort, "posture")
        );
        assert!(s.root.path().join("posture/cwd-empty").is_file());
        // Synthetic credential only. Never inspect the destination of a real login.
        let cred: Value = serde_json::from_slice(
            &std::fs::read(Path::new(&env["XDG_DATA_HOME"]).join("opencode/auth.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(cred.as_object().unwrap().len(), 1);
        assert_eq!(cred["openai"]["refresh"], "");
        session.stop().await.unwrap();
        s.assert_state_gone();
    }

    #[tokio::test]
    async fn manager_cache_seeded_with_models_catalogue() {
        let _env = crate::ENV_GUARD.write().await;
        let s = Setup::new(SUCCESS);
        let source = Path::new(&s.real_home()).join(".cache/opencode/models.json");
        let before = std::fs::read(&source).unwrap();
        let mtime = std::fs::metadata(&source).unwrap().modified().unwrap();
        let session = s.start_public().unwrap();
        let (_, err) = session.run_turn("catalogue", None, None, &|_| {}).await;
        assert!(err.is_none(), "{err:?}");
        assert_eq!(
            std::fs::read(s.root.path().join("catalogue/models.json")).unwrap(),
            before
        );
        let env = s.env("catalogue");
        assert!(Path::new(&env["XDG_CACHE_HOME"]).starts_with(s.state.path()));
        assert_eq!(std::fs::read(&source).unwrap(), before);
        assert_eq!(
            std::fs::metadata(&source).unwrap().modified().unwrap(),
            mtime
        );
        session.stop().await.unwrap();
        s.assert_state_gone();
    }

    #[tokio::test]
    async fn manager_cluster_credentials_survive_the_environment_allowlist() {
        let _env = crate::ENV_GUARD.write().await;
        let _sentinels = crate::cluster::TestEnv::install();
        let mut s = Setup::new(SUCCESS);
        s.runner.cfg.kubeconfig = "/fake/agent-kubeconfig".into();
        let session = s.start();
        let (_, err) = session.run_turn("cluster", None, None, &|_| {}).await;
        assert!(err.is_none(), "{err:?}");
        let env = s.env("cluster");
        assert_eq!(env["KUBECONFIG"], "/fake/agent-kubeconfig");
        assert!(!env.values().any(|v| v.contains("operator-sentinel")));
        let config: Value = serde_json::from_str(&env["OPENCODE_CONFIG_CONTENT"]).unwrap();
        assert_eq!(config["permission"]["*"], "deny");
        assert_eq!(config["tools"]["bash"], false);
        assert_eq!(config["permission"]["read"]["*"], "deny");
        assert!(
            config["permission"]["read"]
                .as_object()
                .unwrap()
                .keys()
                .any(|p| p.ends_with("/.kube/*"))
        );
        session.stop().await.unwrap();
        s.assert_state_gone();
    }

    #[tokio::test]
    async fn missing_catalogue_is_a_typed_reason() {
        let _env = crate::ENV_GUARD.write().await;
        let s = Setup::new(SUCCESS);
        std::fs::remove_file(Path::new(&s.real_home()).join(".cache/opencode/models.json"))
            .unwrap();
        let result = s.start_public();
        assert!(
            matches!(result, Err(AgentError::Other(ref reason)) if reason == "no OpenCode model catalogue; run opencode once as the daemon's user")
        );
        assert!(!s.root.path().join("catalogue").exists());
        s.assert_state_gone();
    }

    #[tokio::test]
    async fn manager_session_result_text_is_final_text() {
        let _env = crate::ENV_GUARD.read().await;
        let s = Setup::new(SUCCESS);
        let session = s.start();
        let (tr, err) = session.run_turn("result", None, None, &|_| {}).await;
        assert!(err.is_none(), "{err:?}");
        assert_eq!(tr.result_text, "final decision");
    }

    #[tokio::test]
    async fn manager_session_turn_error_is_an_error() {
        let _env = crate::ENV_GUARD.read().await;
        let s = Setup::new(
            r#"printf '%s\n' '{"type":"error","error":{"name":"ProviderModelNotFoundError","data":{"message":"missing model"}}}'"#,
        );
        let session = s.start();
        let (tr, err) = session.run_turn("error", None, None, &|_| {}).await;
        assert_eq!(tr.status, TURN_FAILED);
        assert!(
            matches!(err, Some(AgentError::Other(ref reason)) if reason.contains("ProviderModelNotFoundError"))
        );
    }

    #[tokio::test]
    async fn manager_session_401_is_a_typed_auth_error() {
        let _env = crate::ENV_GUARD.read().await;
        let measured = include_str!("../../../../harness/harness-spike/opencode/failure-401.jsonl");
        for raw in [
            measured,
            r#"{"type":"error","error":{"name":"APIError","data":{"message":"invalidated oauth token"}}}"#,
        ] {
            let s = Setup::new(&format!("printf '%s\\n' '{}'", raw.trim()));
            let session = s.start();
            let (tr, err) = session.run_turn("auth", None, None, &|_| {}).await;
            assert_eq!(tr.status, TURN_FAILED);
            assert!(matches!(err, Some(AgentError::AuthFailed(_))), "{err:?}");
        }
    }

    #[tokio::test]
    async fn manager_run_dir_removed_on_every_exit() {
        let _env = crate::ENV_GUARD.read().await;
        for (output, timeout) in [(SUCCESS, false), ("exit 1", false), ("sleep 30", true)] {
            let mut s = Setup::new(output);
            if timeout {
                s.req.run_timeout_ms = 50;
            }
            let session = s.start();
            let (_, err) = session.run_turn("cleanup", None, None, &|_| {}).await;
            if timeout {
                assert_eq!(err, Some(AgentError::TurnTimeout));
            }
            session.stop().await.unwrap();
            s.assert_state_gone();
            drop(session);
            s.assert_state_gone();
        }
        let s = Setup::new(SUCCESS);
        drop(s.start()); // no turn ever started
        s.assert_state_gone();
        let s = Setup::new(SUCCESS);
        std::fs::write(&s.runner.cfg.auth_source, "malformed-test-only").unwrap();
        assert!(
            s.runner
                .start_manager_session_in(s.req.clone(), Issue::default(), None, s.real_home())
                .is_err()
        );
        s.assert_state_gone();
        let s = Setup::new("sleep 30");
        let session = s.start();
        assert!(
            tokio::time::timeout(
                Duration::from_millis(100),
                session.run_turn("cancel", None, None, &|_| {})
            )
            .await
            .is_err()
        );
        drop(session); // cancellation bypasses stop
        s.assert_state_gone();
    }

    #[tokio::test]
    async fn concurrent_manager_sessions_are_isolated() {
        let _env = crate::ENV_GUARD.read().await;
        let s = Setup::new(&format!("sleep 0.2\n{SUCCESS}"));
        let a = s.start();
        let mut second = s.req.clone();
        second.cwd = s.root.path().join("cwd-b").to_string_lossy().into_owned();
        second.config_dir = s
            .root
            .path()
            .join("config-b")
            .to_string_lossy()
            .into_owned();
        std::fs::create_dir(&second.cwd).unwrap();
        std::fs::create_dir(&second.config_dir).unwrap();
        let b = s
            .runner
            .start_manager_session_in(second.clone(), Issue::default(), None, s.real_home())
            .unwrap();
        let (ra, rb) = tokio::join!(
            a.run_turn("a", None, None, &|_| {}),
            b.run_turn("b", None, None, &|_| {})
        );
        assert!(ra.1.is_none() && rb.1.is_none(), "{ra:?}, {rb:?}");
        let ea = s.env("a");
        let eb = s.env("b");
        assert_ne!(s.req.cwd, second.cwd);
        for (label, cwd) in [("a", &s.req.cwd), ("b", &second.cwd)] {
            let args = std::fs::read_to_string(s.root.path().join(label).join("argv")).unwrap();
            assert!(args.contains(cwd));
            assert!(s.root.path().join(label).join("cwd-empty").is_file());
        }
        for key in [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "XDG_STATE_HOME",
        ] {
            assert_ne!(ea[key], eb[key]);
        }
        assert_ne!(
            Path::new(&ea["XDG_DATA_HOME"]).join("opencode/auth.json"),
            Path::new(&eb["XDG_DATA_HOME"]).join("opencode/auth.json")
        );
        a.stop().await.unwrap();
        assert!(
            Path::new(&eb["XDG_DATA_HOME"])
                .join("opencode/auth.json")
                .is_file()
        );
        b.stop().await.unwrap();
        s.assert_state_gone();
    }

    #[tokio::test]
    async fn missing_real_home_is_a_typed_error() {
        let _env = crate::ENV_GUARD.write().await;
        let s = Setup::new(SUCCESS);
        let saved = std::env::var_os("HOME");
        unsafe { std::env::remove_var("HOME") };
        let result = s
            .runner
            .start_manager_session(s.req.clone(), Issue::default(), None);
        unsafe {
            if let Some(v) = saved {
                std::env::set_var("HOME", v);
            }
        };
        assert!(
            matches!(result, Err(AgentError::Other(ref reason)) if reason.starts_with("manager_home_missing:"))
        );
        s.assert_state_gone();
        assert!(!s.root.path().join("posture").exists());
    }

    #[tokio::test]
    async fn manager_timeout_covers_closed_stdout() {
        let _env = crate::ENV_GUARD.read().await;
        let mut s = Setup::new("exec 1>&-\nsleep 30");
        s.req.run_timeout_ms = 50;
        let session = s.start();
        let result = tokio::time::timeout(
            Duration::from_millis(500),
            session.run_turn("closed", None, None, &|_| {}),
        )
        .await;
        assert!(
            matches!(result, Ok((_, Some(AgentError::TurnTimeout)))),
            "closed stdout must not bypass manager deadline: {result:?}"
        );
        drop(session);
        s.assert_state_gone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opencode::testdir::TempDir;
    use crate::{ENV_GUARD, EVENT_NOTIFICATION, Runner as _};
    use std::sync::Arc;

    #[tokio::test]
    async fn an_open_tool_still_obeys_the_turn_deadline() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let script = write_script(
            &scripts,
            "open.sh",
            r#"printf '%s\n' '{"type":"tool_use","sessionID":"ses_x","part":{"id":"prt_wait","tool":"bash","state":{"status":"running"}}}'
sleep 30
"#,
        );
        let root = TempDir::new();
        let state = TempDir::new();
        let auth = seeded_auth(&scripts);
        let mut runner = runner_for(&script, &root, &auth, &state.path().to_string_lossy());
        runner.cfg.turn_timeout = Duration::from_secs(1);
        let session = runner
            .start_session(&make_ws(&root, "ws"), issue("OPEN-1208"), None)
            .await
            .unwrap();
        let (seen, on_event) = collector();
        let (result, error) = session.run_turn("p", None, None, &on_event).await;
        assert_eq!(error, Some(AgentError::TurnTimeout));
        assert_eq!(result.status, TURN_TIMED_OUT);
        assert!(
            events_of(&seen)
                .iter()
                .any(|e| e.tool_calls.iter().any(|c| c.open)),
            "tool really started before deadline"
        );
        assert_eq!(
            events_of(&seen).last().unwrap().event_type,
            EVENT_TURN_FAILED
        );
    }

    /// A fake `opencode` that reproduces the ONE failure this adapter exists to prevent.
    ///
    /// ⚠️ It models the real hazard rather than mimicking a success: on entry it tries to
    /// `mkdir "$XDG_DATA_HOME/opencode/.lock"`, and **if that directory already exists it behaves
    /// exactly as a real opencode turn that loses the `database is locked` race** — nothing at all
    /// on stdout, the CLI's own two-line error on stderr, exit 1. `$XDG_DATA_HOME/opencode/` is
    /// where the real SQLite database lives, so "two turns reached the same state directory" is the
    /// same condition in the fake and in the CLI.
    ///
    /// That is what makes the concurrency test below a real test: delete the per-run isolation and
    /// it goes red the way production does, with an empty event stream, rather than staying green
    /// because a stub always succeeds.
    const FAKE_OPENCODE: &str = r#"
set -u
lock="$XDG_DATA_HOME/opencode/.lock"
if ! mkdir "$lock" 2>/dev/null; then
  # A real losing turn: zero events, the reason only on stderr, exit 1.
  printf 'Error: Unexpected error\n' >&2
  printf 'database is locked\n' >&2
  exit 1
fi
# The session id is derived from the state directory, so two isolated turns necessarily report
# different ones — the real CLI mints a random `ses_…` per session and the committed
# `concurrency-trials-isolated-xdg.txt` shows ten isolated turns with ten distinct ids.
sid="ses_$(basename "$XDG_DATA_HOME" | tr -cd 'A-Za-z0-9')"
printf '{"type":"step_start","sessionID":"%s","part":{"type":"step-start"}}\n' "$sid"
# Hold the state directory long enough that a concurrent partner really does overlap with it.
sleep 0.4
printf '{"type":"tool_use","sessionID":"%s","part":{"type":"tool","tool":"read","state":{"status":"completed","input":{"filePath":"/x"},"output":"ok"}}}\n' "$sid"
printf '{"type":"text","sessionID":"%s","part":{"type":"text","text":"done"}}\n' "$sid"
printf '{"type":"step_finish","sessionID":"%s","part":{"type":"step-finish","reason":"stop","tokens":{"total":10,"input":6,"output":3,"reasoning":1,"cache":{"write":0,"read":0}}}}\n' "$sid"
exit 0
"#;

    fn write_script(dir: &TempDir, name: &str, body: &str) -> String {
        let p = dir.path().join(name);
        let bridge = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../harness/stubs/fake-opencode-server.py");
        std::fs::write(
            &p,
            format!(
                "if [ \"$1\" = serve ]; then exec python3 '{}' \"$0\" \"$@\"; fi\n{body}",
                bridge.display()
            ),
        )
        .expect("write fake opencode");
        p.to_string_lossy().into_owned()
    }

    fn seeded_auth(dir: &TempDir) -> String {
        let p = dir.path().join("auth.json");
        std::fs::write(&p, b"{\"fireworks-ai\":{\"type\":\"api\"}}").expect("write auth");
        p.to_string_lossy().into_owned()
    }

    fn make_ws(root: &TempDir, id: &str) -> String {
        let p = root.path().join(id);
        std::fs::create_dir_all(&p).expect("create workspace");
        // The runner's containment invariant compares canonical paths; on macOS `/var` is a symlink
        // to `/private/var`, so both sides must be canonicalized the same way.
        std::fs::canonicalize(&p)
            .expect("canonicalize workspace")
            .to_string_lossy()
            .into_owned()
    }

    fn root_path(root: &TempDir) -> String {
        std::fs::canonicalize(root.path())
            .expect("canonicalize root")
            .to_string_lossy()
            .into_owned()
    }

    fn issue(identifier: &str) -> rhapsody_core::Issue {
        rhapsody_core::Issue {
            id: identifier.to_string(),
            identifier: identifier.to_string(),
            ..Default::default()
        }
    }

    fn runner_for(script: &str, root: &TempDir, auth: &str, state_root: &str) -> Runner {
        Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root_path(root),
            turn_timeout: std::time::Duration::from_secs(30),
            auth_source: auth.to_string(),
            state_root: state_root.to_string(),
            ..Default::default()
        })
    }

    /// Collects the normalized events a turn emits, so assertions are on the EVENT STREAM.
    fn collector() -> (Arc<Mutex<Vec<Event>>>, impl Fn(Event) + Send + Sync) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        (seen, move |e: Event| {
            sink.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(e);
        })
    }

    fn events_of(seen: &Arc<Mutex<Vec<Event>>>) -> Vec<Event> {
        seen.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[tokio::test]
    async fn limit_error_emits_observation_but_remains_a_failed_turn() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let script = write_script(
            &scripts,
            "limit.sh",
            r#"printf '%s\n' '{"type":"error","error":{"name":"APIError","data":{"message":"usage limit","statusCode":429,"isRetryable":true,"responseBody":"{\"error\":{\"code\":\"usage_limit_reached\",\"resets_at\":1791312600}}"}}}'
exit 1"#,
        );
        let auth = seeded_auth(&scripts);
        let root = TempDir::new();
        let state = TempDir::new();
        let mut runner = runner_for(&script, &root, &auth, &state.path().to_string_lossy());
        runner.cfg.model = "fireworks-ai/test".into();
        let sess = runner
            .start_session(&make_ws(&root, "limit"), issue("LIMIT-1"), None)
            .await
            .unwrap();
        let (seen, on_event) = collector();
        let (tr, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_some());
        assert_eq!(tr.status, TURN_FAILED);
        assert_eq!(sess.account_oauth(), Some(false));
        let events = events_of(&seen);
        assert_eq!(
            events
                .iter()
                .filter(|e| e.event_type == crate::EVENT_LIMIT_OBSERVED)
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| e.event_type == EVENT_TURN_FAILED)
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .find_map(|e| e.limit.as_ref())
                .unwrap()
                .windows[0]
                .resets_at_s,
            1791312600
        );
        // This test intentionally failed; remove the retained synthetic session too.
        sess.stop().await.unwrap();
        std::fs::remove_dir_all(state.path()).unwrap();
    }

    // ⚠️⚠️ THE ACCEPTANCE TEST. "Two concurrent opencode runs lose no turns. Assert on the event
    // streams, not on exit codes — the failure mode is an empty stream with exit 1."
    //
    // Both turns run at once against a runner whose fake CLI refuses any state directory that is
    // already in use. They pass only because each SESSION was provisioned its own `XDG_DATA_HOME`.
    #[tokio::test]
    async fn two_concurrent_turns_lose_no_turns() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let script = write_script(&scripts, "fake-opencode.sh", FAKE_OPENCODE);
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws_a = make_ws(&root, "a");
        let ws_b = make_ws(&root, "b");

        let runner = Arc::new(runner_for(
            &script,
            &root,
            &auth,
            &state_root.path().to_string_lossy(),
        ));
        let sess_a = runner
            .start_session(&ws_a, issue("STUDIO-902-A"), None)
            .await
            .expect("session a");
        let sess_b = runner
            .start_session(&ws_b, issue("STUDIO-902-B"), None)
            .await
            .expect("session b");

        let (seen_a, on_a) = collector();
        let (seen_b, on_b) = collector();
        let (res_a, res_b) = tokio::join!(
            sess_a.run_turn("prompt a", None, None, &on_a),
            sess_b.run_turn("prompt b", None, None, &on_b),
        );

        for (label, (tr, err), seen) in [("a", res_a, &seen_a), ("b", res_b, &seen_b)] {
            let evs = events_of(seen);
            // The event stream first: a lost turn emits NOTHING, which is the shape being ruled out.
            assert!(
                !evs.is_empty(),
                "turn {label} emitted an EMPTY event stream — the `database is locked` signature"
            );
            assert!(
                evs.iter().any(|e| e.event_type == EVENT_SESSION_STARTED),
                "turn {label} never established a session: {evs:#?}"
            );
            assert!(
                evs.iter().any(|e| e.event_type == EVENT_TURN_COMPLETED),
                "turn {label} never completed: {evs:#?}"
            );
            assert!(
                !evs.iter().any(|e| e.event_type == EVENT_TURN_FAILED),
                "turn {label} reported a failure: {evs:#?}"
            );
            assert_eq!(tr.status, TURN_SUCCEEDED, "turn {label}: {err:?}");
            assert_eq!(tr.result_text, "done", "turn {label}");
            assert!(err.is_none(), "turn {label}: {err:?}");
        }

        // ⚠️ And the reason they both survived: two DIFFERENT state directories, hence two different
        // session ids. Equal ids here would mean one directory was shared and the test passed by
        // luck rather than by isolation.
        assert_ne!(
            sess_a.thread_id(),
            sess_b.thread_id(),
            "both turns reported the same session id, so they shared a state directory"
        );
        assert!(sess_a.thread_id().starts_with("ses_"));
    }

    /// The same fake, proving the test above can actually fail: pointed at ONE shared state
    /// directory, a concurrent pair really does lose a turn, and it loses it as an EMPTY event
    /// stream. Without this, "both turns completed" could just mean the stub never refuses
    /// anything.
    #[tokio::test]
    async fn sharing_one_state_directory_loses_a_turn_with_an_empty_stream() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let script = write_script(&scripts, "fake-opencode.sh", FAKE_OPENCODE);
        let root = TempDir::new();
        let ws = make_ws(&root, "shared");
        // One directory, pre-created and seeded exactly as `RunState` would, then handed to both
        // turns directly — the "no isolation" arrangement this adapter exists to avoid.
        let shared = TempDir::new();
        std::fs::create_dir_all(shared.path().join("opencode")).expect("mkdir");

        let run_one = |label: &'static str| {
            let script = script.clone();
            let ws = ws.clone();
            let xdg = shared.path().to_string_lossy().into_owned();
            async move {
                let out = tokio::process::Command::new("bash")
                    .arg(&script)
                    .current_dir(&ws)
                    .env("XDG_DATA_HOME", &xdg)
                    .output()
                    .await
                    .expect("spawn fake opencode");
                (label, out)
            }
        };
        let (a, b) = tokio::join!(run_one("a"), run_one("b"));

        let losers: Vec<&str> = [&a, &b]
            .iter()
            .filter(|(_, o)| !o.status.success())
            .map(|(l, _)| *l)
            .collect();
        assert_eq!(
            losers.len(),
            1,
            "exactly one of the pair must lose the race; got {losers:?}"
        );
        let (_, lost) = if losers[0] == "a" { &a } else { &b };
        assert!(
            lost.stdout.is_empty(),
            "the losing turn must emit ZERO events; got {:?}",
            String::from_utf8_lossy(&lost.stdout)
        );
        assert!(
            String::from_utf8_lossy(&lost.stderr).contains("database is locked"),
            "stderr must carry the real reason: {:?}",
            String::from_utf8_lossy(&lost.stderr)
        );
    }

    // ⚠️ The live token estimate must only ever go UP, and must finish at the turn total.
    //
    // The consumer (`rhapsody_orchestrator::agentupdate`) treats a notification's usage as
    // LAST-WINS, not additive, because claude's per-message usage is cumulative within a turn.
    // opencode's `step_finish.tokens` is PER STEP and resets every step, so forwarding it unchanged
    // would make the dashboard's live count fall at each step boundary and settle on one step's
    // figures. This pins the substitution that fixes it — and it is a regression test for a real
    // defect found by running the adapter against the live CLI, not a hypothetical.
    #[tokio::test]
    async fn live_usage_notifications_are_the_running_total_not_one_step() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        // Three steps of 10 billed tokens each: 6 in + 3 out + 1 reasoning (folded into output).
        // A raw string keeps the JSON's own quotes readable; `{reason}` is substituted by
        // `replace` rather than `format!` so no brace in the JSON needs doubling.
        let step = |reason: &str| {
            const TMPL: &str = r#"printf '{"type":"step_finish","sessionID":"ses_x","part":{"reason":"REASON","cost":0.125,"tokens":{"total":10,"input":6,"output":3,"reasoning":1,"cache":{"write":0,"read":0}}}}\n'
"#;
            TMPL.replace("REASON", reason)
        };
        let body = format!(
            "{}{}{}",
            step("tool-calls"),
            step("tool-calls"),
            step("stop")
        );
        let script = write_script(&scripts, "steps.sh", &body);
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");

        let runner = runner_for(&script, &root, &auth, &state_root.path().to_string_lossy());
        let sess = runner
            .start_session(&ws, issue("STUDIO-902"), None)
            .await
            .expect("session");
        let (seen, on_event) = collector();
        let (tr, err) = sess.run_turn("p", None, None, &on_event).await;
        assert_eq!(tr.status, TURN_SUCCEEDED, "{err:?}");

        let live: Vec<i64> = events_of(&seen)
            .iter()
            .filter(|e| e.event_type == EVENT_NOTIFICATION)
            .filter_map(|e| e.usage.map(|u| u.total_tokens))
            .collect();
        assert_eq!(
            live,
            vec![10, 20, 30],
            "each notification must carry the RUNNING total, not its own step's 10"
        );
        assert_eq!(
            tr.usage.total_tokens, 30,
            "and the committed turn total is the sum of every step"
        );
        // The invariant stated plainly: a last-wins consumer reading only the final notification
        // must land on the same number the turn commits.
        assert_eq!(live.last().copied(), Some(tr.usage.total_tokens));
        let costs: Vec<_> = events_of(&seen)
            .iter()
            .filter(|e| e.usage.is_some())
            .map(|e| e.cost_usd)
            .collect();
        assert_eq!(
            costs,
            [Some(0.125), Some(0.25), Some(0.375), Some(0.375)],
            "live and terminal dollars must sum every step exactly once"
        );
    }

    #[tokio::test]
    async fn non_steerable_runner_never_drains_an_undeliverable_mailbox_message() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let script = write_script(
            &scripts,
            "mailbox.sh",
            r#"sleep 0.1
printf '{"type":"step_finish","sessionID":"ses_mailbox","part":{"reason":"stop"}}\n'
"#,
        );
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let runner = runner_for(&script, &root, &auth, &state_root.path().to_string_lossy());
        let sess = runner
            .start_session(&ws, issue("STUDIO-1209"), None)
            .await
            .unwrap();
        let (tx, mut rx) = mpsc::channel(16);
        tx.try_send("OPERATOR MESSAGE: correct the scope".into())
            .unwrap();
        let (result, err) = sess.run_turn("Work", None, Some(&mut rx), &|_| {}).await;
        assert!(err.is_none(), "{err:?}");
        assert_eq!(result.status, TURN_SUCCEEDED);
        assert_eq!(
            rx.try_recv().unwrap(),
            "OPERATOR MESSAGE: correct the scope"
        );
    }

    // ⚠️ EVERY turn announces its session, and a continuation turn resumes with `-s <id>`.
    //
    // The consumer counts turns off `EVENT_SESSION_STARTED` (`agentupdate.rs` increments
    // `turn_count` and rebuilds `session_id` on each one), so emitting it only when the session id
    // is NEW would report every multi-turn run as a single turn forever. Claude emits one per turn
    // because each turn is a fresh process with its own `system/init`; this asserts opencode does
    // the same, and that turn 2 really did carry the resume flag.
    #[tokio::test]
    async fn every_turn_announces_its_session_and_turn_two_resumes() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let argv_log = scripts.path().join("argv.log");
        // Appends its whole argv per invocation, then emits a one-step turn with a fixed session
        // id. A raw string keeps the shell and JSON quoting readable; LOG is substituted rather
        // than formatted so no brace or dollar needs escaping.
        const TMPL: &str = r#"printf '%s\n' "$*" >> "LOG"
printf '{"type":"step_finish","sessionID":"ses_stable","part":{"reason":"stop"}}\n'
"#;
        let body = TMPL.replace("LOG", &argv_log.display().to_string());
        let script = write_script(&scripts, "twoturn.sh", &body);
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");

        let runner = runner_for(&script, &root, &auth, &state_root.path().to_string_lossy());
        let sess = runner
            .start_session(&ws, issue("STUDIO-902"), None)
            .await
            .expect("session");

        let (seen, on_event) = collector();
        for turn in 1..=2 {
            let (tr, err) = sess.run_turn("p", None, None, &on_event).await;
            assert_eq!(tr.status, TURN_SUCCEEDED, "turn {turn}: {err:?}");
        }

        let starts = events_of(&seen)
            .iter()
            .filter(|e| e.event_type == EVENT_SESSION_STARTED)
            .count();
        assert_eq!(
            starts, 2,
            "one session event PER TURN — the consumer counts turns with them"
        );

        let log = std::fs::read_to_string(&argv_log).expect("argv log");
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2, "two invocations: {lines:?}");
        assert!(
            !lines[0].contains("-s "),
            "turn 1 must not resume: {}",
            lines[0]
        );
        assert!(
            lines[1].contains("-s ses_stable"),
            "turn 2 must resume the captured session: {}",
            lines[1]
        );
        // And the session/turn pair the orchestrator reads is the second turn's.
        assert_eq!(sess.thread_id(), "ses_stable");
        assert_eq!(sess.id(), "ses_stable-2");
    }

    // ⚠️ An in-band `error` line is reported ONCE, the way claude reports its own failure once.
    //
    // The line is already surfaced as an `EVENT_TURN_FAILED` inside the read loop (its classifier
    // sets `ok`), so a post-loop emit of the same failure would double it — and duplicates are not
    // cosmetic: `agentupdate.rs` appends every event to `re.recent_events` and `persist` writes it,
    // so the console and the run history would show each provider failure twice. Driven by the REAL
    // 401 capture (the whole measured stream is that one line, and the run it came from exited 1),
    // so this pins the shape the CLI actually produces rather than one this file invented.
    #[tokio::test]
    async fn an_in_band_error_is_reported_exactly_once() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let capture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../harness/harness-spike/opencode/failure-401.jsonl");
        let script = write_script(
            &scripts,
            "error401.sh",
            &format!("cat '{}'\nexit 1\n", capture.display()),
        );
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");

        let runner = runner_for(&script, &root, &auth, &state_root.path().to_string_lossy());
        let sess = runner
            .start_session(&ws, issue("STUDIO-902"), None)
            .await
            .expect("session");
        let (seen, on_event) = collector();
        let (tr, err) = sess.run_turn("p", None, None, &on_event).await;

        let evs = events_of(&seen);
        let failed: Vec<&Event> = evs
            .iter()
            .filter(|e| e.event_type == EVENT_TURN_FAILED)
            .collect();
        assert_eq!(
            failed.len(),
            1,
            "one provider failure must produce ONE turn_failed event: {evs:#?}"
        );
        assert!(
            failed[0].message.contains("status 401"),
            "the surviving event must carry the reason: {:?}",
            failed[0].message
        );
        assert!(
            !evs.iter().any(|e| e.event_type == EVENT_TURN_COMPLETED),
            "a failed turn must not also report completion: {evs:#?}"
        );
        assert_eq!(tr.status, TURN_FAILED);
        let msg = err.expect("an error line must be an error").to_string();
        assert!(msg.contains("turn_failed: APIError"), "{msg}");
    }

    // ⚠️ An EXPLICIT `opencode.turn_timeout_ms: 0` must mean one hour, not "every turn times out".
    //
    // `decode` defaults an ABSENT value to 3600000, but an explicit `0` — the natural way to write
    // "no limit", and where a negative value also lands via the orchestrator's `.max(0)` — reaches
    // the runner as `Duration::ZERO`, which would make the deadline already expired when the read
    // loop is entered. `claude::Runner::new` materializes the same input to one hour, and the two
    // backends must not read one operator input two different ways. The fake emits a clean terminal
    // turn, so a red assertion here means the deadline fired, not that the CLI failed.
    #[tokio::test]
    async fn an_explicit_zero_turn_timeout_means_one_hour_not_instant_expiry() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let script = write_script(
            &scripts,
            "clean.sh",
            "printf '{\"type\":\"text\",\"sessionID\":\"ses_x\",\"part\":{\"text\":\"done\"}}\n'\n\
             printf '{\"type\":\"step_finish\",\"sessionID\":\"ses_x\",\"part\":{\"reason\":\"stop\"}}\n'\n",
        );
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");

        let runner = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root_path(&root),
            // The defect's exact input, straight from config.
            turn_timeout: Duration::ZERO,
            auth_source: auth.clone(),
            state_root: state_root.path().to_string_lossy().into_owned(),
            ..Default::default()
        });
        let sess = runner
            .start_session(&ws, issue("STUDIO-902"), None)
            .await
            .expect("session");
        let (seen, on_event) = collector();
        let (tr, err) = sess.run_turn("p", None, None, &on_event).await;

        let evs = events_of(&seen);
        assert!(
            !evs.iter()
                .any(|e| e.event_type == EVENT_TURN_FAILED && e.message == "turn timeout"),
            "a zero turn timeout must not expire the turn: {evs:#?}"
        );
        assert_eq!(tr.status, TURN_SUCCEEDED, "{err:?}");
        assert_eq!(tr.result_text, "done");
        assert!(err.is_none(), "{err:?}");
    }

    // ⚠️ The empty-stream case as the RUNNER sees it: "stream ended with no terminal event" must be
    // a named, diagnosable failure, not an impossible state. The message has to carry the stderr,
    // because that is the only place the reason exists.
    #[tokio::test]
    async fn a_turn_with_zero_events_fails_with_the_stderr_reason() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let script = write_script(
            &scripts,
            "loser.sh",
            "printf 'Error: Unexpected error\\ndatabase is locked\\n' >&2\nexit 1\n",
        );
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");

        let runner = runner_for(&script, &root, &auth, &state_root.path().to_string_lossy());
        let sess = runner
            .start_session(&ws, issue("STUDIO-902"), None)
            .await
            .expect("session");
        let (seen, on_event) = collector();
        let (tr, err) = sess.run_turn("p", None, None, &on_event).await;

        let evs = events_of(&seen);
        assert_eq!(
            evs.len(),
            1,
            "host announces its session even when the model emits nothing"
        );
        assert_eq!(evs[0].event_type, EVENT_SESSION_STARTED);
        assert_eq!(tr.status, TURN_FAILED);
        let msg = err.expect("a zero-event turn must be an error").to_string();
        assert!(
            msg.contains("stream ended without a terminal step_finish"),
            "{msg}"
        );
        assert!(
            msg.contains("database is locked"),
            "the reason must survive: {msg}"
        );
    }

    // ⚠️ STUDIO-840/871, for THIS backend. The point is not that `kill_tree` works — `proctree.rs`
    // owns that test — but that this runner ARMS it: a turn killed by its deadline must take the
    // tool child the agent put in its OWN process group, not just the leader. A bare
    // `kill(-leader, SIGKILL)` here would leave the grandchild running and re-certify STUDIO-840.
    #[tokio::test]
    async fn a_deadline_kill_takes_a_tool_child_that_escaped_the_process_group() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let auth = seeded_auth(&scripts);
        let pgid_file = scripts.path().join("escaped.pgid");
        // `set -m` puts the background job in a process group of its OWN — exactly what the spike
        // measured opencode doing to the shell it runs a tool command in (2 of 3 descendants
        // survived a group kill, `harness/harness-spike/opencode/killtest.txt`). The child reports
        // its own pgid, written-then-renamed so a reader never sees a partial file.
        let body = format!(
            "set -m\n\
             bash -c 'ps -o pgid= -p $$ | tr -d \" \" > \"$1.tmp\"; mv \"$1.tmp\" \"$1\"; \
             while true; do sleep 3600; done' _ \"{p}\" &\n\
             set +m\n\
             while true; do sleep 3600; done\n",
            p = pgid_file.display()
        );
        let script = write_script(&scripts, "slow.sh", &body);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");

        let mut cfg = Config {
            command: format!("bash {script}"),
            workspace_root: root_path(&root),
            // Long enough for the grandchild to exist and report, short enough to keep the test fast.
            turn_timeout: std::time::Duration::from_secs(6),
            auth_source: auth.clone(),
            state_root: state_root.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        cfg.inject_mcp = false;
        let runner = Runner::new(cfg);
        let sess = runner
            .start_session(&ws, issue("STUDIO-902"), None)
            .await
            .expect("session");

        let (_seen, on_event) = collector();
        let (tr, err) = sess.run_turn("p", None, None, &on_event).await;
        assert_eq!(tr.status, TURN_TIMED_OUT, "{err:?}");
        assert!(matches!(err, Some(AgentError::TurnTimeout)), "{err:?}");

        let escaped: i32 = std::fs::read_to_string(&pgid_file)
            .expect("the fixture never reported an escaped process group")
            .trim()
            .parse()
            .expect("parse escaped pgid");
        // Assert on OS process state, never on a return value.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let survivors = live_in_group(escaped);
            if survivors.is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the escaped tool child survived the deadline kill: {survivors:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// Live (non-zombie) processes in `pgid`, as `ps` reports them.
    fn live_in_group(pgid: i32) -> Vec<String> {
        let out = std::process::Command::new("ps")
            .args(["-Ao", "pid=,pgid=,stat=,comm="])
            .output()
            .expect("ps");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let mut f = l.split_whitespace();
                let pid = f.next()?;
                let grp: i32 = f.next()?.parse().ok()?;
                let stat = f.next()?;
                let comm = f.next().unwrap_or("");
                (grp == pgid && !stat.starts_with('Z')).then(|| format!("{pid} {stat} {comm}"))
            })
            .collect()
    }

    // The loud-and-early refusal: no credential, no process. This is the "what an unsupported
    // capability does until slice 5" path, and the whole point is that it happens at
    // `start_session` rather than as a 401 mid-turn that reads like a provider problem.
    #[tokio::test]
    async fn start_session_refuses_a_missing_credential_before_spawning_anything() {
        let scripts = TempDir::new();
        let script = write_script(&scripts, "never-runs.sh", "touch \"$0.RAN\"\n");
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let state_root = TempDir::new();

        let runner = runner_for(
            &script,
            &root,
            &scripts.path().join("absent.json").to_string_lossy(),
            &state_root.path().to_string_lossy(),
        );
        let err = runner
            .start_session(&ws, issue("STUDIO-902"), None)
            .await
            .err()
            .expect("must refuse");
        assert!(
            err.to_string().starts_with("opencode_auth_missing:"),
            "{err}"
        );
        assert!(
            !std::path::Path::new(&format!("{script}.RAN")).exists(),
            "the refusal must happen before anything is spawned"
        );
    }

    // ⚠️ The prompt reaches the child in OPENCODE's tool spelling, as a positional argument, with
    // stdin closed. All three at once, because they are one decision: no mailbox, prompt on argv.
    #[tokio::test]
    async fn the_prompt_is_a_positional_in_opencodes_tool_spelling_and_stdin_is_closed() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let dump = scripts.path().join("argv.txt");
        let stdin_state = scripts.path().join("stdin.txt");
        let body = format!(
            "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"{argv}\"\n\
             if head -c 1 /dev/stdin >/dev/null 2>&1; then echo open > \"{si}\"; else echo closed > \"{si}\"; fi\n\
             printf '{{\"type\":\"step_finish\",\"sessionID\":\"ses_x\",\"part\":{{\"reason\":\"stop\"}}}}\\n'\n",
            argv = dump.display(),
            si = stdin_state.display()
        );
        let script = write_script(&scripts, "argv.sh", &body);
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");

        let runner = runner_for(&script, &root, &auth, &state_root.path().to_string_lossy());
        let sess = runner
            .start_session(&ws, issue("STUDIO-902"), None)
            .await
            .expect("session");
        let (_seen, on_event) = collector();
        let (tr, err) = sess
            .run_turn(
                "Call `mcp__symphony__symphony_handoff` when done.",
                None,
                None,
                &on_event,
            )
            .await;
        assert_eq!(tr.status, TURN_SUCCEEDED, "{err:?}");

        let argv: Vec<String> = std::fs::read_to_string(&dump)
            .expect("argv dump")
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            argv.last().map(String::as_str),
            Some("Call `symphony_symphony_handoff` when done."),
            "the prompt must be LAST and rewritten into opencode's spelling: {argv:?}"
        );
        assert!(
            !argv.iter().any(|a| a.contains("mcp__")),
            "no claude tool spelling may reach the child: {argv:?}"
        );
        assert_eq!(argv[0], "run");
        assert!(argv.contains(&"--dir".to_string()) && argv.contains(&ws));
    }

    #[tokio::test]
    async fn cluster_credentials_reach_the_spawned_child_on_every_turn() {
        let _env = ENV_GUARD.write().await;
        let _sentinels = crate::cluster::TestEnv::install();
        let scripts = TempDir::new();
        let dump = scripts.path().join("cluster-env.txt");
        let script = write_script(
            &scripts,
            "cluster.sh",
            &format!(
                "env > '{}'\nprintf '{{\"type\":\"step_finish\",\"sessionID\":\"ses_x\",\"part\":{{\"reason\":\"stop\"}}}}\\n'\n",
                dump.display()
            ),
        );
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let mut runner = runner_for(&script, &root, &auth, &state_root.path().to_string_lossy());
        runner.cfg.kubeconfig = "/fake/agent-kubeconfig".into();
        let session = runner
            .start_session(&ws, issue("CLUSTER-1"), None)
            .await
            .unwrap();
        for _ in 0..2 {
            let (tr, err) = session.run_turn("p", None, None, &|_| {}).await;
            assert_eq!(tr.status, TURN_SUCCEEDED, "{err:?}");
            let env = std::fs::read_to_string(&dump).unwrap();
            assert!(
                env.lines()
                    .any(|l| l == "KUBECONFIG=/fake/agent-kubeconfig")
            );
            assert!(!env.contains("operator-sentinel"));
            let text = env
                .lines()
                .find_map(|l| l.strip_prefix("OPENCODE_CONFIG_CONTENT="))
                .unwrap();
            let config: serde_json::Value = serde_json::from_str(text).unwrap();
            assert!(
                config["permission"]["read"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .any(|p| p.ends_with("/.ssh/*"))
            );
            assert!(
                config["permission"]["bash"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .any(|p| p.contains(".kube"))
            );
        }
    }

    // STUDIO-1584: the 1Password env reaches the opencode executor child too, in the legacy posture.
    #[tokio::test]
    async fn the_child_gets_the_onepassword_token_and_biometric_disable() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let dump = scripts.path().join("op-env.txt");
        let body = format!(
            "env > \"{d}\"\n\
             printf '{{\"type\":\"step_finish\",\"sessionID\":\"ses_x\",\"part\":{{\"reason\":\"stop\"}}}}\\n'\n",
            d = dump.display()
        );
        let script = write_script(&scripts, "op-env.sh", &body);
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");

        let mut cfg = Config {
            command: format!("bash {script}"),
            workspace_root: root_path(&root),
            turn_timeout: std::time::Duration::from_secs(30),
            auth_source: auth.clone(),
            state_root: state_root.path().to_string_lossy().into_owned(),
            tracker_api_key: "lin_api_SECRET".to_string(),
            ..Default::default()
        };
        cfg.inject_mcp = false;
        let runner = Runner::new(cfg);
        let sess = runner
            .start_session(&ws, issue("STUDIO-1584"), None)
            .await
            .expect("session");
        sess.set_onepassword_token(Some("ops_sentinel_value".to_string()));
        sess.set_github_auth(Some(Arc::new(
            rhapsody_workspace::github::RunAuth::new("fake-studio49dev-token".into()).unwrap(),
        )));
        let (_seen, on_event) = collector();
        let (tr, err) = sess.run_turn("p", None, None, &on_event).await;
        assert_eq!(tr.status, TURN_SUCCEEDED, "{err:?}");

        let text = std::fs::read_to_string(&dump).expect("env dump");
        let get = |k: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(&format!("{k}=")))
                .map(str::to_string)
        };
        assert_eq!(
            get("OP_SERVICE_ACCOUNT_TOKEN").as_deref(),
            Some("ops_sentinel_value")
        );
        assert_eq!(get("OP_BIOMETRIC_UNLOCK_ENABLED").as_deref(), Some("false"));
        assert_eq!(get("GH_TOKEN").as_deref(), Some("fake-studio49dev-token"));
        assert_eq!(get("GIT_SSH_COMMAND").as_deref(), Some("false"));
        assert_eq!(
            std::fs::read_dir(get("GH_CONFIG_DIR").unwrap())
                .unwrap()
                .count(),
            0
        );
    }

    // ⚠️ The env the child actually gets: a PRIVATE XDG_DATA_HOME (never the operator's), the "me"
    // identity that the injected MCP server defaults its tools to, and no tracker credential.
    #[tokio::test]
    async fn the_child_gets_a_private_xdg_and_no_tracker_credential() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let dump = scripts.path().join("env.txt");
        let body = format!(
            "env > \"{d}\"\n\
             printf '{{\"type\":\"step_finish\",\"sessionID\":\"ses_x\",\"part\":{{\"reason\":\"stop\"}}}}\\n'\n",
            d = dump.display()
        );
        let script = write_script(&scripts, "env.sh", &body);
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");

        let mut cfg = Config {
            command: format!("bash {script}"),
            workspace_root: root_path(&root),
            turn_timeout: std::time::Duration::from_secs(30),
            auth_source: auth.clone(),
            state_root: state_root.path().to_string_lossy().into_owned(),
            tracker_api_key: "lin_api_SECRET".to_string(),
            ..Default::default()
        };
        cfg.inject_mcp = false;
        let runner = Runner::new(cfg);
        let sess = runner
            .start_session(&ws, issue("STUDIO-902"), None)
            .await
            .expect("session");
        sess.set_run_id(77);
        let (_seen, on_event) = collector();
        let (tr, err) = sess.run_turn("p", None, None, &on_event).await;
        assert_eq!(tr.status, TURN_SUCCEEDED, "{err:?}");

        let text = std::fs::read_to_string(&dump).expect("env dump");
        let get = |k: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(&format!("{k}=")))
                .map(str::to_string)
        };
        let xdg = get("XDG_DATA_HOME").expect("XDG_DATA_HOME must be set");
        assert!(
            xdg.starts_with(&state_root.path().to_string_lossy().into_owned()),
            "the child must get its PRIVATE state dir, got {xdg}"
        );
        assert!(
            std::path::Path::new(&xdg)
                .join("opencode/auth.json")
                .is_file(),
            "the private state dir must carry the seeded credential"
        );
        assert_eq!(get("SYMPHONY_ISSUE").as_deref(), Some("STUDIO-902"));
        assert_eq!(get("SYMPHONY_RUN_ID").as_deref(), Some("77"));
        assert_eq!(get("COMPOSE_PROJECT_NAME").as_deref(), Some("rhapsody-77"));
        assert!(
            !text.contains("lin_api_SECRET"),
            "the tracker credential must be withheld by VALUE, not only by name"
        );
    }

    // `stop` really releases the state directory — unlike claude's no-op, this backend holds a
    // resource past the turn, and a daemon that leaked one per run would fill the disk.
    #[tokio::test]
    async fn stop_removes_the_private_state_directory() {
        let scripts = TempDir::new();
        let script = write_script(&scripts, "noop.sh", "exit 0\n");
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");

        let runner = runner_for(&script, &root, &auth, &state_root.path().to_string_lossy());
        let sess = runner
            .start_session(&ws, issue("STUDIO-902"), None)
            .await
            .expect("session");
        let before: Vec<_> = std::fs::read_dir(state_root.path())
            .expect("read")
            .filter_map(Result::ok)
            .collect();
        assert_eq!(before.len(), 1, "one state dir was provisioned");

        sess.stop().await.expect("stop");
        let after: Vec<_> = std::fs::read_dir(state_root.path())
            .expect("read")
            .filter_map(Result::ok)
            .map(|e| e.file_name())
            .collect();
        assert!(
            after.is_empty(),
            "stop must remove the state dir, left: {after:?}"
        );
    }

    // A turn is refused if the workspace escapes the configured root — the same containment
    // invariant the claude runner enforces, not a weaker one because this backend is newer.
    #[tokio::test]
    async fn a_workspace_outside_the_root_is_refused() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let script = write_script(&scripts, "noop.sh", "exit 0\n");
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let outside = TempDir::new();
        let ws = make_ws(&outside, "elsewhere");

        let runner = runner_for(&script, &root, &auth, &state_root.path().to_string_lossy());
        let sess = runner
            .start_session(&ws, issue("STUDIO-902"), None)
            .await
            .expect("session");
        let (_seen, on_event) = collector();
        let (tr, err) = sess.run_turn("p", None, None, &on_event).await;
        assert_eq!(tr.status, TURN_FAILED);
        assert!(
            err.is_some(),
            "a workspace outside the root must be refused"
        );
    }

    /// STUDIO-1468 (review B1): the gate is only live because the REAL opencode runner exposes its
    /// configured command to it. The acceptance tests in `rhapsody-orchestrator` drive the stand-in
    /// `agentfake::Fake` with the command injected by hand, so before this test they never touched
    /// this wiring — returning `None` here left the whole workspace green while the gate went inert
    /// in production. MUTATION: return `None` here and this test reds.
    #[test]
    fn opencode_runner_exposes_its_configured_command_to_the_version_gate() {
        let r = Runner::new(Config {
            command: "my-opencode".to_string(),
            ..Default::default()
        });
        assert_eq!(r.cli_command().as_deref(), Some("my-opencode"));
    }

    /// CAPABILITY HONESTY (design §8; the ticket's mutation discipline). Every declared capability
    /// the committed STUDIO-869 capture can witness is crossed against it, so a declaration that
    /// claims something the measured CLI does not do reds here rather than silently breaking the
    /// refusal logic. Committed in-tree; no provider or CLI needed.
    #[test]
    fn declared_capabilities_match_the_committed_capture() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../harness/harness-spike/opencode");
        let read = |name: &str| {
            let p = root.join(name);
            std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
        };
        let happy = read("happy.jsonl");
        let resume = read("resume.jsonl");
        let caps = *Runner::new(Config::default()).capabilities();
        assert_eq!(
            crate::harness::declared_capabilities(HarnessId::Opencode),
            caps,
            "the by-name reader must return the SAME constant this adapter declares"
        );

        // events: FileLevel — the happy capture carries typed read/edit/bash tool events, the
        // granularity a command-only harness (codex) cannot reach.
        assert_eq!(
            caps.events,
            EventFidelity::Structured {
                tool_level: ToolEventGranularity::FileLevel
            }
        );
        assert!(
            happy.contains("\"tool\":\"read\"")
                && happy.contains("\"tool\":\"edit\"")
                && happy.contains("\"tool\":\"bash\""),
            "FileLevel evidence: happy.jsonl must carry typed read/edit/bash events"
        );

        // mcp: true + tool_naming: ServerUnderscoreTool — the capture calls the daemon's own tool
        // and spells it `<server>_<tool>`.
        assert!(
            caps.mcp,
            "the capture proves opencode reaches the daemon's tools"
        );
        assert!(
            happy.contains("symphony_symphony_state"),
            "ServerUnderscoreTool evidence: happy.jsonl must name the daemon's tool that way"
        );
        assert_eq!(caps.tool_naming, ToolNaming::ServerUnderscoreTool);

        // The captured same-ID continuation is retained, now through HTTP (STUDIO-1208).
        assert_eq!(caps.resume, Resume::Protocol);
        let session_id = |text: &str| {
            text.split("\"sessionID\":\"")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .map(str::to_string)
        };
        let happy_sid = session_id(&happy).expect("happy capture carries a sessionID");
        let resume_sid = session_id(&resume).expect("resume capture carries a sessionID");
        assert_eq!(
            happy_sid, resume_sid,
            "resume evidence: the resume capture must continue the happy capture's session"
        );

        // opencode has approval (`--auto`), not a sandbox mode or a tool allowlist; it honours MCP
        // and that approval at once, so the pair is independent.
        assert_eq!(caps.sandbox, Sandbox::None);
        assert_eq!(caps.mcp_sandbox, McpSandboxCoupling::Independent);

        // stdin: ClosedAtStart is the measured difference from claude; the runner test
        // `the_prompt_is_a_positional_...` asserts the child observes it closed.
        assert_eq!(caps.stdin, StdinPolicy::ClosedAtStart);
    }

    // ⚠️ §9.4 mutation target: the turn must revoke its capability BEFORE the process-tree kill can
    // block. The production `TurnTeardown::drop` delegates to `teardown_turn`, so swapping the two
    // calls there — the exact reordering that used to leave every test green — reds this.
    #[test]
    fn teardown_revokes_the_capability_before_it_kills_the_process_tree() {
        let log = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        let revoke_sink = Arc::clone(&log);
        let kill_sink = Arc::clone(&log);
        teardown_turn(
            || revoke_sink.lock().expect("log").push("revoke"),
            || kill_sink.lock().expect("log").push("kill-tree"),
        );
        assert_eq!(
            *log.lock().expect("log"),
            vec!["revoke", "kill-tree"],
            "the turn capability must be revoked before the process-tree kill can block"
        );
    }

    // ---------------------------------------------------------------------------------------------
    // STUDIO-1043: a cut-off run keeps its session and the retry resumes it.
    // ---------------------------------------------------------------------------------------------

    /// A fake opencode that begins a session (`ses_cut`) and then blocks past the turn deadline —
    /// the shape of the STUDIO-1002 attempt 1 that burned an hour and was killed by `turn_timeout`.
    const FAKE_CUT_OFF: &str = r#"
printf '{"type":"step_start","sessionID":"ses_cut","part":{"type":"step-start"}}\n'
sleep 30
"#;

    fn record_file(state_root: &str, issue: &str) -> std::path::PathBuf {
        crate::opencode::resume::record_path(state_root, issue).expect("record path")
    }

    /// The per-session state directories under `state_root` (excluding the resume-record dir).
    fn session_dirs(state_root: &std::path::Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(state_root)
            .expect("read state root")
            .filter_map(Result::ok)
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("rhapsody-opencode-") && n != "rhapsody-opencode-resume")
            .collect();
        v.sort();
        v
    }

    fn runner_with(
        script: &str,
        root: &TempDir,
        auth: &str,
        state_root: &str,
        model: &str,
        timeout_secs: u64,
    ) -> Runner {
        Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root_path(root),
            turn_timeout: std::time::Duration::from_secs(timeout_secs),
            auth_source: auth.to_string(),
            state_root: state_root.to_string(),
            model: model.to_string(),
            ..Default::default()
        })
    }

    /// An engine switch must not adopt an unrelated retained session for the same ticket.
    #[tokio::test]
    async fn fresh_session_does_not_adopt_a_retained_opencode_session() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();
        let auth = seeded_auth(&scripts);
        let cut = write_script(&scripts, "cut.sh", FAKE_CUT_OFF);
        let runner = runner_with(&cut, &root, &auth, &sr, "m", 1);
        let sess = runner
            .start_session(&ws, issue("STUDIO-1125"), None)
            .await
            .unwrap();
        let (_, err) = sess.run_turn("old engine", None, None, &|_| {}).await;
        assert!(err.is_some());
        sess.stop().await.unwrap();
        drop(sess);
        assert!(record_file(&sr, "STUDIO-1125").exists());
        let argv_log = scripts.path().join("argv.txt");
        let clean = write_script(
            &scripts,
            "fresh.sh",
            &format!(
                "printf '%s\\n' \"$*\" > '{}'\nprintf '{{\"type\":\"step_finish\",\"sessionID\":\"ses_new\",\"part\":{{\"reason\":\"stop\"}}}}\\n'\n",
                argv_log.display()
            ),
        );
        let fresh_runner = runner_with(&clean, &root, &auth, &sr, "m", 30);
        let fresh = fresh_runner
            .start_fresh_session(&ws, issue("STUDIO-1125"), None)
            .await
            .unwrap();
        assert_eq!(fresh.thread_id(), "");
        let (_, err) = fresh.run_turn("handoff note", None, None, &|_| {}).await;
        assert!(err.is_none(), "{err:?}");
        let argv = std::fs::read_to_string(argv_log).unwrap();
        assert!(!argv.contains("-s ses_cut"), "must not resume: {argv}");
        assert!(!argv.contains("Resuming a cut-off attempt"));
        assert_eq!(fresh.thread_id(), "ses_new");
        fresh.stop().await.unwrap();
        drop(fresh);
        assert!(session_dirs(state_root.path()).is_empty());
    }

    /// ⚠️ THE ACCEPTANCE TEST for STUDIO-1043. A turn killed by `turn_timeout` must keep its private
    /// state directory, and the next dispatch of the SAME issue must resume it: the OpenCode
    /// invocation carries `-s <sessionID>` and the SAME `XDG_DATA_HOME`, and the agent is told it is
    /// resuming. It turns red if the directory is deleted or `resume` stays false.
    #[tokio::test]
    async fn a_turn_timeout_retains_the_session_and_the_retry_resumes_it() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let cut = write_script(&scripts, "cut.sh", FAKE_CUT_OFF);
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();

        // --- Attempt 1: cut off by the deadline. ---
        let runner = runner_with(&cut, &root, &auth, &sr, "m", 1);
        let sess = runner
            .start_session(&ws, issue("STUDIO-1043"), None)
            .await
            .expect("session");
        let (_seen, on_event) = collector();
        let (tr, err) = sess.run_turn("first attempt", None, None, &on_event).await;
        assert_eq!(tr.status, TURN_TIMED_OUT, "{err:?}");
        assert_eq!(sess.thread_id(), "ses_cut");
        sess.stop().await.expect("stop");

        let dirs = session_dirs(state_root.path());
        assert_eq!(
            dirs.len(),
            1,
            "the cut-off session's state directory must survive: {dirs:?}"
        );
        let kept_dir = state_root.path().join(&dirs[0]);
        let rec = record_file(&sr, "STUDIO-1043");
        assert!(rec.is_file(), "the session must be recorded for resume");

        // --- Attempt 2: the retry resumes the recorded session. ---
        let argv_log = scripts.path().join("argv.txt");
        let env_log = scripts.path().join("env.txt");
        const RESUME: &str = r#"
printf '%s\n' "$*" > "ARGV"
env > "ENV"
printf '{"type":"step_finish","sessionID":"ses_cut","part":{"reason":"stop"}}\n'
"#;
        let body = RESUME
            .replace("ARGV", &argv_log.display().to_string())
            .replace("ENV", &env_log.display().to_string());
        let clean = write_script(&scripts, "clean.sh", &body);
        let retry = runner_with(&clean, &root, &auth, &sr, "m", 30);
        let sess2 = retry
            .start_session(&ws, issue("STUDIO-1043"), None)
            .await
            .expect("retry session");
        assert_eq!(
            sess2.thread_id(),
            "ses_cut",
            "the retry must adopt the recorded session id"
        );

        let (seen2, on2) = collector();
        let (tr2, err2) = sess2.run_turn("second attempt", None, None, &on2).await;
        assert_eq!(tr2.status, TURN_SUCCEEDED, "{err2:?}");
        assert!(
            events_of(&seen2)
                .iter()
                .any(|e| e.event_type == EVENT_NOTIFICATION
                    && e.message.contains("resumed the cut-off opencode session")),
            "the run's event stream must record that the attempt resumed: {:#?}",
            events_of(&seen2)
        );

        let argv = std::fs::read_to_string(&argv_log).expect("argv log");
        assert!(
            argv.contains("-s ses_cut"),
            "the retry must carry the resume/session argument: {argv}"
        );
        assert!(
            argv.contains("Resuming a cut-off attempt"),
            "the agent must be told it is resuming: {argv}"
        );
        assert!(
            argv.trim_end().ends_with("second attempt"),
            "the resume note must not displace the prompt as the final positional: {argv}"
        );
        let env = std::fs::read_to_string(&env_log).expect("env log");
        let xdg = env
            .lines()
            .find_map(|l| l.strip_prefix("XDG_DATA_HOME="))
            .expect("XDG_DATA_HOME");
        assert_eq!(
            std::path::Path::new(xdg),
            kept_dir,
            "the retry must use the SAME private data root"
        );

        // A successful run releases the retained session.
        sess2.stop().await.expect("stop");
        assert!(
            session_dirs(state_root.path()).is_empty(),
            "a completed run must remove the retained directory"
        );
        assert!(!rec.exists(), "a completed run must clear the record");
    }

    /// A fake `opencode` for the resume-growth tests (STUDIO-1374). Every invocation saves the
    /// prompt it was sent (the final positional) to `PROMPTS/<n>.txt`; invocations `1..=FAILS` fail
    /// before any model output with a retryable provider error, as STUDIO-1363's dead login did, and
    /// every later one succeeds.
    fn growth_fake(scripts: &TempDir, fails: u32) -> (String, std::path::PathBuf) {
        growth_fake_pausing(scripts, fails, "")
    }

    /// [`growth_fake`], running `pause` (a shell command) after a failing invocation reports its
    /// error and before it exits, so a test can cancel the turn while the process is still alive.
    fn growth_fake_pausing(
        scripts: &TempDir,
        fails: u32,
        pause: &str,
    ) -> (String, std::path::PathBuf) {
        let prompts = scripts.path().join("prompts");
        std::fs::create_dir_all(&prompts).expect("mkdir prompts");
        let body = format!(
            r#"count='{count}'
n=$(( $(cat "$count" 2>/dev/null || echo 0) + 1 ))
printf '%s' "$n" > "$count"
for last; do :; done
printf '%s' "$last" > '{prompts}'/"$n".txt
if [ "$n" -le {fails} ]; then
  printf '%s\n' '{{"type":"error","sessionID":"ses_loop","error":{{"name":"APIError","data":{{"message":"upstream unavailable","statusCode":503,"isRetryable":true}}}}}}'
  {pause}
  exit 1
fi
printf '%s\n' '{{"type":"step_finish","sessionID":"ses_loop","part":{{"reason":"stop"}}}}'
"#,
            count = scripts.path().join("count").display(),
            prompts = prompts.display(),
            fails = fails,
            pause = pause,
        );
        (write_script(scripts, "growth.sh", &body), prompts)
    }

    /// One dispatch of `id`: a fresh session (adopting any retained one), one turn, then `stop` —
    /// the shape every retry of a failed attempt takes.
    async fn one_attempt(
        runner: &Runner,
        ws: &str,
        id: &str,
        prompt: &str,
    ) -> (TurnResult, Option<AgentError>) {
        let sess = runner
            .start_session(ws, issue(id), None)
            .await
            .expect("session");
        let out = sess.run_turn(prompt, None, None, &|_| {}).await;
        sess.stop().await.expect("stop");
        out
    }

    fn sent_prompt(prompts: &std::path::Path, n: u32) -> String {
        std::fs::read_to_string(prompts.join(format!("{n}.txt"))).expect("sent prompt")
    }

    /// A prompt the size of a real rendered one (~24 KB), distinctive enough to count copies of.
    fn big_prompt(tag: &str) -> String {
        let mut p = format!("You are working ticket {tag}.\n");
        while p.len() < 24 * 1024 {
            p.push_str("Read the ticket, write the failing test, make it pass, open the PR.\n");
        }
        p
    }

    /// The per-resume byte budget acceptance item 1 fixes.
    const RESUME_BYTES_MAX: usize = 2 * 1024;

    /// ⚠️ THE ACCEPTANCE TEST for STUDIO-1374. A cold attempt and then five resumed attempts all fail
    /// before any model output, and a sixth resume succeeds. The full prompt must reach the retained
    /// session ONCE; every resume adds only the short resume note. Restore "always send the full
    /// prompt" and this goes red: every resume carries another 24 KB copy.
    #[tokio::test]
    async fn resumes_of_failed_attempts_do_not_resend_an_unchanged_prompt() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let (fake, prompts) = growth_fake(&scripts, 6);
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();
        let runner = runner_with(&fake, &root, &auth, &sr, "m", 30);
        let prompt = big_prompt("STUDIO-1374");

        for n in 1..=6 {
            let (tr, err) = one_attempt(&runner, &ws, "STUDIO-1374", &prompt).await;
            assert_eq!(tr.status, TURN_FAILED, "attempt {n} must fail: {err:?}");
            // Failing for the fake's OWN reason: an attempt that failed before reaching it would
            // leave the fake's fail/fail/…/succeed sequence one step behind (STUDIO-1913).
            assert_eq!(
                invocations(&scripts),
                n,
                "attempt {n} must reach the fake: {err:?}"
            );
            assert!(
                record_file(&sr, "STUDIO-1374").is_file(),
                "attempt {n} must retain the session"
            );
        }
        let (tr, err) = one_attempt(&runner, &ws, "STUDIO-1374", &prompt).await;
        assert_eq!(
            tr.status, TURN_SUCCEEDED,
            "the last resume succeeds: {err:?}"
        );

        assert_eq!(
            sent_prompt(&prompts, 1),
            prompt,
            "the cold attempt sends it"
        );
        let mut copies = 1;
        for n in 2..=7 {
            let sent = sent_prompt(&prompts, n);
            copies += sent.matches(prompt.as_str()).count();
            assert!(
                sent.contains("Resuming a cut-off attempt"),
                "resume {n} must still carry the resume note: {sent:?}"
            );
            assert!(
                sent.len() <= RESUME_BYTES_MAX,
                "resume {n} added {} bytes to the session; at most {RESUME_BYTES_MAX} allowed",
                sent.len()
            );
        }
        assert_eq!(
            copies, 1,
            "the full prompt must reach the session exactly once"
        );
        assert!(
            session_dirs(state_root.path()).is_empty(),
            "the successful resume still releases the session"
        );
    }

    /// How the first `serve` launches of a [`port_lost_fake`] lose their listener port.
    #[derive(Clone, Copy)]
    enum LostPort {
        /// Another turn's executor — the same fake server under a different control password — is
        /// already listening on the port, so this launch's health check is answered `401` by a
        /// stranger. The launch itself stays alive, as a wedged executor would.
        ToAnotherExecutor,
        /// The launch exits at once, as a server that failed to bind does, and nothing listens on
        /// the port at all.
        Exited,
    }

    /// Wraps `script` so its first `lost` `serve` launches lose the port the runner reserved for
    /// them (STUDIO-1913), exactly as a turn does when another turn or process takes that port in
    /// the window between the runner releasing its reservation and the executor binding it. Every
    /// launch appends one byte to `serves`; every stranger's pid is appended to `strangers`.
    fn port_lost_fake(scripts: &TempDir, script: &str, lost: u32, how: LostPort) -> String {
        let bridge = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../harness/stubs/fake-opencode-server.py");
        let lose = match how {
            LostPort::ToAnotherExecutor => format!(
                r#"  OPENCODE_SERVER_PASSWORD=another-turns-password python3 '{bridge}' "$0" "$@" </dev/null >/dev/null 2>&1 &
  printf '%s\n' "$!" >> '{strangers}'
  until (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; do sleep 0.02; done
  printf 'OSError: [Errno 48] Address already in use\n' >&2
  exec sleep 30"#,
                bridge = bridge.display(),
                strangers = scripts.path().join("strangers").display(),
            ),
            LostPort::Exited => {
                "  printf 'OSError: [Errno 48] Address already in use\\n' >&2\n  exit 1".to_string()
            }
        };
        let body = std::fs::read_to_string(script).expect("read fake opencode");
        let serves = scripts.path().join("serves");
        let wrapped = format!(
            r#"if [ "$1" = serve ]; then
  printf x >> '{serves}'
  if [ "$(wc -c < '{serves}')" -le {lost} ]; then
    port=; prev=; for a; do [ "$prev" = --port ] && port=$a; prev=$a; done
{lose}
  fi
fi
{body}"#,
            serves = serves.display(),
        );
        std::fs::write(script, wrapped).expect("write port-lost fake");
        script.to_string()
    }

    fn serve_launches(scripts: &TempDir) -> usize {
        std::fs::read(scripts.path().join("serves")).map_or(0, |b| b.len())
    }

    /// Every stranger a [`port_lost_fake`] started must be gone once the turn is over: it ran in
    /// the lost launch's process group, so that launch's teardown has to have taken it down.
    async fn assert_strangers_reaped(scripts: &TempDir) {
        let pids = std::fs::read_to_string(scripts.path().join("strangers")).unwrap_or_default();
        for pid in pids.lines().filter_map(|l| l.trim().parse::<i32>().ok()) {
            let gone = async {
                // SAFETY: signal 0 only probes for the process's existence.
                while unsafe { libc::kill(pid, 0) } == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            };
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(5), gone)
                    .await
                    .is_ok(),
                "the stranger {pid} on the lost port outlived the turn"
            );
        }
    }

    /// ⚠️ THE STUDIO-1913 REGRESSION GUARD. The runner reserves a free port, RELEASES it, and only
    /// then starts the executor on it; a concurrent turn (or anything else) can take the port in
    /// between. Before this, that turn failed outright (`listener ownership rejected`) without its
    /// prompt ever being sent — the CI flake where one of
    /// `resumes_of_failed_attempts_do_not_resend_an_unchanged_prompt`'s failing attempts never
    /// reached the fake, so the "succeeding" last resume got the fake's last 503. Nothing has been
    /// sent to any session before the listener is proven ours, so the runner relaunches the
    /// executor on a fresh port instead, and the prompt still reaches exactly one session.
    #[tokio::test]
    async fn a_listener_port_lost_before_startup_relaunches_on_a_fresh_port() {
        let _env = ENV_GUARD.read().await;
        for how in [LostPort::ToAnotherExecutor, LostPort::Exited] {
            let scripts = TempDir::new();
            let (fake, prompts) = growth_fake(&scripts, 0);
            let fake = port_lost_fake(&scripts, &fake, 1, how);
            let auth = seeded_auth(&scripts);
            let state_root = TempDir::new();
            let root = TempDir::new();
            let ws = make_ws(&root, "w");
            let sr = state_root.path().to_string_lossy().into_owned();
            let runner = runner_with(&fake, &root, &auth, &sr, "m", 30);

            let (tr, err) = one_attempt(&runner, &ws, "STUDIO-1913", "the prompt").await;

            assert_eq!(
                tr.status, TURN_SUCCEEDED,
                "the relaunch runs the turn: {err:?}"
            );
            assert_eq!(serve_launches(&scripts), 2, "one lost launch, one relaunch");
            assert_eq!(
                invocations(&scripts),
                1,
                "the prompt reached exactly one session"
            );
            assert_eq!(sent_prompt(&prompts, 1), "the prompt");
            assert_strangers_reaped(&scripts).await;
        }
    }

    /// The relaunch is bounded: an executor that can never claim its port fails the turn after a
    /// fixed number of launches, with the startup reason, and never sends the prompt anywhere.
    #[tokio::test]
    async fn an_executor_that_never_claims_its_port_fails_after_bounded_relaunches() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let (fake, _prompts) = growth_fake(&scripts, 0);
        let fake = port_lost_fake(&scripts, &fake, u32::MAX, LostPort::ToAnotherExecutor);
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();
        let runner = runner_with(&fake, &root, &auth, &sr, "m", 30);

        let (tr, err) = one_attempt(&runner, &ws, "STUDIO-1913", "the prompt").await;

        assert_eq!(tr.status, TURN_FAILED);
        let err = err.expect("a startup failure").to_string();
        assert!(err.contains("listener ownership rejected"), "{err}");
        assert_eq!(serve_launches(&scripts), MAX_EXECUTOR_LAUNCHES);
        assert_eq!(invocations(&scripts), 0, "the prompt was never sent");
        assert_strangers_reaped(&scripts).await;
    }

    /// The other half of STUDIO-1374: a prompt that CHANGED since the session last received one (a
    /// route-back writing REVIEW FEEDBACK into the description) is sent in full on the next resume,
    /// and only an unchanged repeat of THAT prompt is elided afterwards.
    #[tokio::test]
    async fn a_resume_whose_prompt_changed_sends_the_new_prompt_in_full() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let (fake, prompts) = growth_fake(&scripts, 4);
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();
        let runner = runner_with(&fake, &root, &auth, &sr, "m", 30);
        let before = big_prompt("STUDIO-1374");
        let after = format!("{before}\nREVIEW FEEDBACK: the byte bound is not asserted.\n");

        for p in [&before, &before, &after, &after] {
            let (tr, _) = one_attempt(&runner, &ws, "STUDIO-1374", p).await;
            assert_eq!(tr.status, TURN_FAILED);
        }

        assert_eq!(sent_prompt(&prompts, 1), before);
        assert!(
            !sent_prompt(&prompts, 2).contains(before.as_str()),
            "an unchanged prompt is not re-sent"
        );
        let changed = sent_prompt(&prompts, 3);
        assert!(
            changed.contains("Resuming a cut-off attempt") && changed.ends_with(after.as_str()),
            "the edited prompt must be sent in full on the next resume: {} bytes",
            changed.len()
        );
        let repeat = sent_prompt(&prompts, 4);
        assert!(
            !repeat.contains("REVIEW FEEDBACK") && repeat.len() <= RESUME_BYTES_MAX,
            "once the session holds the edited prompt, repeating it is elided: {repeat:?}"
        );
    }

    /// STUDIO-1374 review B1: a cancelled turn (an operator Stop, a shutdown, a stall kill) is
    /// dropped mid-flight and never reaches the end of `run_turn`, yet `Drop` still retains the
    /// session. Once opencode has reported on the session the prompt is in it, so that receipt must
    /// survive the drop: the next identical resume sends only the note, not another full copy.
    #[tokio::test]
    async fn a_cancelled_turn_after_the_prompt_landed_keeps_resumes_within_the_byte_bound() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let (fake, prompts) = growth_fake_pausing(&scripts, 6, "sleep 60");
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();
        let runner = runner_with(&fake, &root, &auth, &sr, "m", 30);
        let prompt = big_prompt("STUDIO-1374");

        for n in 1..=6 {
            let sess = runner
                .start_session(&ws, issue("STUDIO-1374"), None)
                .await
                .expect("session");
            let failed = tokio::sync::Notify::new();
            let on = |e: Event| {
                if e.event_type == EVENT_TURN_FAILED {
                    failed.notify_one();
                }
            };
            {
                let turn = sess.run_turn(&prompt, None, None, &on);
                tokio::pin!(turn);
                tokio::select! {
                    result = &mut turn => panic!("attempt {n} ended before cancellation: {result:?}"),
                    seen = tokio::time::timeout(Duration::from_secs(10), failed.notified()) => {
                        seen.expect("the fake's in-band error must be reported before cancellation");
                    }
                }
            }
            // Cancelled without `stop()`, the operator-Stop shape.
            drop(sess);
            assert!(
                record_file(&sr, "STUDIO-1374").is_file(),
                "cancelled attempt {n} must retain the session"
            );
        }
        let (tr, err) = one_attempt(&runner, &ws, "STUDIO-1374", &prompt).await;
        assert_eq!(
            tr.status, TURN_SUCCEEDED,
            "the last resume succeeds: {err:?}"
        );

        assert_eq!(
            sent_prompt(&prompts, 1),
            prompt,
            "the cold attempt sends it"
        );
        for n in 2..=7 {
            let sent = sent_prompt(&prompts, n);
            assert!(
                sent.len() <= RESUME_BYTES_MAX,
                "resume {n} added {} bytes after a cancelled attempt whose prompt landed; at most \
                 {RESUME_BYTES_MAX} allowed",
                sent.len()
            );
        }
    }

    /// A full prompt the session never received — the turn ended with nothing but the host's own
    /// pre-prompt marker, so there is no evidence opencode stored the message — must not be elided
    /// on the next resume. Eliding it would leave the agent with no prompt at all.
    #[tokio::test]
    async fn a_prompt_with_no_evidence_it_landed_is_resent_on_the_next_resume() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let prompts = scripts.path().join("prompts");
        std::fs::create_dir_all(&prompts).expect("mkdir prompts");
        let silent = write_script(
            &scripts,
            "silent.sh",
            &format!(
                "for last; do :; done\nprintf '%s' \"$last\" > '{}'/\"$$\".txt\n# \"sessionID\":\"ses_quiet\"\nexit 1\n",
                prompts.display()
            ),
        );
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();
        let runner = runner_with(&silent, &root, &auth, &sr, "m", 30);
        let prompt = big_prompt("STUDIO-1374");

        for _ in 0..2 {
            let (tr, _) = one_attempt(&runner, &ws, "STUDIO-1374", &prompt).await;
            assert_ne!(tr.status, TURN_SUCCEEDED);
        }
        assert!(
            record_file(&sr, "STUDIO-1374").is_file(),
            "the session is retained"
        );
        let sent: Vec<String> = std::fs::read_dir(&prompts)
            .expect("read prompts")
            .map(|e| std::fs::read_to_string(e.expect("entry").path()).expect("prompt"))
            .collect();
        assert_eq!(sent.len(), 2, "both attempts reached the CLI");
        assert!(
            sent.iter().all(|s| s.ends_with(prompt.as_str())),
            "with no evidence the first copy landed, the resume must send the prompt again"
        );
    }

    /// A cancelled run — an operator Stop, or a daemon shutdown dropping the worker future — never
    /// reaches `stop`, so `Drop` must make the same retention decision. Dropping the session future
    /// mid-turn must leave the directory and the record behind (STUDIO-1043 review F1).
    #[tokio::test]
    async fn a_cancelled_run_keeps_the_session_without_calling_stop() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let cut = write_script(&scripts, "cut.sh", FAKE_CUT_OFF);
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();

        // A turn deadline long enough that only cancellation can end the turn, so the drop is
        // the cancellation path and not a `turn_timeout` return.
        let runner = runner_with(&cut, &root, &auth, &sr, "m", 30);
        let sess = runner
            .start_session(&ws, issue("STUDIO-1043"), None)
            .await
            .expect("session");
        let started = tokio::sync::Notify::new();
        let on = |e: Event| {
            if e.event_type == EVENT_SESSION_STARTED {
                started.notify_one();
            }
        };
        {
            let turn = sess.run_turn("cut off mid-turn", None, None, &on);
            tokio::pin!(turn);
            tokio::select! {
                result = &mut turn => panic!("cut-off fixture ended before cancellation: {result:?}"),
                ready = tokio::time::timeout(Duration::from_secs(5),started.notified()) => ready.expect("owned session must be established before cancellation"),
            }
            // Drop the live turn only AFTER its session exists. A 500ms timer
            // raced HTTP/Python startup under parallel tests and tested cold refusal.
        }
        // The worker future is dropped without `stop()` — exactly the operator-Stop shape.
        drop(sess);

        let dirs = session_dirs(state_root.path());
        assert_eq!(
            dirs.len(),
            1,
            "a cancelled run must keep its state directory: {dirs:?}"
        );
        assert!(
            record_file(&sr, "STUDIO-1043").is_file(),
            "a cancelled run must be recorded for the next dispatch"
        );
    }

    /// An adopted session that ends before its first turn (a launch refusal, a shutdown between
    /// dispatch and turn 1) must not delete the session it was resuming (STUDIO-1043 review F2).
    #[tokio::test]
    async fn an_adopted_session_that_ends_before_its_first_turn_keeps_the_session() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let cut = write_script(&scripts, "cut.sh", FAKE_CUT_OFF);
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();

        // Attempt 1 is cut off and retained.
        let runner = runner_with(&cut, &root, &auth, &sr, "m", 1);
        let sess = runner
            .start_session(&ws, issue("STUDIO-1043"), None)
            .await
            .expect("session");
        let (_s, on) = collector();
        let (_tr, _e) = sess.run_turn("p", None, None, &on).await;
        sess.stop().await.expect("stop");
        let kept = session_dirs(state_root.path());
        assert_eq!(kept.len(), 1);
        let rec = record_file(&sr, "STUDIO-1043");
        assert!(rec.is_file());

        // Attempt 2 adopts the session, then ends without ever running a turn.
        let retry = runner_with(&cut, &root, &auth, &sr, "m", 30);
        let sess2 = retry
            .start_session(&ws, issue("STUDIO-1043"), None)
            .await
            .expect("adopting session");
        assert_eq!(sess2.thread_id(), "ses_cut", "attempt 2 adopts the session");
        sess2.stop().await.expect("stop");
        drop(sess2);

        assert_eq!(
            session_dirs(state_root.path()),
            kept,
            "the adopted session's directory must survive a pre-turn ending"
        );
        assert!(
            rec.is_file(),
            "the record must survive a pre-turn ending so a later dispatch can resume"
        );
    }

    /// ⚠️ THE ACCEPTANCE TEST for STUDIO-1118's first half. A retained legacy directory holds the
    /// `auth.json` copied when it was first provisioned; when the operator runs `opencode auth login`
    /// afterwards, the resumed session must see the NEW login, not keep failing on the copy it was
    /// born with until retention expires (2026-10-06: five tickets, eleven 401 attempts each).
    #[tokio::test]
    async fn adopting_a_retained_session_reseeds_the_operators_current_login() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let cut = write_script(&scripts, "cut.sh", FAKE_CUT_OFF);
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();

        // Provision legacy, then the cut-off marks the directory kept.
        let runner = runner_with(&cut, &root, &auth, &sr, "m", 1);
        let sess = runner
            .start_session(&ws, issue("STUDIO-1118"), None)
            .await
            .expect("session");
        let (_s, on) = collector();
        let (_tr, _e) = sess.run_turn("p", None, None, &on).await;
        sess.stop().await.expect("stop");
        let dirs = session_dirs(state_root.path());
        assert_eq!(dirs.len(), 1, "the cut-off session is retained: {dirs:?}");
        let copy = state_root
            .path()
            .join(&dirs[0])
            .join("opencode")
            .join("auth.json");

        // The operator logs in again: the source changes.
        std::fs::write(&auth, b"{\"openai\":{\"type\":\"oauth\",\"fresh\":true}}")
            .expect("relogin");

        // The retry adopts the retained directory.
        let retry = runner_with(&cut, &root, &auth, &sr, "m", 30);
        let sess2 = retry
            .start_session(&ws, issue("STUDIO-1118"), None)
            .await
            .expect("adopting session");
        assert_eq!(sess2.thread_id(), "ses_cut", "the retry adopts the session");
        assert_eq!(
            std::fs::read(&copy).expect("read run copy"),
            std::fs::read(&auth).expect("read source"),
            "an adopted legacy directory must carry the operator's CURRENT auth.json"
        );
        drop(sess2);
    }

    // The other half of re-seed-on-adopt: a retained copy that opencode refreshed IN PLACE after
    // the operator's login was taken holds the rotated token, and adopting must keep it rather than
    // replay the operator's older, spent one.
    #[tokio::test]
    async fn adopting_keeps_a_retained_copy_newer_than_the_operators_login() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let cut = write_script(&scripts, "cut.sh", FAKE_CUT_OFF);
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();

        let sess = runner_with(&cut, &root, &auth, &sr, "m", 1)
            .start_session(&ws, issue("STUDIO-1118"), None)
            .await
            .expect("session");
        let (_seen, on_event) = collector();
        let _ = sess.run_turn("p", None, None, &on_event).await;
        sess.stop().await.expect("stop");
        drop(sess);
        let dirs = session_dirs(state_root.path());
        assert_eq!(dirs.len(), 1);
        let copy = state_root
            .path()
            .join(&dirs[0])
            .join("opencode")
            .join("auth.json");
        // opencode refreshed the login inside the run: the copy now differs and is newer.
        std::fs::write(&copy, b"{\"openai\":{\"type\":\"oauth\",\"rotated\":true}}")
            .expect("in-place refresh");
        let rotated = std::fs::read(&copy).expect("read");
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
        std::fs::File::options()
            .write(true)
            .open(&auth)
            .expect("open")
            .set_modified(old)
            .expect("age the operator's login");

        let sess2 = runner_with(&cut, &root, &auth, &sr, "m", 30)
            .start_session(&ws, issue("STUDIO-1118"), None)
            .await
            .expect("resume");
        assert_eq!(sess2.thread_id(), "ses_cut");
        assert_eq!(
            std::fs::read(&copy).expect("read"),
            rotated,
            "a copy newer than the operator's login is the live one and must survive adoption"
        );
        drop(sess2);
    }

    /// A fake `opencode` for the credential-rejection path (STUDIO-1118). Invocation `n` (counted
    /// in `<dir>/count`) emits the OAuth-shaped 401 while `n <= fails`, and a clean turn after.
    /// `relogin` makes the FIRST invocation rewrite the operator's `auth.json` — the operator
    /// running `opencode auth login` while the run is failing. Each invocation records in
    /// `<dir>/match.<n>` whether the run's copy equalled the operator's file when it started, which
    /// is how a test sees that a retry really ran on the re-seeded login (compared with `cmp`, never
    /// printed).
    fn auth_fake(dir: &TempDir, auth: &str, relogin: bool, fails: u32) -> String {
        let d = dir.path().display();
        let relogin = if relogin {
            format!(
                "[ \"$n\" -eq 1 ] && printf '%s' '{{\"openai\":{{\"type\":\"oauth\",\"fresh\":true}}}}' > '{auth}'\n"
            )
        } else {
            String::new()
        };
        let body = format!(
            r#"n=$(( $(cat '{d}/count' 2>/dev/null || echo 0) + 1 )); echo "$n" > '{d}/count'
if cmp -s "$XDG_DATA_HOME/opencode/auth.json" '{auth}'; then echo same > '{d}/match.'"$n"; else echo differ > '{d}/match.'"$n"; fi
{relogin}if [ "$n" -le {fails} ]; then
  printf '{{"type":"error","sessionID":"ses_auth","error":{{"name":"APIError","data":{{"message":"Token refresh failed: 401 invalidated oauth token","statusCode":401,"isRetryable":false}}}}}}\n'
  exit 1
fi
printf '{{"type":"step_start","sessionID":"ses_auth","part":{{"type":"step-start"}}}}\n'
printf '{{"type":"text","sessionID":"ses_auth","part":{{"type":"text","text":"done"}}}}\n'
printf '{{"type":"step_finish","sessionID":"ses_auth","part":{{"type":"step-finish","reason":"stop","tokens":{{"total":3,"input":2,"output":1,"reasoning":0,"cache":{{"write":0,"read":0}}}}}}}}\n'
"#
        );
        write_script(dir, "auth-fake.sh", &body)
    }

    /// A fake `opencode` for the STUDIO-1373 shape: a dead login reported as an `UnknownError`
    /// whose message carries the refresh's 401 but no `statusCode`. It emits exactly the one error
    /// line and exits 1, never a clean turn — the credential hold must stop the run, not retry it.
    fn auth_fake_unknown_error(dir: &TempDir, auth: &str) -> String {
        let d = dir.path().display();
        let body = format!(
            r#"n=$(( $(cat '{d}/count' 2>/dev/null || echo 0) + 1 )); echo "$n" > '{d}/count'
if cmp -s "$XDG_DATA_HOME/opencode/auth.json" '{auth}'; then echo same > '{d}/match.'"$n"; else echo differ > '{d}/match.'"$n"; fi
printf '{{"type":"error","sessionID":"ses_auth","error":{{"name":"UnknownError","data":{{"message":"Token refresh failed: 401"}}}}}}\n'
exit 1
"#
        );
        write_script(dir, "auth-fake-unknown.sh", &body)
    }

    fn invocations(dir: &TempDir) -> u32 {
        std::fs::read_to_string(dir.path().join("count"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    // ⚠️⚠️ STUDIO-1118 acceptance. A credential rejection on a login the operator has NOT changed
    // must stop at once with the typed auth-needed outcome — no re-run of the turn, and an error
    // the orchestrator holds for a human rather than a failure it retries every five minutes for an
    // hour on the same dead copy.
    #[tokio::test]
    async fn an_auth_rejection_on_an_unchanged_login_stops_with_auth_needed() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let auth = seeded_auth(&scripts);
        let script = auth_fake(&scripts, &auth, false, 99);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();

        let sess = runner_for(&script, &root, &auth, &sr)
            .start_session(&ws, issue("STUDIO-1118"), None)
            .await
            .expect("session");
        let (seen, on_event) = collector();
        let (tr, err) = sess.run_turn("p", None, None, &on_event).await;

        assert_eq!(
            invocations(&scripts),
            1,
            "an unchanged login is never retried"
        );
        assert_eq!(tr.status, TURN_FAILED);
        let err = err.expect("an auth rejection is an error");
        assert!(matches!(err, AgentError::AuthNeeded(_)), "{err:?}");
        let msg = err.to_string();
        assert!(msg.starts_with("opencode_auth_needed:"), "{msg}");
        assert!(
            msg.contains("operator must run `opencode auth login` as the daemon's user"),
            "{msg}"
        );
        assert!(msg.contains("byte-identical"), "names why: {msg}");
        assert!(
            msg.contains("turn_failed: APIError") && msg.contains("status 401"),
            "the provider's own reason is kept: {msg}"
        );
        let evs = events_of(&seen);
        assert_eq!(
            evs.iter()
                .filter(|e| e.event_type == EVENT_TURN_FAILED)
                .count(),
            1,
            "{evs:#?}"
        );
        assert!(
            evs.iter().any(|e| e.event_type == EVENT_NOTIFICATION
                && e.message.starts_with("opencode_auth_needed:")),
            "the run's own event stream says a human is needed: {evs:#?}"
        );

        // The failed session is retained, so the human-resumed dispatch adopts it and re-seeds.
        sess.stop().await.expect("stop");
        assert!(record_file(&sr, "STUDIO-1118").is_file());
    }

    // ⚠️⚠️ STUDIO-1373 acceptance. The 2026-10-19 shape — `UnknownError: Token refresh failed:
    // 401` with NO statusCode — is the same dead-credential event as the STUDIO-1118 capture, so it
    // must take the same hold. Before the classifier fix it fell through to `AgentError::Other` and
    // the ordinary failure backoff retried 113 times over 9h on an unchanged login.
    #[tokio::test]
    async fn an_unknown_error_token_refresh_401_on_an_unchanged_login_stops_with_auth_needed() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let auth = seeded_auth(&scripts);
        let script = auth_fake_unknown_error(&scripts, &auth);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();

        let sess = runner_for(&script, &root, &auth, &sr)
            .start_session(&ws, issue("STUDIO-1373"), None)
            .await
            .expect("session");
        let (seen, on_event) = collector();
        let (tr, err) = sess.run_turn("p", None, None, &on_event).await;

        assert_eq!(
            invocations(&scripts),
            1,
            "an unchanged login is never retried"
        );
        assert_eq!(tr.status, TURN_FAILED);
        let err = err.expect("an auth rejection is an error");
        assert!(
            matches!(err, AgentError::AuthNeeded(_)),
            "the no-statusCode refresh 401 must be AuthNeeded, not Other: {err:?}"
        );
        let msg = err.to_string();
        assert!(msg.starts_with("opencode_auth_needed:"), "{msg}");
        assert!(msg.contains("byte-identical"), "names why: {msg}");
        assert!(
            msg.contains("turn_failed: UnknownError: Token refresh failed: 401"),
            "the provider's own reason is kept verbatim: {msg}"
        );
        let evs = events_of(&seen);
        assert!(
            evs.iter().any(|e| e.event_type == EVENT_NOTIFICATION
                && e.message.starts_with("opencode_auth_needed:")),
            "the run's own event stream says a human is needed: {evs:#?}"
        );

        sess.stop().await.expect("stop");
    }

    /// The `level` and fields of every event a test subscriber saw — just enough to assert the
    /// auth-needed WARN without a credential ever entering a field.
    #[derive(Clone, Debug)]
    struct Captured {
        level: tracing::Level,
        fields: std::collections::HashMap<String, String>,
    }

    struct Recorder(Arc<std::sync::Mutex<Vec<Captured>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Recorder {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Visit(std::collections::HashMap<String, String>);
            impl tracing::field::Visit for Visit {
                fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                    self.0.insert(f.name().to_string(), format!("{v:?}"));
                }
                fn record_str(&mut self, f: &tracing::field::Field, v: &str) {
                    self.0.insert(f.name().to_string(), v.to_string());
                }
            }
            let mut v = Visit(std::collections::HashMap::new());
            event.record(&mut v);
            if let Ok(mut buf) = self.0.lock() {
                buf.push(Captured {
                    level: *event.metadata().level(),
                    fields: v.0,
                });
            }
        }
    }

    // STUDIO-1118 acceptance, the WARN half (alice's B1): stopping on an unchanged login is LOUD —
    // one WARN naming the issue, the identity and the harness, carrying only a digest prefix of the
    // rejected login.
    #[tokio::test]
    async fn an_auth_needed_stop_warns_naming_the_identity_and_the_harness() {
        use tracing_subscriber::layer::SubscriberExt as _;
        let _env = ENV_GUARD.read().await;
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(Recorder(Arc::clone(&events)));
        let _guard = tracing::subscriber::set_default(subscriber);
        // Two identical scenarios: the first only registers the WARN's callsite on THIS thread's
        // subscriber (a parallel test with no subscriber can pin its cached Interest to `never`,
        // TRA-243); the cache is rebuilt and only the second is asserted on.
        for pass in 0..2 {
            let scripts = TempDir::new();
            let auth = seeded_auth(&scripts);
            let script = auth_fake(&scripts, &auth, false, 99);
            let state_root = TempDir::new();
            let root = TempDir::new();
            let ws = make_ws(&root, "w");
            let sr = state_root.path().to_string_lossy().into_owned();
            if pass == 1 {
                tracing::callsite::rebuild_interest_cache();
                events.lock().expect("event buffer").clear();
            }
            let sess = runner_for(&script, &root, &auth, &sr)
                .start_session(&ws, issue("STUDIO-1118"), None)
                .await
                .expect("session");
            let (_seen, on_event) = collector();
            let (_tr, err) = sess.run_turn("p", None, None, &on_event).await;
            assert!(matches!(err, Some(AgentError::AuthNeeded(_))), "{err:?}");
            sess.stop().await.expect("stop");
        }

        let got = events.lock().expect("event buffer").clone();
        let warns: Vec<_> = got
            .iter()
            .filter(|e| {
                e.level == tracing::Level::WARN
                    && e.fields
                        .get("message")
                        .is_some_and(|m| m.contains("opencode auth login"))
            })
            .collect();
        assert_eq!(warns.len(), 1, "exactly one auth-needed WARN: {got:?}");
        let w = &warns[0].fields;
        assert_eq!(
            w.get("issue").map(String::as_str),
            Some("STUDIO-1118"),
            "{w:?}"
        );
        assert!(w.contains_key("identity"), "{w:?}");
        assert_eq!(
            w.get("harness").map(String::as_str),
            Some(resume::HARNESS),
            "{w:?}"
        );
        let login = w.get("login").cloned().unwrap_or_default();
        assert!(
            login.len() == 12 && login.chars().all(|c| c.is_ascii_hexdigit()),
            "only a 12-hex digest prefix is logged, never the credential: {login:?}"
        );
    }

    // The operator logged in while the run was failing: the copy is re-seeded and the SAME turn is
    // retried once, immediately, on the fresh login — and that retry is what the caller sees.
    #[tokio::test]
    async fn an_auth_rejection_after_a_relogin_retries_once_on_the_fresh_copy() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let auth = seeded_auth(&scripts);
        let script = auth_fake(&scripts, &auth, true, 1);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");

        let sess = runner_for(&script, &root, &auth, &state_root.path().to_string_lossy())
            .start_session(&ws, issue("STUDIO-1118"), None)
            .await
            .expect("session");
        let (seen, on_event) = collector();
        let (tr, err) = sess.run_turn("p", None, None, &on_event).await;

        assert!(
            err.is_none(),
            "the retry on the fresh login succeeded: {err:?}"
        );
        assert_eq!(tr.status, TURN_SUCCEEDED);
        assert_eq!(invocations(&scripts), 2, "exactly one immediate retry");
        assert_eq!(
            std::fs::read_to_string(scripts.path().join("match.2")).expect("match.2"),
            "same\n",
            "the retry ran on the operator's re-seeded login"
        );
        let evs = events_of(&seen);
        assert!(
            evs.iter()
                .any(|e| e.event_type == EVENT_NOTIFICATION && e.message.contains("retrying")),
            "{evs:#?}"
        );
        assert!(evs.iter().any(|e| e.event_type == EVENT_TURN_COMPLETED));
    }

    // The re-seeded login is rejected too: that is the ONE retry spent, and the run stops with the
    // auth-needed outcome rather than looping.
    #[tokio::test]
    async fn a_relogin_that_is_rejected_too_stops_after_exactly_one_retry() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let auth = seeded_auth(&scripts);
        let script = auth_fake(&scripts, &auth, true, 99);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");

        let sess = runner_for(&script, &root, &auth, &state_root.path().to_string_lossy())
            .start_session(&ws, issue("STUDIO-1118"), None)
            .await
            .expect("session");
        let (_seen, on_event) = collector();
        let (_tr, err) = sess.run_turn("p", None, None, &on_event).await;

        assert_eq!(invocations(&scripts), 2, "one retry, never a second");
        let err = err.expect("error");
        assert!(matches!(err, AgentError::AuthNeeded(_)), "{err:?}");
        assert!(err.to_string().contains("freshly re-seeded"), "{err}");
    }

    /// A model mismatch falls back to a cold start with its own directory and no `-s`.
    #[tokio::test]
    async fn a_model_mismatch_starts_cold() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let cut = write_script(&scripts, "cut.sh", FAKE_CUT_OFF);
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();

        let runner = runner_with(&cut, &root, &auth, &sr, "model-one", 1);
        let sess = runner
            .start_session(&ws, issue("STUDIO-1043"), None)
            .await
            .expect("session");
        let (_s, on) = collector();
        let (_tr, _e) = sess.run_turn("p", None, None, &on).await;
        sess.stop().await.expect("stop");
        let kept = session_dirs(state_root.path());
        assert_eq!(kept.len(), 1);

        let argv_log = scripts.path().join("argv.txt");
        const CLEAN: &str = r#"
printf '%s\n' "$*" > "ARGV"
printf '{"type":"step_finish","sessionID":"ses_new","part":{"reason":"stop"}}\n'
"#;
        let body = CLEAN.replace("ARGV", &argv_log.display().to_string());
        let clean = write_script(&scripts, "clean.sh", &body);
        let retry = runner_with(&clean, &root, &auth, &sr, "model-two", 30);
        let sess2 = retry
            .start_session(&ws, issue("STUDIO-1043"), None)
            .await
            .expect("cold session");
        assert!(
            sess2.thread_id().is_empty(),
            "a model mismatch must start cold, got {}",
            sess2.thread_id()
        );
        let (_s2, on2) = collector();
        let (tr, err) = sess2.run_turn("p", None, None, &on2).await;
        assert_eq!(tr.status, TURN_SUCCEEDED, "{err:?}");
        let argv = std::fs::read_to_string(&argv_log).expect("argv log");
        assert!(
            !argv.contains(" -s "),
            "a cold start must carry no resume argument: {argv}"
        );
        // The rejected session's directory was discarded, not kept alongside the new one.
        assert_eq!(
            session_dirs(state_root.path()).len(),
            1,
            "only the new session may remain"
        );
    }

    /// A missing directory falls back to a cold start.
    #[tokio::test]
    async fn a_missing_directory_starts_cold() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let cut = write_script(&scripts, "cut.sh", FAKE_CUT_OFF);
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();

        let runner = runner_with(&cut, &root, &auth, &sr, "m", 1);
        let sess = runner
            .start_session(&ws, issue("STUDIO-1043"), None)
            .await
            .expect("session");
        let (_s, on) = collector();
        let (_tr, _e) = sess.run_turn("p", None, None, &on).await;
        sess.stop().await.expect("stop");

        for d in session_dirs(state_root.path()) {
            std::fs::remove_dir_all(state_root.path().join(d)).expect("remove kept dir");
        }
        let clean = write_script(
            &scripts,
            "clean.sh",
            "printf '{\"type\":\"step_finish\",\"sessionID\":\"ses_x\",\"part\":{\"reason\":\"stop\"}}\n'\n",
        );
        let retry = runner_with(&clean, &root, &auth, &sr, "m", 30);
        let sess2 = retry
            .start_session(&ws, issue("STUDIO-1043"), None)
            .await
            .expect("cold session");
        assert!(
            sess2.thread_id().is_empty(),
            "a missing directory must start cold"
        );
    }

    /// A successful cold run removes its directory and leaves no record — the legacy cleanup the
    /// ticket requires to be unchanged.
    /// STUDIO-1993 acceptance: a run's child env points `TMPDIR` and `CARGO_TARGET_DIR` at its
    /// per-run scratch directory; the directory is removed at run end; a cut-off run keeps it and
    /// names it in the resume record, and the resumed run adopts and finally removes it.
    #[tokio::test]
    async fn scratch_dir_is_set_in_the_env_and_kept_only_for_a_resume() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let scratch_root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();
        let scr = scratch_root.path().to_string_lossy().into_owned();
        let dir11 = scratch_root.path().join("11");

        // --- Attempt 1: cut off by the deadline, scratch dir left for the resume. ---
        let env1_log = scripts.path().join("env1.txt");
        let cut = write_script(
            &scripts,
            "cut.sh",
            &format!(
                "printf '{{\"type\":\"step_start\",\"sessionID\":\"ses_cut\",\"part\":{{}}}}\\n'\nenv > \"{}\"\nsleep 30\n",
                env1_log.display()
            ),
        );
        let mut runner = runner_with(&cut, &root, &auth, &sr, "m", 1);
        runner.cfg.scratch_root = scr.clone();
        let sess = runner
            .start_session(&ws, issue("STUDIO-1993"), None)
            .await
            .expect("session");
        sess.set_run_id(11);
        let (_s, on) = collector();
        let (tr, err) = sess.run_turn("cut", None, None, &on).await;
        assert_eq!(tr.status, TURN_TIMED_OUT, "{err:?}");
        sess.stop().await.expect("stop");
        drop(sess);

        let env1 = std::fs::read_to_string(&env1_log).expect("env1 log");
        assert!(
            env1.contains(&format!("TMPDIR={}", dir11.display())),
            "TMPDIR must point at the run's scratch dir: {env1}"
        );
        assert!(
            env1.contains(&format!("CARGO_TARGET_DIR={}", dir11.display())),
            "CARGO_TARGET_DIR must point at the run's scratch dir: {env1}"
        );
        assert!(
            dir11.is_dir(),
            "a cut-off run must keep its scratch directory for the resume"
        );
        let rec: crate::opencode::resume::ResumeRecord = serde_json::from_str(
            &std::fs::read_to_string(record_file(&sr, "STUDIO-1993")).unwrap(),
        )
        .expect("record parses");
        assert_eq!(
            rec.scratch_dir,
            dir11.to_string_lossy(),
            "the resume record must name the kept scratch directory"
        );

        // --- Attempt 2: the retry adopts the kept scratch dir and removes it on success. ---
        let env2_log = scripts.path().join("env2.txt");
        let clean = write_script(
            &scripts,
            "clean.sh",
            &format!(
                "env > \"{}\"\nprintf '{{\"type\":\"step_finish\",\"sessionID\":\"ses_cut\",\"part\":{{\"reason\":\"stop\"}}}}\\n'\n",
                env2_log.display()
            ),
        );
        let mut retry = runner_with(&clean, &root, &auth, &sr, "m", 30);
        retry.cfg.scratch_root = scr.clone();
        let sess2 = retry
            .start_session(&ws, issue("STUDIO-1993"), None)
            .await
            .expect("retry session");
        sess2.set_run_id(12);
        let (_s2, on2) = collector();
        let (tr2, err2) = sess2.run_turn("retry", None, None, &on2).await;
        assert_eq!(tr2.status, TURN_SUCCEEDED, "{err2:?}");
        let dir12 = scratch_root.path().join("12");
        let env2 = std::fs::read_to_string(&env2_log).expect("env2 log");
        assert!(
            env2.contains(&format!("TMPDIR={}", dir12.display())),
            "the resumed run must adopt the kept scratch tree, renamed to its own run id: {env2}"
        );
        sess2.stop().await.expect("stop");
        drop(sess2);
        assert!(
            !dir12.exists() && !dir11.exists(),
            "a completed resume must remove the adopted scratch directory"
        );

        // A run that never fails removes its own scratch directory too.
        let mut fresh = runner_with(&clean, &root, &auth, &sr, "m", 30);
        fresh.cfg.scratch_root = scr.clone();
        let sess3 = fresh
            .start_session(&ws, issue("STUDIO-1993-B"), None)
            .await
            .expect("session");
        sess3.set_run_id(13);
        let (_s3, on3) = collector();
        let (tr3, err3) = sess3.run_turn("ok", None, None, &on3).await;
        assert_eq!(tr3.status, TURN_SUCCEEDED, "{err3:?}");
        sess3.stop().await.expect("stop");
        drop(sess3);
        assert!(
            !scratch_root.path().join("13").exists(),
            "a successful run must remove its scratch directory"
        );
    }

    #[tokio::test]
    async fn a_successful_run_leaves_no_session_and_no_record() {
        let _env = ENV_GUARD.read().await;
        let scripts = TempDir::new();
        let clean = write_script(
            &scripts,
            "clean.sh",
            "printf '{\"type\":\"step_finish\",\"sessionID\":\"ses_x\",\"part\":{\"reason\":\"stop\"}}\n'\n",
        );
        let auth = seeded_auth(&scripts);
        let state_root = TempDir::new();
        let root = TempDir::new();
        let ws = make_ws(&root, "w");
        let sr = state_root.path().to_string_lossy().into_owned();

        let runner = runner_with(&clean, &root, &auth, &sr, "m", 30);
        let sess = runner
            .start_session(&ws, issue("STUDIO-1043"), None)
            .await
            .expect("session");
        let (_s, on) = collector();
        let (tr, err) = sess.run_turn("p", None, None, &on).await;
        assert_eq!(tr.status, TURN_SUCCEEDED, "{err:?}");
        sess.stop().await.expect("stop");
        assert!(
            session_dirs(state_root.path()).is_empty(),
            "a successful run cleans its state directory up, as before"
        );
        assert!(!record_file(&sr, "STUDIO-1043").exists());
    }
}
