//! The Claude Code subprocess runner — parity port of Go `runner.go`.
//!
//! [`Runner`] drives `claude` headlessly, one process per turn, inside the per-issue worktree. Each
//! [`Session::run_turn`] spawns the child with the exact argv ([`build_args`]), in its own Unix
//! process group; a stall/turn-deadline/Stop kill then goes through [`crate::proctree::kill_tree`],
//! which SIGKILLs that group AND every other group the agent's descendant tree spans — the group
//! alone is not the boundary, because every harness `setpgid`s the shell it runs a tool command in
//! (STUDIO-871). stdin is held open as an operator-message mailbox that is continuously drained and
//! folded into the live turn at the next step boundary, closed the instant the terminal result lands
//! so nothing is ever written after it (INF-250). The
//! turn deadline (Go's `context.WithTimeout`) bounds work without a result: a hang produces `TurnTimedOut`
//! (the "stalled" lifecycle), exactly as the reference does — the reference has no separate
//! runner-level "stall timeout" (that knob is orchestrator-level; see `fake_claude_test.go`).
//! After a result, a bounded exit grace kills lingering background work while preserving the
//! captured result (STUDIO-1231; intentional divergence from Go's EOF wait).
//!
//! Porting shape: Go runs two goroutines (a stdin writer + an stdout scanner) coordinated by a
//! `stdinDone` channel. Async Rust folds both — plus the stderr drain and the deadline — into ONE
//! `tokio::select!` task. The borrowed `messages`/`on_event` parameters have no `'static` lifetime,
//! so they cannot move into a spawned task; a single cancel-safe loop is the faithful equivalent and
//! makes "no write after result" structural (once the terminal line is read, the mailbox arm is
//! guarded off). Go's OTel span + `TRACEPARENT` injection (`tracing_test.go`) are NOT ported: the
//! crate carries no OpenTelemetry dependency and `args.rs` already dropped the Go logger — that
//! observability readiness is out of the port's behavioral scope.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use rhapsody_core::Issue;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::claude::{
    Config, TRACKER_ENV_VARS, append_compose_env, append_me_env, append_review_env,
    billing_guard_enabled, billing_guard_ok, build_args, classify, inject_daemon_mcp, scrub_env,
    scrubbed_env_vars, split_command,
};
use crate::harness::{
    EventFidelity, Harness, HarnessCapabilities, HarnessId, McpSandboxCoupling, Resume, Sandbox,
    StdinPolicy, Steering, ToolEventGranularity, ToolNaming, UsageDetail,
};
use crate::proctree::{KillTreeOnDrop, kill_tree};
use crate::{
    AgentError, EVENT_OPERATOR_MESSAGE, EVENT_SESSION_STARTED, EVENT_STARTUP_FAILED,
    EVENT_TURN_FAILED, Event, Session, TURN_FAILED, TURN_SUCCEEDED, TURN_TIMED_OUT, Transcript,
    TurnResult, Usage,
};

/// Max bytes in one stream-json stdout line before the scan fails (upstream §10.1). A single line
/// larger than this is the parity mirror of Go's `bufio.ErrTooLong`.
const MAX_STDOUT_LINE: usize = 10 * 1024 * 1024; // 10 MB

/// How much stderr we retain per turn. A noisy agent can emit unbounded stderr; without a cap the
/// daemon's memory grows with it (Go `maxStderrCapture`).
const MAX_STDERR_CAPTURE: usize = 256 * 1024; // 256 KB

/// Read-chunk size for the stdout/stderr pipes (the initial `bufio.Scanner` buffer in Go).
const READ_CHUNK: usize = 64 * 1024;

/// Bounds the stderr text folded into a failure error (Go `truncateStderr`).
const MAX_STDERR_MESSAGE: usize = 2048;

/// The Claude Code agent backend (Go `Runner`).
pub struct Runner {
    cfg: Config,
}

impl Runner {
    /// Builds a Claude [`Runner`], applying the same defaults as Go `New`: an empty command becomes
    /// `"claude"`, and a zero turn timeout becomes one hour (upstream §5.3.6 default
    /// `turn_timeout_ms = 3600000`).
    pub fn new(mut cfg: Config) -> Runner {
        if cfg.command.is_empty() {
            cfg.command = "claude".to_string();
        }
        if cfg.turn_timeout.is_zero() {
            cfg.turn_timeout = Duration::from_secs(3600);
        }
        if cfg.result_grace.is_zero() {
            cfg.result_grace = Duration::from_secs(30);
        }
        Runner { cfg }
    }
}

#[async_trait]
impl crate::Runner for Runner {
    async fn start_session(
        &self,
        workspace_path: &str,
        issue: Issue,
        transcript: Option<Transcript>,
    ) -> Result<Box<dyn Session>, AgentError> {
        let (name, base_args) = split_command(&self.cfg.command)?;
        // sess.cfg is a value copy of the runner's cfg, so overriding its mcp_config affects only
        // this session.
        let mut cfg = self.cfg.clone();
        // MCP injection (INF-473): MERGE this daemon's server into the session's mcp_config (under
        // the `symphony` key — the agent's tool namespace, a live contract) so the dispatched agent
        // can query run/daemon state. Best-effort — on any failure keep the operator's original
        // config unchanged; injection never blocks a run.
        if cfg.inject_mcp {
            match inject_daemon_mcp(
                workspace_path,
                &cfg.mcp_config,
                &cfg.daemon_bin,
                &cfg.workflow_path,
            ) {
                Ok((path, kept_operator)) => {
                    cfg.mcp_config = path;
                    if kept_operator {
                        tracing::warn!(
                            issue = %issue.identifier,
                            "mcp injection: operator already defines a `symphony` MCP server; keeping theirs"
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        issue = %issue.identifier, err = %e,
                        "mcp injection failed; proceeding with the operator's mcp_config unchanged"
                    );
                }
            }
        }
        Ok(Box::new(ClaudeSession {
            cfg,
            cmd_name: name,
            cmd_args: base_args,
            ws_path: workspace_path.to_string(),
            issue,
            thread_id: Mutex::new(String::new()),
            turn_n: AtomicI64::new(0),
            transcript: Mutex::new(transcript),
            transcript_warned: AtomicBool::new(false),
            run_id: AtomicI64::new(0),
            review_head: Mutex::new(String::new()),
            model_override: Mutex::new(crate::ModelOverride::default()),
            onepassword_token: Mutex::new(None),
            github_auth: Mutex::new(None),
            manager_config_dir: None,
            manager_credential: None,
            account_oauth: Mutex::new(None),
            activity_callback: Mutex::new(None),
            scratch: Mutex::new(None),
        }))
    }
}

/// Claude's declared capabilities (STUDIO-900; design record
/// `~/.rhapsody/docs/pluggable-harnesses-design.md` §3), matching what this file actually does
/// rather than the CLI's documentation: `events` and `tool_naming` per §3's `[RAN]` capture
/// (`mcp__symphony__symphony_state`); `steering: Live` per the INF-250 mailbox above; `resume:
/// Flags` per `--resume <thread_id>` (`build_args`); `mcp: true` and `sandbox: ToolAllowlist` per
/// `allowed_tools`/`disallowed_tools` (independent of each other for Claude — the mcp/sandbox
/// exclusivity defect this crate's `harness` module defers to slice 5 is a codex-only constraint);
/// `usage: TokensAndCost` — the harness itself reports cost: the committed
/// `harness/harness-spike/claude/happy.jsonl` capture's `result` line carries `total_cost_usd`
/// (`STUDIO-869-harness-spike-findings.md` §2, `[RAN]`), extracted onto `Event::cost_usd`
/// for USD accounting (STUDIO-1124); `budgets: false` (the turn
/// deadline above is the daemon's own timeout, not a Claude-enforced budget); `stdin: HeldOpen` per
/// the mailbox.
pub(crate) const CAPABILITIES: HarnessCapabilities = HarnessCapabilities {
    events: EventFidelity::Structured {
        tool_level: ToolEventGranularity::FileLevel,
    },
    steering: Steering::Live,
    resume: Resume::Flags,
    mcp: true,
    sandbox: Sandbox::ToolAllowlist,
    mcp_sandbox: McpSandboxCoupling::Independent,
    usage: UsageDetail::TokensAndCost,
    budgets: false,
    tool_naming: ToolNaming::McpDoubleUnderscore,
    stdin: StdinPolicy::HeldOpen,
};

impl Harness for Runner {
    fn start_lander_session(
        &self,
        workspace_path: &str,
        issue: Issue,
        transcript: Option<Transcript>,
    ) -> Result<Box<dyn Session>, AgentError> {
        let (cmd_name, cmd_args) = split_command(&self.cfg.command)?;
        Ok(Box::new(ClaudeSession {
            cfg: crate::lander::lander_config(&self.cfg),
            cmd_name,
            cmd_args,
            ws_path: workspace_path.into(),
            issue,
            thread_id: Mutex::new(String::new()),
            turn_n: AtomicI64::new(0),
            transcript: Mutex::new(transcript),
            transcript_warned: AtomicBool::new(false),
            run_id: AtomicI64::new(0),
            review_head: Mutex::new(String::new()),
            model_override: Mutex::new(crate::ModelOverride::default()),
            onepassword_token: Mutex::new(None),
            github_auth: Mutex::new(None),
            manager_config_dir: None,
            manager_credential: None,
            account_oauth: Mutex::new(None),
            activity_callback: Mutex::new(None),
            scratch: Mutex::new(None),
        }))
    }

    fn id(&self) -> HarnessId {
        HarnessId::Claude
    }

    fn capabilities(&self) -> &HarnessCapabilities {
        &CAPABILITIES
    }

    /// The configured `claude` command (default `"claude"`), the subject of the pre-dispatch CLI
    /// version gate (STUDIO-1468): this build adds `--include-partial-messages` to every turn, which
    /// only a CLI at or above [`crate::harness_version::MIN_CLAUDE_VERSION`] accepts.
    fn cli_command(&self) -> Option<String> {
        Some(self.cfg.command.clone())
    }

    /// The manager run's isolated launch (STUDIO-1049; design `manager-agent-design.md` §4.2–§4.3):
    /// a session whose every security-relevant flag is the [`crate::manager::manager_config`]
    /// posture — `--permission-mode default`, the manager MCP tools as the only allowlist, every
    /// built-in denied, `--mcp-config` + `--strict-mcp-config`, `--setting-sources user` — running in
    /// the empty daemon-owned cwd, with `CLAUDE_CONFIG_DIR` pointed at the dedicated manager
    /// configuration directory, the operator's model credential injected as `CLAUDE_CODE_OAUTH_TOKEN`
    /// (the relocated root cannot authenticate from the credential file on macOS, §4.5), and
    /// `GH_TOKEN`/`GITHUB_TOKEN` scrubbed.
    ///
    /// The model and effort come from the base config (`self.cfg`) and can be overridden via
    /// [`Session::set_model_override`], exactly as an ordinary run's can.
    fn start_manager_session(
        &self,
        req: crate::manager::ManagerSessionStart,
        issue: rhapsody_core::Issue,
        transcript: Option<crate::Transcript>,
    ) -> Result<Box<dyn crate::Session>, crate::AgentError> {
        let (name, base_args) = split_command(&self.cfg.command)?;
        // Write the manager-only MCP config (§4.2) into the dedicated config dir. The adapter owns
        // the daemon binary and workflow paths the document names, so it is the one place that can
        // build it. A write failure is a typed startup failure — the run must not start against a
        // config the operator's own servers could leak into.
        let mcp_path = std::path::Path::new(&req.config_dir)
            .join(crate::manager::MANAGER_MCP_CONFIG_FILE)
            .to_string_lossy()
            .into_owned();
        let doc = crate::manager::manager_mcp_config(&self.cfg.daemon_bin, &self.cfg.workflow_path);
        if let Err(e) = std::fs::write(&mcp_path, doc) {
            return Err(crate::AgentError::Other(format!(
                "manager_mcp_config_write_failed: {e}"
            )));
        }
        let cfg = crate::manager::manager_config(&self.cfg, &mcp_path);
        let mut cfg = cfg;
        if !req.model.is_empty() {
            cfg.model = req.model;
        }
        if !req.effort.is_empty() {
            cfg.effort = req.effort;
        }
        if req.run_timeout_ms > 0 {
            cfg.turn_timeout = std::time::Duration::from_millis(req.run_timeout_ms);
        }
        Ok(Box::new(ClaudeSession {
            cfg,
            cmd_name: name,
            cmd_args: base_args,
            ws_path: req.cwd,
            issue,
            thread_id: Mutex::new(String::new()),
            turn_n: AtomicI64::new(0),
            transcript: Mutex::new(transcript),
            transcript_warned: AtomicBool::new(false),
            run_id: AtomicI64::new(0),
            review_head: Mutex::new(String::new()),
            model_override: Mutex::new(crate::ModelOverride::default()),
            onepassword_token: Mutex::new(None),
            github_auth: Mutex::new(None),
            manager_config_dir: Some(req.config_dir),
            manager_credential: req.model_credential,
            account_oauth: Mutex::new(None),
            activity_callback: Mutex::new(None),
            scratch: Mutex::new(None),
        }))
    }
}

/// One live Claude conversation for one issue (Go `session`). Per-turn state that Go mutates on the
/// value receiver (`turnN`, `threadID`, the transcript sink, the warn-once flag) lives behind
/// interior mutability here because the [`Session`] trait's `run_turn` takes `&self`.
struct ClaudeSession {
    cfg: Config,
    cmd_name: String,
    cmd_args: Vec<String>,
    ws_path: String,
    issue: Issue,
    /// The stable backend thread/session id, seeded from the first line carrying a `session_id`
    /// (Go `s.threadID`). Read for `--resume` and by [`Session::thread_id`]/[`Session::id`].
    thread_id: Mutex<String>,
    /// 1-based turn counter (Go `s.turnN`).
    turn_n: AtomicI64,
    /// Local raw-I/O capture sink (Go `s.transcript`); `None` disables capture.
    transcript: Mutex<Option<Transcript>>,
    /// Warn-once guard for a failing transcript sink (Go `s.transcriptWarned` + `bestEffortStderr`'s
    /// `sync.Once`, unified here — the warning is observability only, never asserted).
    transcript_warned: AtomicBool,
    /// The store run-row id (Go `s.runID`), set once by the worker via [`Session::set_run_id`]
    /// after `start_session` and before the first turn; `0` when unknown (store disabled, or a
    /// coordinator session that has no run). Injected into the agent child's env as
    /// `SYMPHONY_RUN_ID`/`RHAPSODY_RUN_ID` so the daemon's own MCP server can resolve WHICH run is
    /// calling — the whole basis on which `teams_post` / `teams_retain` stamp an author
    /// (STUDIO-675).
    ///
    /// Atomic rather than plain: `set_run_id` takes `&self`, and the value is read on every turn.
    run_id: AtomicI64,
    /// The pull-request head SHA this session is REVIEWING, set once by the worker via
    /// [`Session::set_review_head`] before the first turn; empty for every non-review run, which
    /// emits no review env at all (STUDIO-715). Behind a `Mutex` for the same reason `thread_id`
    /// is: the setter takes `&self` and the value is read on every turn.
    review_head: Mutex<String>,
    /// The dispatched teammate's profile model/effort, set once by the worker via
    /// [`Session::set_model_override`] before the first turn; empty for every run that routed to
    /// nobody or whose profile names neither, which leaves the argv byte-identical (STUDIO-868).
    /// Behind a `Mutex` for the same reason `review_head` is.
    model_override: Mutex<crate::ModelOverride>,
    /// The dedicated manager configuration directory (STUDIO-1049; design
    /// `manager-agent-design.md` §4.2, §4.5). `Some` makes THIS session a manager run: every turn
    /// drops `GH_TOKEN`/`GITHUB_TOKEN` in addition to the tracker credential, and injects
    /// `CLAUDE_CONFIG_DIR` pointing here so none of the operator's user-level hooks, plugins, MCP
    /// servers or permission rules load. `None` on every non-manager run, which is byte-identical.
    manager_config_dir: Option<String>,
    /// The manager run's model credential (STUDIO-1049; design `manager-agent-design.md` §4.5): the
    /// operator's OAuth access token, injected as `CLAUDE_CODE_OAUTH_TOKEN` on every turn so a
    /// relocated `CLAUDE_CONFIG_DIR` can authenticate (on macOS the CLI reads the login Keychain, not
    /// the relocated credential file). `None` on every non-manager run — and on a manager run whose
    /// operator store had no usable token — leaving that run's env byte-identical.
    manager_credential: Option<String>,
    /// The 1Password service-account token for this run (STUDIO-1584), set once by the worker via
    /// [`Session::set_onepassword_token`] before the first turn; `None` for every project that binds
    /// no credential. Injected as `OP_SERVICE_ACCOUNT_TOKEN` into the agent child env only — never
    /// logged, never recorded. Behind a `Mutex` for the same reason `review_head` is.
    onepassword_token: Mutex<Option<String>>,
    github_auth: Mutex<Option<Arc<rhapsody_workspace::github::RunAuth>>>,
    /// Nonsecret auth observed from the first system/init; frozen for this run.
    account_oauth: Mutex<Option<bool>>,
    activity_callback: Mutex<Option<crate::ActivityCallback>>,
    /// This run's private scratch directory (STUDIO-1993), provisioned lazily on the first turn once
    /// the run id is known. Removed when the session drops; claude retains no session for resume, so
    /// there is nothing to keep. `None` when the feature is off.
    scratch: Mutex<Option<crate::scratch::ScratchDir>>,
}

impl ClaudeSession {
    /// A subscription-limit signal can precede system/init on an early CLI refusal.
    /// It is itself positive subscription evidence; never overwrite an observed API source.
    fn note_limit_auth(&self) {
        let mut auth = self.account_oauth.lock().unwrap_or_else(|e| e.into_inner());
        if auth.is_none() {
            *auth = Some(true);
        }
    }
    /// Locks `thread_id`, recovering the guard on poison (a panic while holding it, which this code
    /// never does) so the accessor stays panic-free under `-D warnings`.
    fn locked_thread_id(&self) -> std::sync::MutexGuard<'_, String> {
        self.thread_id.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Locks `review_head`, recovering the guard on poison, exactly as [`Self::locked_thread_id`] does.
    fn locked_review_head(&self) -> std::sync::MutexGuard<'_, String> {
        self.review_head.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Locks `model_override`, recovering the guard on poison, exactly as [`Self::locked_thread_id`]
    /// does.
    fn locked_model_override(&self) -> std::sync::MutexGuard<'_, crate::ModelOverride> {
        self.model_override
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// The `[teammate …]` clause a failure message carries when this session's model/effort came
    /// from a dispatched teammate's profile; EMPTY when it did not, so an unrouted run's error text
    /// is unchanged (STUDIO-868). Only the fields the profile actually named are listed — reporting
    /// an inherited global as though the profile had chosen it would misdirect the reader. The
    /// anonymous `"a profile"` branch also fires when `review.model`/`review.effort` (STUDIO-901)
    /// overrode the routed teammate's own profile — `ModelOverride.identity` is cleared in that
    /// case precisely so this message does not name a teammate for a value they didn't write.
    fn model_attribution(&self) -> String {
        let over = self.locked_model_override();
        if over.is_empty() {
            return String::new();
        }
        let mut parts = Vec::new();
        if !over.model.is_empty() {
            parts.push(format!("--model {}", over.model));
        }
        if !over.effort.is_empty() {
            parts.push(format!("--effort {}", over.effort));
        }
        let who = if over.identity.is_empty() {
            "a profile".to_string()
        } else {
            format!("teammate {}", over.identity)
        };
        format!("[{who} asked for {}] ", parts.join(" "))
    }

    /// The config THIS turn's argv is built from: the session's own copy of the runner's config
    /// (`start_session` already clones it, which is how per-session `mcp_config` injection works),
    /// with the dispatched teammate's profile model/effort substituted where the profile names one
    /// (STUDIO-868).
    ///
    /// Per-turn rather than applied once at `start_session`, because the override arrives AFTER the
    /// session is built — the worker calls `set_model_override` on a `Box<dyn Session>`, exactly as
    /// it calls `set_run_id`. One `Config` clone per turn, against a process spawn.
    ///
    /// Precedence is per FIELD and non-empty-wins: a profile naming only a model keeps the global
    /// effort. Empty means INHERIT, never "clear", so an installation with no profiles directory —
    /// and every built-in profile, all of which ship `model: ""` — builds the same argv it always
    /// did.
    fn turn_cfg(&self) -> Config {
        let over = self.locked_model_override();
        if over.is_empty() {
            return self.cfg.clone();
        }
        let mut cfg = self.cfg.clone();
        if !over.model.is_empty() {
            cfg.model = over.model.clone();
        }
        if !over.effort.is_empty() {
            cfg.effort = over.effort.clone();
        }
        cfg
    }

    /// Tees one non-partial stdout line (+ newline) at full fidelity, including unclassified
    /// lines. Partial output is liveness only (STUDIO-1285). Best-effort: a sink write failure
    /// is warned once and never aborts the turn.
    fn tee_stdout(&self, line: &[u8]) {
        let mut guard = self.transcript.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = guard.as_mut().and_then(|t| t.stdout.as_mut()) {
            use std::io::Write as _;
            if w.write_all(line).and_then(|()| w.write_all(b"\n")).is_err() {
                self.warn_transcript_once();
            }
        }
    }

    /// Tees a stderr chunk to the transcript sink (best-effort). The capped in-memory buffer — the
    /// authoritative diagnostic — is written by the caller regardless, so a failing sink here can
    /// never discard the real stderr (Go `bestEffortStderr`).
    fn tee_stderr(&self, chunk: &[u8]) {
        let mut guard = self.transcript.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = guard.as_mut().and_then(|t| t.stderr.as_mut()) {
            use std::io::Write as _;
            if w.write_all(chunk).is_err() {
                self.warn_transcript_once();
            }
        }
    }

    fn warn_transcript_once(&self) {
        if !self.transcript_warned.swap(true, Ordering::SeqCst) {
            tracing::warn!(
                issue = %self.issue.identifier,
                "transcript write failed; agent output may be incompletely logged"
            );
        }
    }

    fn kill_after_result_grace(&self, pid: u32) {
        tracing::warn!(
            run_id = self.run_id.load(Ordering::SeqCst),
            pid,
            issue = %self.issue.identifier,
            "agent result exit grace expired; killing lingering process tree"
        );
        kill_tree(pid);
    }

    /// Provisions this run's scratch directory on first use and returns its path (STUDIO-1993). Off
    /// when no scratch root is configured or no run id is known yet.
    fn scratch_path(&self) -> Option<std::path::PathBuf> {
        let mut guard = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = crate::scratch::ScratchDir::provision(
                &self.cfg.scratch_root,
                self.run_id.load(Ordering::SeqCst),
            );
        }
        guard.as_ref().map(|s| s.path().to_path_buf())
    }
}

/// Removes the run's scratch directory when the session is dropped. Claude retains no session for
/// resume, so every scratch tree is removed at run end (STUDIO-1993); a cancelled run reaches this
/// too, since the worker drops the session future.
impl Drop for ClaudeSession {
    fn drop(&mut self) {
        let taken = self
            .scratch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        drop(taken); // `ScratchDir`'s own Drop removes the directory
    }
}

#[async_trait]
impl Session for ClaudeSession {
    fn set_activity_callback(&self, callback: crate::ActivityCallback) {
        *self
            .activity_callback
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(callback);
    }

    fn reset_conversation(&self) -> Result<(), AgentError> {
        self.thread_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.turn_n.store(0, Ordering::SeqCst);
        Ok(())
    }
    fn resume_from(&self, thread_id: &str) -> Result<(), AgentError> {
        if thread_id.is_empty() {
            return Err(AgentError::Other(
                "parked Claude session has no thread id".into(),
            ));
        }
        *self
            .thread_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = thread_id.to_string();
        Ok(())
    }
    fn account_oauth(&self) -> Option<bool> {
        *self.account_oauth.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn id(&self) -> String {
        format!(
            "{}-{}",
            self.locked_thread_id(),
            self.turn_n.load(Ordering::SeqCst)
        )
    }

    fn thread_id(&self) -> String {
        self.locked_thread_id().clone()
    }

    /// Mirrors Go `func (s *session) SetRunID(id int64) { s.runID = id }` — a plain store, guarded
    /// against a zero id by [`append_me_env`], which omits the variable entirely for `0`.
    fn set_run_id(&self, id: i64) {
        self.run_id.store(id, Ordering::SeqCst);
    }

    /// Stores the review-mode head SHA (STUDIO-715). Guarded against an empty value by
    /// [`append_review_env`], which emits nothing for it — so a non-review session's child env is
    /// unchanged.
    fn set_review_head(&self, sha: &str) {
        *self.locked_review_head() = sha.to_string();
    }

    /// Stores the dispatched teammate's profile model/effort (STUDIO-868). An all-empty override is
    /// stored as-is and read back as "inherit everything" by [`ClaudeSession::turn_cfg`], so it is
    /// indistinguishable from never having been called.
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
            .unwrap_or_else(|e| e.into_inner()) = token;
    }

    fn set_github_auth(&self, auth: Option<Arc<rhapsody_workspace::github::RunAuth>>) {
        if self.manager_config_dir.is_none() {
            *self.github_auth.lock().unwrap_or_else(|e| e.into_inner()) = auth;
        }
    }

    async fn stop(&self) -> Result<(), AgentError> {
        Ok(()) // per-turn processes; nothing persistent
    }

    async fn run_turn(
        &self,
        prompt: &str,
        attempt: Option<i64>,
        mut messages: Option<&mut mpsc::Receiver<String>>,
        on_event: &(dyn Fn(Event) + Send + Sync),
    ) -> (TurnResult, Option<AgentError>) {
        // Safety invariant: the workspace must be inside the root and equal to the cwd (upstream
        // §9.5). Go's runner imports `internal/workspace` for this exact check; the port reuses the
        // committed `validate_launch` rather than re-deriving a security invariant.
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
        tracing::info!(
            issue = %self.issue.identifier,
            turn = turn_n,
            attempt = attempt.unwrap_or(-1),
            resume = !self.thread_id().is_empty(),
            kubeconfig = (!self.cfg.kubeconfig.is_empty()).then_some(self.cfg.kubeconfig.as_str()),
            "agent turn start"
        );

        let guard_on = billing_guard_enabled(self.cfg.billing_guard);

        // argv: base command args ++ per-turn flags, resuming from the captured thread id.
        let resume = self.thread_id();
        let mut args = self.cmd_args.clone();
        args.extend(build_args(&self.turn_cfg(), &resume));
        if !self.cfg.kubeconfig.is_empty() {
            let home = match crate::cluster::credential_home() {
                Ok(home) => home,
                Err(e) => return (failed(Usage::default()), Some(e)),
            };
            let mut settings = crate::cluster::claude_settings(&self.cfg.kubeconfig, &home);
            if self.cfg.ultracode {
                settings["ultracode"] = serde_json::json!(true);
            }
            args.extend(["--settings".into(), settings.to_string()]);
        }

        let mut cmd = Command::new(&self.cmd_name);
        cmd.args(&args);
        cmd.current_dir(&self.ws_path);
        // Env scrub (re-applied every turn, incl. --resume turns): the tracker credential is ALWAYS
        // withheld (by name AND by value); billing/routing vars are withheld only when the guard is
        // on. appendMeEnv adds the "me" identity AFTER the scrub so it survives, including
        // SYMPHONY_RUN_ID when the worker threaded one on via `set_run_id` (STUDIO-675). A session
        // nobody set an id on still emits SYMPHONY_ISSUE alone, matching Go's SetRunID-uncalled
        // default.
        let drop_names: Vec<&str> = if guard_on {
            scrubbed_env_vars()
        } else {
            TRACKER_ENV_VARS.to_vec()
        };
        // §4.5: a manager run also drops GH_TOKEN and GITHUB_TOKEN, in addition to the tracker
        // credential the scrub below withholds by name AND value. Additive; `None` for every
        // non-manager run, so their env is byte-identical.
        let mut drop_names = drop_names;
        if self.manager_config_dir.is_some() {
            for name in crate::manager::MANAGER_DROP_ENV_VARS {
                drop_names.push(name);
            }
        }
        let base_env: Vec<String> = std::env::vars_os()
            .map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy()))
            .collect();
        let scrubbed = scrub_env(&base_env, &drop_names, &[self.cfg.tracker_api_key.as_str()]);
        let env = append_me_env(
            scrubbed,
            &self.issue.identifier,
            self.run_id.load(Ordering::SeqCst),
        );
        // Review-mode only, and additive: empty (every non-review run) emits nothing (STUDIO-715).
        let env = append_review_env(env, &self.locked_review_head());
        // STUDIO-2316: compose resources the agent starts are attributable to this run.
        let mut env = append_compose_env(env, self.run_id.load(Ordering::SeqCst));
        // §4.2: a manager run relocates Claude Code's config root to the dedicated directory, so
        // none of the operator's user-level hooks, plugins, MCP servers or permission rules load.
        // `None` for every non-manager run, so its env is byte-identical.
        if let Some(dir) = &self.manager_config_dir {
            env.push(format!("{}={dir}", crate::manager::MANAGER_CONFIG_DIR_ENV));
        }
        // §4.5: the model credential the relocated config root needs. Injected by name; absent on a
        // manager run whose operator store held no token, which leaves that run's env unchanged.
        if let Some(cred) = &self.manager_credential {
            env.push(format!("{}={cred}", crate::manager::MANAGER_CREDENTIAL_ENV));
        }
        // STUDIO-1584: the run's 1Password service-account token (when the project binds one) plus
        // the always-on biometric-disable variable. Injected into the child env only; never logged.
        {
            let token = self
                .onepassword_token
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            crate::onepassword::append_onepassword_env(&mut env, token.as_deref());
        }
        cmd.env_clear();
        // STUDIO-1993: point the child at this run's daemon-owned scratch directory, so its temp
        // files and cargo target dirs land where the janitor can reclaim them.
        if let Some(dir) = self.scratch_path() {
            crate::scratch::apply_env(&mut env, &dir);
        }
        if let Some(auth) = self
            .github_auth
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            auth.apply(&mut env);
        }
        crate::cluster::apply_env(&mut env, &self.cfg.kubeconfig);
        for kv in &env {
            if let Some((k, v)) = kv.split_once('=') {
                cmd.env(k, v);
            }
        }
        // New process group so the deadline/stall kill can SIGKILL the whole group (Go's
        // `SysProcAttr{Setpgid: true}` + `syscall.Kill(-pid, SIGKILL)`). Necessary, not sufficient:
        // the agent's tool children put themselves in groups of their own, which is why every kill
        // below is `kill_tree` and not a bare group kill (STUDIO-871).
        cmd.process_group(0);
        cmd.stdin(std::process::Stdio::piped());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());

        let mut child = match cmd.spawn() {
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
        let (mut stdin, mut stdout, mut stderr) =
            match (child.stdin.take(), child.stdout.take(), child.stderr.take()) {
                (Some(i), Some(o), Some(e)) => (Some(i), o, e),
                _ => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    return (failed(Usage::default()), Some(AgentError::StartupFailed));
                }
            };

        // Every await below can be reached by a DROP rather than a return: an operator Stop (and a
        // daemon shutdown) cancels a run by dropping this future, and the child leads its own process
        // group, so it would otherwise run on unattended. Arm the tree kill for the whole turn and
        // disarm it only once the child is reaped (STUDIO-840; STUDIO-871 widened the guard from the
        // group to the whole descendant tree, since every harness puts its tool children in a group
        // of their own).
        let mut tree_kill = KillTreeOnDrop::new(pid);

        // The FIRST stdin line is the prompt as one stream-json user message (INF-250). A write
        // failure (child never drained stdin / exited early) is not fatal — the scan loop still runs.
        match encode_user_message(prompt) {
            Ok(line) => {
                if let Some(s) = stdin.as_mut() {
                    let _ = s.write_all(&line).await;
                }
            }
            Err(e) => tracing::error!(
                issue = %self.issue.identifier, err = %e, "encode initial prompt failed"
            ),
        }

        let mut usage = Usage::default();
        let mut result: Option<TurnResult> = None;
        let mut scan_err: Option<String> = None;
        let mut billing_failed = false;
        // Per-turn (not per-session): each turn is a fresh `claude` process and `--resume` re-emits
        // its own system/init with apiKeySource every turn, so the assertion fires on the first
        // system/init of EVERY turn (Go `billingCheckedThisTurn`).
        let mut billing_checked = false;
        let mut terminal_seen = false;
        let mut result_grace_expired = false;
        let mut timed_out = false;
        let mut stderr_open = true;
        let mut mailbox_open = messages.is_some();
        let mut stderr_buf = CappedBuffer::new(MAX_STDERR_CAPTURE);
        let mut stdout_seen = false;
        let mut resume_refusal_only = !resume.is_empty();
        let mut acc: Vec<u8> = Vec::with_capacity(READ_CHUNK);
        let mut out_chunk = vec![0u8; READ_CHUNK];
        let mut err_chunk = vec![0u8; READ_CHUNK];

        let deadline = tokio::time::sleep_until(Instant::now() + self.cfg.turn_timeout);
        tokio::pin!(deadline);
        // Inactive until the first result; subsequent output cannot renew this bound.
        let result_grace = tokio::time::sleep(self.cfg.result_grace);
        tokio::pin!(result_grace);

        'outer: loop {
            tokio::select! {
                _ = &mut result_grace, if terminal_seen => {
                    self.kill_after_result_grace(pid);
                    result_grace_expired = true;
                    break 'outer;
                }
                // Turn deadline: kill the whole process TREE so a hung child (and every command it
                // launched, wherever it put them) dies and the pipes EOF. A captured result still
                // wins post-loop.
                _ = &mut deadline => {
                    kill_tree(pid);
                    timed_out = true;
                    break 'outer;
                }
                // Stdout: accumulate bytes and classify each complete line.
                r = stdout.read(&mut out_chunk) => {
                    match r {
                        Ok(0) => break 'outer, // EOF
                        Ok(n) => {
                            stdout_seen = true;
                            acc.extend_from_slice(&out_chunk[..n]);
                            loop {
                                let Some(pos) = acc.iter().position(|&b| b == b'\n') else {
                                    // No terminator yet: an unterminated token past the cap is the
                                    // ErrTooLong analogue.
                                    if acc.len() > MAX_STDOUT_LINE {
                                        scan_err = Some("token too long".to_string());
                                        break 'outer;
                                    }
                                    break;
                                };
                                let mut line: Vec<u8> = acc.drain(..=pos).collect();
                                line.pop(); // strip '\n'
                                if line.len() > MAX_STDOUT_LINE {
                                    scan_err = Some("token too long".to_string());
                                    break 'outer;
                                }
                                // Preserve the all-stdout replay guard: partial model output also
                                // disproves a pre-work missing-session refusal.
                                resume_refusal_only = resume_refusal_only
                                    && !terminal_seen
                                    && missing_resume_result(&line, &resume);
                                crate::cluster::log_refusal(&self.cfg.kubeconfig, &line);
                                let c = classify(&line);
                                if c.heartbeat {
                                    let callback = self.activity_callback.lock().unwrap_or_else(|e| e.into_inner()).clone();
                                    if let Some(callback) = callback {
                                        callback();
                                    }
                                    continue; // no tee, session metadata, event, usage or logging
                                }
                                self.tee_stdout(&line);
                                // Capture the session id for EVERY classified line, BEFORE the !ok
                                // gate, so a session id arriving on a non-surfaced line still seeds
                                // the thread id (else --resume / billing-guard association is lost).
                                if !c.session_id.is_empty() {
                                    let mut tid = self.locked_thread_id();
                                    if tid.is_empty() {
                                        *tid = c.session_id.clone();
                                    }
                                }
                                if !c.ok {
                                    continue;
                                }
                                if c.event.event_type == EVENT_SESSION_STARTED && !c.api_key_source.is_empty() {
                                    let mut auth = self.account_oauth.lock().unwrap_or_else(|e| e.into_inner());
                                    if auth.is_none() { *auth = Some(c.api_key_source == "none"); }
                                }
                                // Billing guard on the first system/init of THIS turn: apiKeySource
                                // must be "none". Otherwise kill the tree and abort.
                                if guard_on
                                    && c.event.event_type == EVENT_SESSION_STARTED
                                    && !billing_checked
                                {
                                    billing_checked = true;
                                    if !billing_guard_ok(&c.api_key_source) {
                                        kill_tree(pid);
                                        billing_failed = true;
                                        break 'outer;
                                    }
                                }
                                let mut ev = c.event.clone();
                                ev.pid = pid as i64;
                                // Only the terminal result carries the AUTHORITATIVE per-turn total.
                                if c.terminal && let Some(u) = ev.usage {
                                    usage = u;
                                }
                                if ev.limit.is_some() { self.note_limit_auth(); }
                                if c.terminal && c.result.status == TURN_FAILED && let Some(obs) = crate::ratelimit::parse_claude_limit_error(&c.result.result_text) {
                                    self.note_limit_auth();
                                    on_event(Event::limit_observed(obs));
                                }
                                on_event(ev);
                                if c.terminal {
                                    // The terminal result is in: close stdin NOW so the process can
                                    // exit and nothing is ever written after the result (INF-250).
                                    if !terminal_seen {
                                        result_grace.as_mut().reset(Instant::now() + self.cfg.result_grace);
                                        terminal_seen = true;
                                    }
                                    stdin = None;
                                    let mut tr = c.result.clone();
                                    tr.usage = usage;
                                    result = Some(tr);
                                }
                            }
                        }
                        Err(e) => {
                            scan_err = Some(e.to_string());
                            break 'outer;
                        }
                    }
                }
                // Stderr: drain into the capped buffer (+ transcript) so the child never blocks on a
                // full pipe.
                r = stderr.read(&mut err_chunk), if stderr_open => {
                    match r {
                        Ok(0) => stderr_open = false,
                        Ok(n) => {
                            stderr_buf.write(&err_chunk[..n]);
                            self.tee_stderr(&err_chunk[..n]);
                        }
                        Err(_) => stderr_open = false,
                    }
                }
                // Operator mailbox: fold a queued message into the live turn as a second user
                // message. Disabled the instant the terminal result lands (no write after result).
                m = recv_opt(&mut messages), if mailbox_open && !terminal_seen => {
                    match m {
                        Some(msg) => {
                            // Re-check terminal: a message dequeued in the same instant the result
                            // landed must NOT be written (it would risk a second result cycle). In
                            // that rare race the message is dropped — an honest "not delivered".
                            // Skip an unencodable message (Go `continue`).
                            if !terminal_seen && let Ok(line) = encode_user_message(&msg) {
                                let wrote = match stdin.as_mut() {
                                    Some(s) => s.write_all(&line).await.is_ok(),
                                    None => false,
                                };
                                if wrote {
                                    // Synthesized LOCALLY on the actual write (not parsed from
                                    // claude output): records the delivery.
                                    on_event(Event {
                                        event_type: EVENT_OPERATOR_MESSAGE.to_string(),
                                        timestamp: Some(Utc::now()),
                                        message: msg,
                                        turn: turn_n,
                                        pid: pid as i64,
                                        ..Default::default()
                                    });
                                } else {
                                    mailbox_open = false;
                                }
                            }
                        }
                        None => mailbox_open = false, // channel closed
                    }
                }
            }
        }

        // Close stdin, drain both pipes and reap. A result's SAME grace also bounds stderr and
        // wait: stdout EOF alone does not prove the CLI (or its background children) exited.
        drop(stdin); // close stdin (idempotent — the terminal branch may already have dropped it)
        let wait_res = if result_grace_expired {
            // Drop the pipes rather than waiting for an already-orphaned writer we cannot attribute.
            child.wait().await
        } else {
            let cleanup = async {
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
                                    stderr_buf.write(&buf[..n]);
                                    self.tee_stderr(&buf[..n]);
                                }
                            }
                        }
                    }
                };
                tokio::join!(drain_out, drain_err);
                child.wait().await
            };
            if terminal_seen {
                match tokio::time::timeout_at(result_grace.deadline(), cleanup).await {
                    Ok(res) => res,
                    Err(_) => {
                        self.kill_after_result_grace(pid);
                        child.wait().await
                    }
                }
            } else {
                cleanup.await
            }
        };
        tree_kill.disarm(); // reaped — nothing left to signal, and the pid may now be recycled

        // Billing abort (a system/init reported a non-"none" apiKeySource): refuse to bill.
        if billing_failed {
            return (failed(usage), Some(AgentError::BillingGuard));
        }
        // Missing --resume conversations are refused before work: older CLIs emit only stderr,
        // while 2.1.296 also emits one explicit zero-turn/zero-usage error result without init.
        // Recognize that closed shape before generic billing/result handling, never after other
        // stdout, a partial scan, or a timeout. Match the requested ID on both output channels.
        if !resume.is_empty()
            && matches!(&wait_res, Ok(s) if !s.success())
            && !timed_out
            && scan_err.is_none()
            && acc.is_empty()
            && (!stdout_seen || (resume_refusal_only && result.is_some()))
            && String::from_utf8_lossy(stderr_buf.bytes())
                .lines()
                .any(|line| {
                    line.trim() == format!("No conversation found with session ID: {resume}")
                })
        {
            return (failed(usage), Some(AgentError::ResumeUnavailable));
        }
        // Fail-closed billing guard: a result but no system/init observed → apiKeySource could not
        // be verified, so we cannot prove the turn ran on the logged-in subscription. Refuse it
        // (this only fires when a result would otherwise be returned; the timeout/scan-error/wait
        // paths below already fail). The `billing_guard_failed` leading token is the `errors.Is`
        // analogue; the appended context mirrors Go's wrapped message.
        if result.is_some() && guard_on && !billing_checked {
            return (
                failed(usage),
                Some(AgentError::Other(
                    "billing_guard_failed: no system/init observed; cannot verify apiKeySource"
                        .to_string(),
                )),
            );
        }

        // A terminal result observed on the stream is authoritative — return it even if a deadline
        // kill landed immediately after, so a real result is never discarded as a spurious timeout.
        if let Some(tr) = result {
            if tr.status == TURN_SUCCEEDED {
                return (tr, None);
            }
            return (tr, Some(AgentError::TurnFailed));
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
        // No terminal result observed.
        let exit_bad = matches!(&wait_res, Ok(s) if !s.success()) || wait_res.is_err();
        if exit_bad {
            for line in String::from_utf8_lossy(stderr_buf.bytes()).lines() {
                if let Some(obs) = crate::ratelimit::parse_claude_limit_error(line) {
                    self.note_limit_auth();
                    on_event(Event::limit_observed(obs));
                    break;
                }
            }
            let mut msg = truncate_stderr(stderr_buf.bytes());
            if stderr_buf.truncated {
                msg.push_str(" (stderr capped)");
            }
            let detail = match &wait_res {
                Ok(s) => format!("{s}"),
                Err(e) => format!("{e}"),
            };
            // A profile-supplied model is the first thing to suspect on a bare non-zero exit with no
            // result event: the CLI refuses an unknown `--model` exactly here, and its stderr names
            // neither the teammate nor the fact that the value came from a profile rather than from
            // `claude.model` (STUDIO-868, decision 1). The run still FAILS — this only makes the
            // failure attributable. Empty for every run with no override, which keeps the message
            // byte-identical to a daemon built before this existed.
            let whose = self.model_attribution();
            return (
                failed(usage),
                Some(AgentError::Other(format!(
                    "turn_failed: {detail}: {whose}{msg}"
                ))),
            );
        }
        (
            failed(usage),
            Some(AgentError::Other(
                "turn_failed: stream ended without a result event".to_string(),
            )),
        )
    }
}

/// Unlike the lenient protocol parser, missing evidence is not proof that replay is safe.
fn missing_resume_result(line: &[u8], resume: &str) -> bool {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(line) else {
        return false;
    };
    v["type"] == "result"
        && v["subtype"] == "error_during_execution"
        && v["is_error"] == true
        && v["num_turns"].as_u64() == Some(0)
        && v["duration_api_ms"].as_u64() == Some(0)
        && v["total_cost_usd"].as_f64() == Some(0.0)
        && [
            "input_tokens",
            "output_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ]
        .iter()
        .all(|key| v["usage"][key].as_u64() == Some(0))
        && v.get("modelUsage")
            .is_none_or(|models| models.as_object().is_some_and(|m| m.is_empty()))
        && v.get("result").is_none_or(|text| text.as_str() == Some(""))
        && v["errors"].as_array().is_some_and(|errors| {
            errors.len() == 1
                && errors[0].as_str()
                    == Some(format!("No conversation found with session ID: {resume}").as_str())
        })
}

/// Builds a `TURN_FAILED` result carrying the given usage.
fn failed(usage: Usage) -> TurnResult {
    TurnResult {
        status: TURN_FAILED.to_string(),
        usage,
        result_text: String::new(),
    }
}

/// Builds a `TURN_TIMED_OUT` result carrying the given usage.
fn timed_out_result(usage: Usage) -> TurnResult {
    TurnResult {
        status: TURN_TIMED_OUT.to_string(),
        usage,
        result_text: String::new(),
    }
}

/// Awaits the next operator message, or blocks forever when there is no mailbox (a `None` receiver
/// — the parity mirror of Go's nil channel, which blocks forever in `select`).
async fn recv_opt(messages: &mut Option<&mut mpsc::Receiver<String>>) -> Option<String> {
    match messages {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Frames one stream-json user-message INPUT line (newline-terminated). String content is the
/// proven-working shape (INF-250): a held-open stdin folds a second user message into the ongoing
/// turn at the next step boundary.
pub(crate) fn encode_user_message(text: &str) -> Result<Vec<u8>, serde_json::Error> {
    #[derive(serde::Serialize)]
    struct UserMsg<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
        message: Inner<'a>,
    }
    #[derive(serde::Serialize)]
    struct Inner<'a> {
        role: &'a str,
        content: &'a str,
    }
    let mut line = serde_json::to_vec(&UserMsg {
        kind: "user",
        message: Inner {
            role: "user",
            content: text,
        },
    })?;
    line.push(b'\n');
    Ok(line)
}

/// Renders the captured stderr for a failure error, bounded so a noisy agent can't inflate it (Go
/// `truncateStderr`).
fn truncate_stderr(b: &[u8]) -> String {
    if b.len() <= MAX_STDERR_MESSAGE {
        return String::from_utf8_lossy(b).into_owned();
    }
    let mut s = String::from_utf8_lossy(&b[..MAX_STDERR_MESSAGE]).into_owned();
    s.push_str("...(truncated)");
    s
}

/// Accumulates up to a fixed cap of bytes, then silently drops further writes and records that
/// truncation occurred (Go `cappedBuffer`). Every write reports the full length consumed and never
/// errors, so the stderr drain never blocks.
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
        let room = self.cap.saturating_sub(self.buf.len());
        if room > 0 {
            let take = if p.len() > room {
                self.truncated = true;
                &p[..room]
            } else {
                p
            };
            self.buf.extend_from_slice(take);
        } else if !p.is_empty() {
            self.truncated = true;
        }
    }

    fn bytes(&self) -> &[u8] {
        &self.buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EVENT_TURN_COMPLETED, Runner as _}; // trait method + the completed-event constant
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::time::Instant as StdInstant;

    use rhapsody_core::Issue;

    // The guard these tests take now lives at the crate root (`crate::ENV_GUARD`, STUDIO-902):
    // there is a second backend whose runner also reads `std::env::vars_os()`, and a guard private
    // to this module would not serialize the two env-mutating tests below against it. The rule is
    // unchanged — read lock to invoke `run_turn`, write lock to mutate the process environment.
    use crate::ENV_GUARD;

    /// RAII temp dir, unique per pid+counter, auto-removed (the port of Go's `t.TempDir()`).
    struct TempDir {
        dir: std::path::PathBuf,
    }

    impl TempDir {
        fn new() -> TempDir {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            let dir = std::env::temp_dir().join(format!(
                "rhapsody-runner-{}-{seq}-{nonce}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            TempDir { dir }
        }
        fn path(&self) -> String {
            self.dir.to_string_lossy().into_owned()
        }
        fn join(&self, name: &str) -> String {
            self.dir.join(name).to_string_lossy().into_owned()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if std::env::var_os("RHAPSODY_KEEP_TEST_DIRS").is_none() {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }
    }

    /// Writes a bash fake-claude script and returns its owning temp dir + path. Invoked as
    /// `bash <script>` (Go `writeFakeClaude`), so the script needs no executable bit.
    fn write_fake_claude(body: &str) -> (TempDir, String) {
        let dir = TempDir::new();
        let p = dir.join("fakeclaude.sh");
        std::fs::write(&p, body).expect("write fake script");
        (dir, p)
    }

    /// Builds a runner over `bash <script>` with a 5s turn timeout (Go `newRunner`).
    fn new_runner(script: &str, root: &str) -> Runner {
        Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.to_string(),
            turn_timeout: Duration::from_secs(5),
            ..Default::default()
        })
    }

    /// Creates an in-root workspace dir and returns its path (Go's `os.MkdirAll(root/id)`).
    fn make_ws(root: &TempDir, id: &str) -> String {
        let ws = root.join(id);
        std::fs::create_dir_all(&ws).expect("mkdir ws");
        ws
    }

    fn issue(id: &str, identifier: &str) -> Issue {
        Issue {
            id: id.to_string(),
            identifier: identifier.to_string(),
            ..Default::default()
        }
    }

    /// A `std::io::Write` sink backed by a shared buffer, so a test can read what the runner wrote to
    /// a transcript after the (owned) sink has been moved into the session.
    #[derive(Clone)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl SharedBuf {
        fn new() -> SharedBuf {
            SharedBuf(Arc::new(Mutex::new(Vec::new())))
        }
        fn string(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    impl std::io::Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A transcript sink that always fails, counting attempts (Go `failingWriter`).
    #[derive(Clone)]
    struct FailingWriter(Arc<AtomicUsize>);

    impl std::io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::other("disk full"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn partial_output_only_calls_activity_sink_across_turns() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-PARTIAL");
        let (_script_dir, script) = write_fake_claude(
            r#"
read -r prompt
printf '%s\n' '{"type":"stream_event","session_id":"partial-only","event":{"type":"message_start"}}'
printf '%s\n' '{"type":"system","subtype":"init","session_id":"complete-session","apiKeySource":"none"}'
for i in {1..100}; do
  printf '%s\n' '{"type":"stream_event","session_id":"partial-only","event":{"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":"partial-secret"}}}'
done
printf '%s\n' '{"type":"assistant","session_id":"complete-session","message":{"content":[{"type":"text","text":"complete"}]}}'
printf '%s\n' '{"type":"result","subtype":"success","session_id":"complete-session","usage":{"input_tokens":1,"output_tokens":2}}'
"#,
        );
        let raw = SharedBuf::new();
        let sess = new_runner(&script, &root.path())
            .start_session(
                &ws,
                issue("1", "MT-PARTIAL"),
                Some(Transcript {
                    stdout: Some(Box::new(raw.clone())),
                    stderr: None,
                }),
            )
            .await
            .unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let sink = Arc::clone(&count);
        sess.set_activity_callback(Arc::new(move || {
            sink.fetch_add(1, Ordering::SeqCst);
        }));
        let (types, on_event) = type_collector();
        for _ in 0..2 {
            let (result, error) = sess.run_turn("generate", None, None, &on_event).await;
            assert!(error.is_none(), "{error:?}");
            assert_eq!(result.usage.total_tokens, 3);
        }
        assert_eq!(count.load(Ordering::SeqCst), 202);
        assert_eq!(sess.thread_id(), "complete-session");
        assert_eq!(
            *types.lock().unwrap(),
            [
                EVENT_SESSION_STARTED,
                crate::EVENT_NOTIFICATION,
                EVENT_TURN_COMPLETED
            ]
            .repeat(2)
        );
        assert_eq!(raw.string().lines().count(), 6);
        assert!(!raw.string().contains("partial"));
    }

    /// Collects `on_event` event types into a shared vec, returning (collector, closure).
    fn type_collector() -> (Arc<Mutex<Vec<String>>>, impl Fn(Event) + Send + Sync) {
        let types = Arc::new(Mutex::new(Vec::new()));
        let sink = types.clone();
        (types, move |e: Event| {
            sink.lock().unwrap().push(e.event_type);
        })
    }

    /// Non-empty lines a fake captured from stdin (Go `readCaptureLines`).
    fn read_capture_lines(path: &str) -> Vec<String> {
        match std::fs::read_to_string(path) {
            Ok(s) => s
                .split('\n')
                .filter(|l| !l.trim().is_empty())
                .map(str::to_string)
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Parses a captured stream-json INPUT line and returns its message content (Go `decodeUserMsg`).
    fn decode_user_msg(line: &str) -> String {
        let v: serde_json::Value = serde_json::from_str(line).expect("captured stdin line is JSON");
        assert_eq!(v["type"], "user", "line not a user message: {line}");
        assert_eq!(v["message"]["role"], "user", "line role not user: {line}");
        v["message"]["content"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn limit_rejection_does_not_replace_terminal_usage_or_auth() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "LIMIT-1");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\nhead -n 1 >/dev/null\necho '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}'\necho '{\"type\":\"result\",\"is_error\":true,\"result\":\"You\\u0027ve hit your limit\",\"usage\":{\"input_tokens\":7,\"output_tokens\":3}}'\n",
        );
        let sess = new_runner(&script, &root.path())
            .start_session(&ws, issue("1", "LIMIT-1"), None)
            .await
            .unwrap();
        let events = Mutex::new(Vec::new());
        let (tr, err) = sess
            .run_turn("p", None, None, &|e| events.lock().unwrap().push(e))
            .await;
        assert!(err.is_some());
        assert_eq!(tr.usage.total_tokens, 10);
        assert_eq!(sess.account_oauth(), Some(true));
        let events = events.lock().unwrap();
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
    }

    #[tokio::test]
    async fn missing_resume_refusal_is_classified_only_before_work() {
        let _env = ENV_GUARD.read().await;
        // Claude Code 2.1.296 reports a missing --resume conversation with this zero-turn
        // error result as well as stderr; it emits no system/init or model/tool events.
        let refusal = serde_json::json!({
            "type": "result", "subtype": "error_during_execution", "is_error": true,
            "duration_ms": 12, "duration_api_ms": 0, "num_turns": 0,
            "total_cost_usd": 0, "session_id": "missing-session",
            "usage": {"input_tokens": 0, "output_tokens": 0,
                "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0},
            "modelUsage": {}, "errors": ["No conversation found with session ID: missing-session"]
        });
        let result_line = format!("printf '%s\\n' '{refusal}'\n");
        let mut cases = vec![
            ("stream-json refusal".to_string(), result_line.clone(), true),
            ("stderr-only refusal".to_string(), String::new(), true),
        ];
        for (field, value) in [
            ("num_turns", serde_json::json!(1)),
            ("duration_api_ms", serde_json::json!(1)),
            ("total_cost_usd", serde_json::json!(0.001)),
            ("is_error", serde_json::json!(false)),
            ("subtype", serde_json::json!("error_max_turns")),
            (
                "modelUsage",
                serde_json::json!({"model": {"inputTokens": 1}}),
            ),
            (
                "errors",
                serde_json::json!(["No conversation found with session ID: other-session"]),
            ),
            ("errors", serde_json::json!(["Authentication failed"])),
            ("usage", serde_json::Value::Null),
        ] {
            let mut altered = refusal.clone();
            altered[field] = value;
            cases.push((
                field.to_string(),
                format!("printf '%s\\n' '{altered}'\n"),
                false,
            ));
        }
        for field in [
            "input_tokens",
            "output_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ] {
            let mut altered = refusal.clone();
            altered["usage"][field] = serde_json::json!(1);
            cases.push((
                field.to_string(),
                format!("printf '%s\\n' '{altered}'\n"),
                false,
            ));
        }
        for (name, prefix) in [
            (
                "init",
                r#"{"type":"system","subtype":"init","apiKeySource":"none"}"#,
            ),
            (
                "billing init",
                r#"{"type":"system","subtype":"init","apiKeySource":"api"}"#,
            ),
            (
                "assistant tool",
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"Bash"}]}}"#,
            ),
            (
                "partial model output",
                r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"started work"}}}"#,
            ),
            ("unknown stdout", "unclassified output"),
        ] {
            cases.push((
                name.to_string(),
                format!("printf '%s\\n' '{prefix}'\n{result_line}"),
                false,
            ));
        }
        cases.push(("duplicate result".into(), result_line.repeat(2), false));
        cases.push((
            "partial trailing stdout".into(),
            format!("{result_line}printf '%s' 'partial'\n"),
            false,
        ));

        for guard_on in [true, false] {
            for (name, stdout, unavailable) in &cases {
                let root = TempDir::new();
                let ws = make_ws(&root, "RESUME-1");
                let (_s, script) = write_fake_claude(&format!(
                    "read -r prompt\nprintf '%s\\n' 'No conversation found with session ID: missing-session' >&2\n{stdout}exit 1\n"
                ));
                let sess = Runner::new(Config {
                    billing_guard: Some(guard_on),
                    ..new_runner(&script, &root.path()).cfg
                })
                .start_session(&ws, issue("1", "RESUME-1"), None)
                .await
                .unwrap();
                sess.resume_from("missing-session").unwrap();
                let (tr, err) = sess.run_turn("p", None, None, &|_| {}).await;
                if *unavailable {
                    assert_eq!(tr.status, TURN_FAILED);
                }
                assert_eq!(
                    matches!(err, Some(AgentError::ResumeUnavailable)),
                    *unavailable,
                    "{name}, guard={guard_on}: {err:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn restored_session_sends_resume_on_the_first_turn() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "PARK-1");
        let (_script_guard, script) = write_fake_claude(
            "#!/usr/bin/env bash\nprevious=\nfound=0\nfor arg in \"$@\"; do\n  if [[ $previous == --resume && $arg == saved-session ]]; then found=1; fi\n  previous=$arg\ndone\n[[ $found == 1 ]] || exit 9\nread -r prompt\nprintf '%s\\n' '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"saved-session\",\"apiKeySource\":\"none\"}' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"saved-session\",\"result\":\"continued\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n",
        );
        let session = new_runner(&script, &root.path())
            .start_session(&ws, issue("1", "PARK-1"), None)
            .await
            .unwrap();
        session.resume_from("saved-session").unwrap();
        let (_, error) = session
            .run_turn("Continue after the reset", None, None, &|_| {})
            .await;
        assert!(error.is_none(), "{error:?}");
        assert_eq!(session.thread_id(), "saved-session");
    }

    #[tokio::test]
    async fn stderr_limit_rejection_without_init_is_observed() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "LIMIT-STDERR");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\nhead -n 1 >/dev/null\nprintf '%s\\n' \"You've hit your weekly limit\" >&2\nexit 1\n",
        );
        let sess = new_runner(&script, &root.path())
            .start_session(&ws, issue("1", "LIMIT-STDERR"), None)
            .await
            .unwrap();
        let events = Mutex::new(Vec::new());
        let (_, err) = sess
            .run_turn("p", None, None, &|e| events.lock().unwrap().push(e))
            .await;
        assert!(err.is_some());
        assert_eq!(
            sess.account_oauth(),
            Some(true),
            "the subscription rejection itself classifies an early refusal"
        );
        let events = events.lock().unwrap();
        let obs = events.iter().find_map(|e| e.limit.as_ref()).unwrap();
        assert_eq!(obs.windows[0].window, "seven_day");
        assert_eq!(obs.status, crate::ratelimit::LimitStatus::Rejected);
    }

    // Mirrors Go `claude.TestRunTurnSuccessStreamsEventsAndUsage`.
    #[tokio::test]
    async fn run_turn_success_streams_events_and_usage() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-1");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-abc\",\"apiKeySource\":\"none\"}'\n\
             echo '{\"type\":\"assistant\",\"session_id\":\"sess-abc\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"working\"}]}}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"sess-abc\",\"usage\":{\"input_tokens\":100,\"output_tokens\":40}}'\n",
        );
        let r = new_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("1", "MT-1"), None)
            .await
            .expect("start session");
        let (types, on_event) = type_collector();
        let (res, err) = sess.run_turn("do the work", None, None, &on_event).await;
        assert!(err.is_none(), "RunTurn err = {err:?}");
        assert_eq!(res.status, TURN_SUCCEEDED, "status");
        assert_eq!(res.usage.total_tokens, 140, "usage total");
        let types = types.lock().unwrap();
        assert!(types.len() >= 3, "events = {types:?}");
        assert_eq!(types[0], EVENT_SESSION_STARTED);
        assert_eq!(types[types.len() - 1], EVENT_TURN_COMPLETED);
        assert_eq!(sess.thread_id(), "sess-abc");
        assert_eq!(sess.id(), "sess-abc-1");
    }

    // Mirrors Go `claude.TestRunTurnTeesRawTranscript`.
    #[tokio::test]
    async fn run_turn_tees_raw_transcript() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-T");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}'\n\
             echo '{\"type\":\"user\",\"note\":\"some-unclassified-line\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n\
             echo 'a stderr diagnostic' 1>&2\n",
        );
        let r = new_runner(&script, &root.path());
        let raw = SharedBuf::new();
        let err_buf = SharedBuf::new();
        let transcript = Transcript {
            stdout: Some(Box::new(raw.clone())),
            stderr: Some(Box::new(err_buf.clone())),
        };
        let sess = r
            .start_session(&ws, issue("t", "MT-T"), Some(transcript))
            .await
            .expect("start session");
        let (_types, on_event) = type_collector();
        let (_res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "err = {err:?}");
        let raw = raw.string();
        assert!(
            raw.contains(r#""subtype":"init""#)
                && raw.contains("some-unclassified-line")
                && raw.contains(r#""type":"result""#),
            "raw transcript missing lines:\n{raw}"
        );
        assert!(
            err_buf.string().contains("stderr diagnostic"),
            "stderr not captured: {:?}",
            err_buf.string()
        );
    }

    // Mirrors Go `claude.TestRunTurnTranscriptStderrFailureStillCapturesRealStderr`.
    #[tokio::test]
    async fn run_turn_transcript_stderr_failure_still_captures_real_stderr() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-SE");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}'\n\
             echo 'real-stderr-diagnostic' 1>&2\n\
             exit 3\n",
        );
        let r = new_runner(&script, &root.path());
        let writes = Arc::new(AtomicUsize::new(0));
        let fail_sink = FailingWriter(writes.clone());
        let transcript = Transcript {
            stdout: None,
            stderr: Some(Box::new(fail_sink)),
        };
        let sess = r
            .start_session(&ws, issue("se", "MT-SE"), Some(transcript))
            .await
            .expect("start session");
        let (_types, on_event) = type_collector();
        let (res, err) = sess.run_turn("p", None, None, &on_event).await;
        let err = err.expect("expected error for non-zero exit without a result");
        assert_eq!(res.status, TURN_FAILED, "status");
        assert!(
            err.to_string().contains("real-stderr-diagnostic"),
            "real stderr not captured despite failing transcript sink: {err}"
        );
        assert!(
            writes.load(Ordering::SeqCst) > 0,
            "expected the failing transcript stderr sink to have been written to"
        );
    }

    // Mirrors Go `claude.TestRunTurnContinuationSendsResume`.
    #[tokio::test]
    async fn run_turn_continuation_sends_resume() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-2");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             echo \"$@\" >> args.log\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-xyz\",\"apiKeySource\":\"none\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"sess-xyz\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n",
        );
        let r = new_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("2", "MT-2"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (_r1, e1) = sess.run_turn("first", None, None, &on_event).await;
        assert!(e1.is_none(), "turn 1: {e1:?}");
        let (_r2, e2) = sess.run_turn("continue", Some(2), None, &on_event).await;
        assert!(e2.is_none(), "turn 2: {e2:?}");
        let log = std::fs::read_to_string(format!("{ws}/args.log")).expect("read args.log");
        let lines: Vec<&str> = log.trim().split('\n').collect();
        assert_eq!(lines.len(), 2, "expected 2 invocations: {log:?}");
        assert!(
            !lines[0].contains("--resume"),
            "first turn must not resume: {:?}",
            lines[0]
        );
        assert!(
            lines[1].contains("--resume sess-xyz"),
            "continuation turn must resume sess-xyz: {:?}",
            lines[1]
        );
    }

    #[tokio::test]
    async fn cluster_credentials_reach_the_spawned_child_on_every_turn() {
        let _env = ENV_GUARD.write().await;
        let _sentinels = crate::cluster::TestEnv::install();
        let root = TempDir::new();
        let ws = make_ws(&root, "cluster");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\nhead -n 1 >/dev/null\nenv > env.log\nprintf '%s\\n' \"$@\" > args.log\necho '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}'\necho '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\"}'\n",
        );
        let r = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            kubeconfig: "/fake/agent-kubeconfig".into(),
            ..Default::default()
        });
        let session = r
            .start_session(&ws, issue("cluster", "CLUSTER-1"), None)
            .await
            .unwrap();
        let manager = r
            .start_manager_session(
                crate::manager::ManagerSessionStart {
                    cwd: ws.clone(),
                    config_dir: root.path(),
                    model: String::new(),
                    effort: String::new(),
                    run_timeout_ms: 5000,
                    model_credential: None,
                },
                issue("manager", "MANAGER-1"),
                None,
            )
            .unwrap();
        for session in [session, manager] {
            for _ in 0..2 {
                let (_, err) = session.run_turn("p", None, None, &|_| {}).await;
                assert!(err.is_none(), "{err:?}");
                let env = std::fs::read_to_string(format!("{ws}/env.log")).unwrap();
                assert!(
                    env.lines()
                        .any(|l| l == "KUBECONFIG=/fake/agent-kubeconfig")
                );
                assert!(!env.contains("operator-sentinel"));
                let args = std::fs::read_to_string(format!("{ws}/args.log")).unwrap();
                assert!(args.contains("Read("));
                assert!(args.contains("Bash("));
                assert!(args.contains(".ssh"));
            }
        }
    }

    // Mirrors Go `claude.TestRunTurnFailureResultReturnsError`.
    #[tokio::test]
    async fn run_turn_failure_result_returns_error() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-3");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"is_error\":true,\"session_id\":\"s\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}'\n",
        );
        let r = new_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("3", "MT-3"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_some(), "expected error for failed turn");
        assert_eq!(res.status, TURN_FAILED, "status");
    }

    // Mirrors Go `claude.TestRunTurnTimeout`.
    #[tokio::test]
    async fn run_turn_timeout() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-4");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}'\n\
             sleep 30\n",
        );
        let r = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            turn_timeout: Duration::from_millis(200),
            ..Default::default()
        });
        let sess = r
            .start_session(&ws, issue("4", "MT-4"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let start = StdInstant::now();
        let (res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(
            matches!(err, Some(AgentError::TurnTimeout)),
            "got {err:?}, want TurnTimeout"
        );
        assert_eq!(res.status, TURN_TIMED_OUT, "status");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "timeout too slow: {:?}",
            start.elapsed()
        );
    }

    // Mirrors Go `claude.TestRunTurnResultBeforeDeadlineReturnsResultNotTimeout`.
    #[tokio::test]
    async fn run_turn_result_before_deadline_returns_result_not_timeout() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-8");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"usage\":{\"input_tokens\":2,\"output_tokens\":3}}'\n\
             sleep 30\n",
        );
        let r = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            turn_timeout: Duration::from_millis(300),
            ..Default::default()
        });
        let sess = r
            .start_session(&ws, issue("8", "MT-8"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(
            err.is_none(),
            "RunTurn err = {err:?}, want none (terminal result captured before deadline)"
        );
        assert_eq!(
            res.status, TURN_SUCCEEDED,
            "must not be discarded as TurnTimedOut"
        );
        assert_eq!(res.usage.total_tokens, 5, "usage total");
    }

    // Mirrors Go `claude.TestStartSessionRejectsWorkspaceOutsideRoot`.
    #[tokio::test]
    async fn start_session_rejects_workspace_outside_root() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let outside = format!(
            "{}/evil/MT-9",
            std::path::Path::new(&root.path())
                .parent()
                .unwrap()
                .display()
        );
        let r = Runner::new(Config {
            command: "claude".to_string(),
            workspace_root: root.path(),
            turn_timeout: Duration::from_secs(1),
            ..Default::default()
        });
        let sess = r
            .start_session(&outside, issue("9", "MT-9"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (_res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(
            err.is_some(),
            "RunTurn must reject a workspace outside the root before launching"
        );
    }

    // Mirrors Go `claude.TestStartSessionInvalidCommand`.
    #[tokio::test]
    async fn start_session_invalid_command() {
        let root = TempDir::new();
        let ws = TempDir::new();
        let r = Runner::new(Config {
            command: "   ".to_string(),
            workspace_root: root.path(),
            turn_timeout: Duration::from_secs(1),
            ..Default::default()
        });
        let got = r.start_session(&ws.path(), Issue::default(), None).await;
        assert!(
            matches!(got.err(), Some(AgentError::InvalidCommand)),
            "want InvalidCommand"
        );
    }

    // Mirrors Go `claude.TestRunTurnScannerErrorOnOversizedLine`.
    #[tokio::test]
    async fn run_turn_scanner_error_on_oversized_line() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-5");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}'\n\
             perl -e 'print \"a\" x 11000000'\n\
             echo\n",
        );
        // This tests the scanner error, not throughput under the shared runner's host load.
        let r = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            turn_timeout: Duration::from_secs(60),
            ..Default::default()
        });
        let sess = r
            .start_session(&ws, issue("5", "MT-5"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (res, err) = sess.run_turn("p", None, None, &on_event).await;
        let err = err.expect("expected error for oversized stream line");
        assert!(
            err.to_string().contains("stream read error"),
            "error = {err:?}, want it to contain 'stream read error'"
        );
        assert_eq!(res.status, TURN_FAILED, "status");
    }

    // Mirrors Go `claude.TestRunTurnInitialPromptEncoding` (INF-250).
    #[tokio::test]
    async fn run_turn_initial_prompt_encoding() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-OM1");
        let cap_dir = TempDir::new();
        let cap = cap_dir.join("stdin_capture");
        let (_s, script) = write_fake_claude(&format!(
            "#!/usr/bin/env bash\n\
             IFS= read -r l1; printf '%s\\n' \"$l1\" >> {cap}\n\
             echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}}'\n\
             echo '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}'\n",
        ));
        let r = new_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("om1", "MT-OM1"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (res, err) = sess.run_turn("do the work", None, None, &on_event).await;
        assert!(err.is_none(), "RunTurn err = {err:?}");
        assert_eq!(res.status, TURN_SUCCEEDED, "status");
        let lines = read_capture_lines(&cap);
        assert_eq!(
            lines.len(),
            1,
            "captured {} stdin lines, want 1: {lines:?}",
            lines.len()
        );
        assert_eq!(
            decode_user_msg(&lines[0]),
            "do the work",
            "initial prompt content"
        );
    }

    // Mirrors Go `claude.TestRunTurnMidTurnInjection` (INF-250).
    #[tokio::test]
    async fn run_turn_mid_turn_injection() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-OM2");
        let cap_dir = TempDir::new();
        let cap = cap_dir.join("stdin_capture");
        let (_s, script) = write_fake_claude(&format!(
            "#!/usr/bin/env bash\n\
             IFS= read -r l1; printf '%s\\n' \"$l1\" >> {cap}\n\
             echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}}'\n\
             echo '{{\"type\":\"assistant\",\"session_id\":\"s\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"working\"}}]}}}}'\n\
             IFS= read -r l2; printf '%s\\n' \"$l2\" >> {cap}\n\
             sleep 0.3\n\
             echo '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}'\n",
        ));
        let r = new_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("om2", "MT-OM2"), None)
            .await
            .expect("start session");
        let (tx, mut rx) = mpsc::channel::<String>(4);
        tx.try_send("watch the branch".to_string())
            .expect("queue message");
        let op_events = Arc::new(Mutex::new(Vec::<Event>::new()));
        let sink = op_events.clone();
        let on_event = move |e: Event| {
            if e.event_type == EVENT_OPERATOR_MESSAGE {
                sink.lock().unwrap().push(e);
            }
        };
        let (res, err) = sess
            .run_turn("do the work", None, Some(&mut rx), &on_event)
            .await;
        assert!(err.is_none(), "RunTurn err = {err:?}");
        assert_eq!(res.status, TURN_SUCCEEDED, "status");
        let lines = read_capture_lines(&cap);
        assert_eq!(
            lines.len(),
            2,
            "captured {} stdin lines, want 2: {lines:?}",
            lines.len()
        );
        assert_eq!(decode_user_msg(&lines[0]), "do the work", "line0 = prompt");
        assert_eq!(
            decode_user_msg(&lines[1]),
            "watch the branch",
            "injected content"
        );
        let op = op_events.lock().unwrap();
        assert_eq!(op.len(), 1, "EventOperatorMessage count");
        assert_eq!(op[0].message, "watch the branch", "event message");
        assert_eq!(op[0].turn, 1, "event turn");
    }

    // Mirrors Go `claude.TestRunTurnNoWriteAfterResult` (INF-250).
    #[tokio::test]
    async fn run_turn_no_write_after_result() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-OM3");
        let cap_dir = TempDir::new();
        let cap = cap_dir.join("stdin_capture");
        let (_s, script) = write_fake_claude(&format!(
            "#!/usr/bin/env bash\n\
             IFS= read -r l1; printf '%s\\n' \"$l1\" >> {cap}\n\
             echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}}'\n\
             echo '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}'\n\
             if IFS= read -r l2; then printf 'POST:%s\\n' \"$l2\" >> {cap}; fi\n",
        ));
        let r = new_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("om3", "MT-OM3"), None)
            .await
            .expect("start session");
        let (tx, mut rx) = mpsc::channel::<String>(4);
        let (_t, on_event) = type_collector();
        let (res, err) = tokio::time::timeout(
            Duration::from_secs(5),
            sess.run_turn("do the work", None, Some(&mut rx), &on_event),
        )
        .await
        .expect("RunTurn hung after terminal result");
        assert!(err.is_none(), "RunTurn err = {err:?}");
        assert_eq!(res.status, TURN_SUCCEEDED, "status");
        // The run has ended; a late send must not be delivered.
        let _ = tx.try_send("too late".to_string());
        tokio::time::sleep(Duration::from_millis(200)).await;
        let lines = read_capture_lines(&cap);
        assert_eq!(
            lines.len(),
            1,
            "captured {} stdin lines, want 1 (prompt only): {lines:?}",
            lines.len()
        );
        assert_eq!(decode_user_msg(&lines[0]), "do the work", "line0 = prompt");
    }

    // Mirrors Go `claude.TestRunTurnStdinNotDrained`.
    #[tokio::test]
    async fn run_turn_stdin_not_drained() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-6");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n",
        );
        let r = new_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("6", "MT-6"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let start = StdInstant::now();
        let (res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "RunTurn err = {err:?}");
        assert_eq!(res.status, TURN_SUCCEEDED, "status");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "turn too slow: {:?}",
            start.elapsed()
        );
    }

    // Mirrors Go `claude.TestRunTurnBillingGuardFailsOnNonNoneAPIKeySource`.
    #[tokio::test]
    async fn run_turn_billing_guard_fails_on_non_none_api_key_source() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-BG");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"ANTHROPIC_API_KEY\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n",
        );
        let r = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            turn_timeout: Duration::from_secs(5),
            billing_guard: Some(true),
            ..Default::default()
        });
        let sess = r
            .start_session(&ws, issue("bg", "MT-BG"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(
            matches!(err, Some(AgentError::BillingGuard)),
            "got {err:?}, want BillingGuard"
        );
        assert_eq!(res.status, TURN_FAILED, "status");
    }

    // Mirrors Go `claude.TestRunTurnBillingGuardPassesOnNone`.
    #[tokio::test]
    async fn run_turn_billing_guard_passes_on_none() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-BG2");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n",
        );
        let r = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            turn_timeout: Duration::from_secs(5),
            billing_guard: Some(true),
            ..Default::default()
        });
        let sess = r
            .start_session(&ws, issue("bg2", "MT-BG2"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "RunTurn err = {err:?}");
        assert_eq!(res.status, TURN_SUCCEEDED, "status");
    }

    // Mirrors Go `claude.TestRunTurnBillingGuardDisabledSkipsAssertion`.
    #[tokio::test]
    async fn run_turn_billing_guard_disabled_skips_assertion() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-BG3");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"user\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n",
        );
        let r = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            turn_timeout: Duration::from_secs(5),
            billing_guard: Some(false),
            ..Default::default()
        });
        let sess = r
            .start_session(&ws, issue("bg3", "MT-BG3"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(
            err.is_none(),
            "RunTurn err = {err:?} (guard disabled should not assert)"
        );
        assert_eq!(res.status, TURN_SUCCEEDED, "status");
    }

    // env-dump fake: writes the child's environment to env.dump in cwd, then a passing turn.
    fn env_dump_script() -> (TempDir, String) {
        write_fake_claude(
            "#!/usr/bin/env bash\n\
             env > env.dump\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n",
        )
    }

    fn read_env_dump(path: &str) -> std::collections::HashMap<String, String> {
        let mut m = std::collections::HashMap::new();
        if let Ok(s) = std::fs::read_to_string(path) {
            for line in s.split('\n') {
                if let Some((k, v)) = line.split_once('=') {
                    m.insert(k.to_string(), v.to_string());
                }
            }
        }
        m
    }

    // Mirrors Go `claude.TestRunTurnGuardOnScrubsBillingAndTrackerEnv`.
    #[tokio::test]
    async fn run_turn_guard_on_scrubs_billing_and_tracker_env() {
        let _env = ENV_GUARD.write().await; // exclusive: mutates the process environment
        let tracker_secret = "lin_api_value_secret";
        // SAFETY: the write lock excludes every reader, so no other test observes the environment
        // mid-mutation; the vars are removed before the lock is released.
        unsafe {
            std::env::set_var("ANTHROPIC_API_KEY", "sk-should-be-scrubbed");
            std::env::set_var("CLAUDE_CODE_USE_BEDROCK", "1");
            std::env::set_var("LINEAR_API_KEY", tracker_secret);
            std::env::set_var("MY_CUSTOM_TRACKER", tracker_secret);
            std::env::set_var("KEEP_ME", "ok");
        }
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-ENV1");
        let (_s, script) = env_dump_script();
        let r = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            turn_timeout: Duration::from_secs(5),
            billing_guard: Some(true),
            tracker_api_key: tracker_secret.to_string(),
            ..Default::default()
        });
        let sess = r
            .start_session(&ws, issue("e1", "MT-ENV1"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (_res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "RunTurn err = {err:?}");
        let env = read_env_dump(&format!("{ws}/env.dump"));
        for name in scrubbed_env_vars() {
            assert!(
                !env.contains_key(name),
                "guard on: scrubbed var {name} leaked"
            );
        }
        assert!(
            !env.contains_key("MY_CUSTOM_TRACKER"),
            "tracker secret under custom name leaked"
        );
        assert_eq!(
            env.get("KEEP_ME").map(String::as_str),
            Some("ok"),
            "KEEP_ME"
        );
        assert!(
            env.get("PATH").is_some_and(|p| !p.is_empty()),
            "PATH must be inherited"
        );
        unsafe {
            std::env::remove_var("ANTHROPIC_API_KEY");
            std::env::remove_var("CLAUDE_CODE_USE_BEDROCK");
            std::env::remove_var("LINEAR_API_KEY");
            std::env::remove_var("MY_CUSTOM_TRACKER");
            std::env::remove_var("KEEP_ME");
        }
    }

    // STUDIO-1049 §4.2/§4.5: a MANAGER session relocates the config root, drops GH_TOKEN /
    // GITHUB_TOKEN in addition to the tracker credential, and runs the manager argv posture.
    //
    // Mutation: drop the `manager_config_dir` branch in `run_turn` and GH_TOKEN/GITHUB_TOKEN survive
    // (the test reds); drop the CLAUDE_CONFIG_DIR push and the config-root assertion reds.
    #[tokio::test]
    async fn manager_session_scrubs_github_env_and_sets_the_config_dir() {
        let _env = ENV_GUARD.write().await; // exclusive: mutates the process environment
        let tracker_secret = "lin_api_value_secret_mgr";
        unsafe {
            std::env::set_var("GH_TOKEN", "gh-should-be-scrubbed");
            std::env::set_var("GITHUB_TOKEN", "ghs-should-be-scrubbed");
            std::env::set_var("LINEAR_API_KEY", tracker_secret);
            std::env::set_var("KEEP_ME", "ok");
        }
        let root = TempDir::new();
        let cwd = make_ws(&root, "MT-MGR");
        let config_dir = make_ws(&root, "MT-MGR-config");
        let (_s, script) = env_dump_script();
        let r = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            turn_timeout: Duration::from_secs(5),
            tracker_api_key: tracker_secret.to_string(),
            ..Default::default()
        });
        let req = crate::manager::ManagerSessionStart {
            model: String::new(),
            effort: String::new(),
            cwd: cwd.clone(),
            config_dir: config_dir.clone(),
            run_timeout_ms: 0,
            model_credential: Some("sk-ant-oat01-test".to_string()),
        };
        let sess = r
            .start_manager_session(req, issue("m1", "MT-MGR"), None)
            .expect("start manager session");
        let (_t, on_event) = type_collector();
        let (_res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "run_turn err = {err:?}");
        let env = read_env_dump(&format!("{cwd}/env.dump"));
        for name in crate::manager::MANAGER_DROP_ENV_VARS {
            assert!(
                !env.contains_key(*name),
                "manager run: {name} must be scrubbed"
            );
        }
        assert!(
            !env.contains_key("LINEAR_API_KEY"),
            "manager run: the tracker key must still be scrubbed"
        );
        assert_eq!(
            env.get(crate::manager::MANAGER_CONFIG_DIR_ENV)
                .map(String::as_str),
            Some(config_dir.as_str()),
            "the dedicated manager config dir must be exported"
        );
        assert_eq!(
            env.get(crate::manager::MANAGER_CREDENTIAL_ENV)
                .map(String::as_str),
            Some("sk-ant-oat01-test"),
            "the model credential must be injected so the relocated config root can authenticate"
        );
        assert_eq!(env.get("KEEP_ME").map(String::as_str), Some("ok"));
        // The manager-only MCP config file was written, and it names the manager role.
        let mcp = std::fs::read_to_string(
            std::path::Path::new(&config_dir).join(crate::manager::MANAGER_MCP_CONFIG_FILE),
        )
        .expect("manager mcp config written");
        assert!(
            mcp.contains("\"manager\""),
            "mcp config names the role: {mcp}"
        );
        unsafe {
            std::env::remove_var("GH_TOKEN");
            std::env::remove_var("GITHUB_TOKEN");
            std::env::remove_var("LINEAR_API_KEY");
            std::env::remove_var("KEEP_ME");
        }
    }

    // STUDIO-1252: pin the actual lander launch, as well as its pure config helper.
    #[tokio::test]
    async fn lander_live_launch_has_only_read_tools_and_no_mcp_or_project_settings() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let cwd = make_ws(&root, "land-o-r-1");
        let (_script_dir, script) = write_fake_claude(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$@\" > argv.dump\nhead -n 1 >/dev/null\necho '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}'\necho '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"result\":\"observed live state\"}'\n",
        );
        let runner = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            permission_mode: "bypassPermissions".into(),
            extra_args: vec!["--tools".into(), "Bash".into()],
            inject_mcp: true,
            turn_timeout: Duration::from_secs(5),
            ..Default::default()
        });
        let session = runner
            .start_lander_session(&cwd, issue("land:o/r#1", "land:o/r#1"), None)
            .unwrap();
        let (result, error) = session
            .run_turn("check the live app", None, None, &|_| {})
            .await;
        assert!(error.is_none(), "{error:?}");
        assert_eq!(result.result_text, "observed live state");
        let argv: Vec<_> = std::fs::read_to_string(format!("{cwd}/argv.dump"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert!(
            argv.windows(2)
                .any(|w| w == ["--tools", crate::lander::LANDER_TOOLS])
        );
        assert!(
            argv.windows(2)
                .any(|w| w == ["--mcp-config", r#"{"mcpServers":{}}"#])
        );
        assert!(argv.windows(2).any(|w| w == ["--setting-sources", ""]));
        assert!(
            !argv
                .iter()
                .any(|arg| arg == "bypassPermissions" || arg == "Bash")
        );
    }

    // STUDIO-1049 §4.2/§4.3 — the LIVE launch's argv is the manager posture, not merely the pure
    // `manager_args` helper. alice's review B4: a mutation clearing `permission_mode`/`allowed_tools`/
    // `mcp_config`/`setting_sources` in `start_manager_session` stayed green because only the helper
    // was pinned. This drives `start_manager_session` + a real turn against a fake `claude` that
    // dumps its argv, so dropping ANY of the flags from the live launch reds this test.
    #[tokio::test]
    async fn manager_live_launch_argv_is_the_manager_posture() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let cwd = make_ws(&root, "MT-MGR-ARGV");
        let config_dir = make_ws(&root, "MT-MGR-ARGV-config");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             printf '%s\\n' \"$@\" > argv.dump\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n",
        );
        let r = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            turn_timeout: Duration::from_secs(5),
            // The install's mode is `bypassPermissions`; the manager must override it.
            permission_mode: "bypassPermissions".to_string(),
            ..Default::default()
        });
        let req = crate::manager::ManagerSessionStart {
            model: String::new(),
            effort: String::new(),
            cwd: cwd.clone(),
            config_dir: config_dir.clone(),
            run_timeout_ms: 0,
            model_credential: Some("sk-ant-oat01-argv".to_string()),
        };
        let sess = r
            .start_manager_session(req, issue("ma", "MT-MGR-ARGV"), None)
            .expect("start manager session");
        let (_t, on_event) = type_collector();
        let (_res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "run_turn err = {err:?}");

        let argv: Vec<String> = std::fs::read_to_string(format!("{cwd}/argv.dump"))
            .expect("argv.dump")
            .lines()
            .map(str::to_string)
            .collect();
        let after = |flag: &str| -> String {
            let i = argv
                .iter()
                .position(|a| a == flag)
                .unwrap_or_else(|| panic!("{flag} missing from the live manager argv: {argv:?}"));
            argv.get(i + 1)
                .cloned()
                .unwrap_or_else(|| panic!("{flag} has no value: {argv:?}"))
        };
        // §4.3: never inherit the install's `bypassPermissions`.
        assert_eq!(after("--permission-mode"), "default");
        assert!(
            !argv.iter().any(|a| a == "bypassPermissions"),
            "bypassPermissions must never reach a manager argv: {argv:?}"
        );
        // §4.2: `--mcp-config <manager-only file>` AND `--strict-mcp-config`, both explicit.
        assert_eq!(
            after("--mcp-config"),
            std::path::Path::new(&config_dir)
                .join(crate::manager::MANAGER_MCP_CONFIG_FILE)
                .to_string_lossy()
                .into_owned()
        );
        let mi = argv
            .iter()
            .position(|a| a == "--mcp-config")
            .expect("mcp-config");
        assert_eq!(
            argv[mi + 2],
            "--strict-mcp-config",
            "the strict flag must immediately follow the config: {argv:?}"
        );
        // STUDIO-1117: every built-in is disabled on the LIVE launch, not only in the helper.
        assert_eq!(after("--tools"), "");
        // §4.2: project/local setting sources are excluded.
        assert_eq!(after("--setting-sources"), "user");
        // §4.3: the allowlist is exactly the manager MCP tools, fully qualified.
        let allowed = after("--allowedTools");
        for name in allowed.split(',') {
            assert!(
                name.starts_with("mcp__symphony__"),
                "the manager allowlist may carry only manager MCP tools, got {name}: {allowed}"
            );
        }
        // §4.3: every built-in the pinned CLI exposes is denied.
        let denied = after("--disallowedTools");
        for b in crate::manager::MANAGER_DISALLOWED_BUILTIN_TOOLS
            .iter()
            .chain(crate::manager::MANAGER_DISALLOWED_EXTRA_BUILTINS)
        {
            assert!(
                denied.split(',').any(|n| n == *b),
                "built-in {b} missing from the LIVE launch's deny list: {denied}"
            );
        }
    }

    // Mirrors Go `claude.TestRunTurnGuardOffStillScrubsTrackerEnv`.
    #[tokio::test]
    async fn run_turn_guard_off_still_scrubs_tracker_env() {
        let _env = ENV_GUARD.write().await; // exclusive: mutates the process environment
        let tracker_secret = "lin_api_value_secret2";
        // SAFETY: see the sibling guard-on test — the write lock makes the mutation exclusive.
        unsafe {
            std::env::set_var("ANTHROPIC_API_KEY", "sk-billing-allowed-when-off");
            std::env::set_var("CLAUDE_CODE_USE_BEDROCK", "1");
            std::env::set_var("LINEAR_API_KEY", tracker_secret);
            std::env::set_var("MY_CUSTOM_TRACKER", tracker_secret);
        }
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-ENV2");
        let (_s, script) = env_dump_script();
        let r = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            turn_timeout: Duration::from_secs(5),
            billing_guard: Some(false),
            tracker_api_key: tracker_secret.to_string(),
            ..Default::default()
        });
        let sess = r
            .start_session(&ws, issue("e2", "MT-ENV2"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (_res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "RunTurn err = {err:?}");
        let env = read_env_dump(&format!("{ws}/env.dump"));
        assert_eq!(
            env.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("sk-billing-allowed-when-off"),
            "guard off: ANTHROPIC_API_KEY should be inherited"
        );
        assert_eq!(
            env.get("CLAUDE_CODE_USE_BEDROCK").map(String::as_str),
            Some("1"),
            "guard off: CLAUDE_CODE_USE_BEDROCK should be inherited"
        );
        assert!(
            !env.contains_key("LINEAR_API_KEY"),
            "guard off: LINEAR_API_KEY must still be scrubbed"
        );
        assert!(
            !env.contains_key("MY_CUSTOM_TRACKER"),
            "guard off: tracker secret under custom name must still be scrubbed"
        );
        unsafe {
            std::env::remove_var("ANTHROPIC_API_KEY");
            std::env::remove_var("CLAUDE_CODE_USE_BEDROCK");
            std::env::remove_var("LINEAR_API_KEY");
            std::env::remove_var("MY_CUSTOM_TRACKER");
        }
    }

    // Mirrors Go `claude.TestRunTurnResultBeforeInitCapturesThreadIDFromResult`.
    #[tokio::test]
    async fn run_turn_result_before_init_captures_thread_id_from_result() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-7");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"from-result\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n",
        );
        let r = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            turn_timeout: Duration::from_secs(5),
            billing_guard: Some(false),
            ..Default::default()
        });
        let sess = r
            .start_session(&ws, issue("7", "MT-7"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "RunTurn err = {err:?}");
        assert_eq!(res.status, TURN_SUCCEEDED, "status");
        assert_eq!(sess.thread_id(), "from-result", "ThreadID");
    }

    // Mirrors Go `claude.TestRunTurnNonSurfacedLineCapturesThreadID`.
    #[tokio::test]
    async fn run_turn_non_surfaced_line_captures_thread_id() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-NS");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"status\",\"session_id\":\"sess-x\"}'\n\
             echo '{\"type\":\"future_unknown_event\",\"session_id\":\"sess-ignored\"}'\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-y\",\"apiKeySource\":\"none\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"sess-y\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n",
        );
        let r = new_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("NS", "MT-NS"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "RunTurn err = {err:?}");
        assert_eq!(res.status, TURN_SUCCEEDED, "status");
        assert_eq!(
            sess.thread_id(),
            "sess-x",
            "session id from the first non-surfaced line must be captured"
        );
    }

    // Mirrors Go `claude.TestRunTurnBillingGuardFailsClosedWithoutSystemInit`.
    #[tokio::test]
    async fn run_turn_billing_guard_fails_closed_without_system_init() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-FC");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n",
        );
        let r = new_runner(&script, &root.path()); // BillingGuard unset => enabled (default)
        let sess = r
            .start_session(&ws, issue("fc", "MT-FC"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (res, err) = sess.run_turn("p", None, None, &on_event).await;
        let err = err.expect("want BillingGuard (fail closed on no system/init)");
        assert!(
            err.to_string().contains("billing_guard_failed"),
            "want billing_guard_failed category: {err}"
        );
        assert!(
            err.to_string().contains("no system/init observed"),
            "error should explain missing system/init: {err}"
        );
        assert_eq!(res.status, TURN_FAILED, "status");
    }

    // Mirrors Go `claude.TestCappedBufferBoundsAndRecordsTruncation`.
    #[test]
    fn capped_buffer_bounds_and_records_truncation() {
        let mut c = CappedBuffer::new(16);
        for _ in 0..10 {
            c.write(b"0123456789"); // 10 bytes
        }
        assert_eq!(c.bytes().len(), 16, "buffered bytes, want cap 16");
        assert!(c.truncated, "truncated flag not set after exceeding cap");
        // Exact-fit / under-cap writes must not flag truncation.
        let mut c2 = CappedBuffer::new(16);
        c2.write(b"0123456789");
        assert!(!c2.truncated, "truncated set before reaching cap");
    }

    // Mirrors Go `claude.TestRunTurnStderrIsBounded`.
    #[tokio::test]
    async fn run_turn_stderr_is_bounded() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-CAP");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             head -n 1 >/dev/null\n\
             head -c 1048576 /dev/zero | tr '\\0' 'x' >&2\n\
             exit 3\n",
        );
        let r = new_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("9", "MT-CAP"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (_res, err) = sess.run_turn("p", None, None, &on_event).await;
        let err = err.expect("expected error from non-zero exit without result");
        assert!(
            err.to_string().contains("stderr capped"),
            "error should note capping: {err}"
        );
        assert!(
            err.to_string().len() <= 8 * 1024,
            "formatted error unexpectedly large ({} bytes); stderr not bounded",
            err.to_string().len()
        );
    }

    /// STUDIO-675: the run id the worker threads onto the session MUST reach the agent child as
    /// `SYMPHONY_RUN_ID` (and its `RHAPSODY_*` twin), because `teams_post` / `teams_retain` resolve
    /// the posting run from that env and nothing else. Before this wiring the runner hardcoded 0,
    /// so every dispatched teammate's post failed with "SYMPHONY_RUN_ID is not set".
    ///
    /// Mirrors Go `worker.go`'s `SetRunID` call right after `StartSession`.
    #[tokio::test]
    async fn run_turn_emits_run_id_env_after_set_run_id() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-RUNID");
        let (_s, script) = env_dump_script();
        let r = new_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("r1", "MT-RUNID"), None)
            .await
            .expect("start session");
        sess.set_run_id(412);
        let (_t, on_event) = type_collector();
        let (_res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "RunTurn err = {err:?}");
        let env = read_env_dump(&format!("{ws}/env.dump"));
        assert_eq!(
            env.get("SYMPHONY_RUN_ID").map(String::as_str),
            Some("412"),
            "SYMPHONY_RUN_ID must carry the threaded run id"
        );
        assert_eq!(
            env.get("RHAPSODY_RUN_ID").map(String::as_str),
            Some("412"),
            "RHAPSODY_RUN_ID (STUDIO-603's twin spelling) must match"
        );
        assert_eq!(
            env.get("COMPOSE_PROJECT_NAME").map(String::as_str),
            Some("rhapsody-412"),
            "STUDIO-2316: compose resources must be attributable to the run"
        );
        assert_eq!(
            env.get("SYMPHONY_ISSUE").map(String::as_str),
            Some("MT-RUNID"),
            "SYMPHONY_ISSUE must still be set"
        );
    }

    /// STUDIO-1993: with a scratch root configured and a run id set, the claude child's env points
    /// `TMPDIR` and `CARGO_TARGET_DIR` at `<scratch_root>/<run_id>`, and the directory is removed when
    /// the session drops (claude retains no session for resume).
    #[tokio::test]
    async fn run_turn_points_tmpdir_and_cargo_target_dir_at_the_scratch_dir() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let scratch_root = TempDir::new();
        let ws = make_ws(&root, "MT-SCRATCH");
        let (_s, script) = env_dump_script();
        let mut r = new_runner(&script, &root.path());
        r.cfg.scratch_root = scratch_root.path();
        let dir = scratch_root.join("77");
        {
            let sess = r
                .start_session(&ws, issue("s1", "MT-SCRATCH"), None)
                .await
                .expect("start session");
            sess.set_run_id(77);
            let (_t, on_event) = type_collector();
            let (_res, err) = sess.run_turn("p", None, None, &on_event).await;
            assert!(err.is_none(), "RunTurn err = {err:?}");
            let env = read_env_dump(&format!("{ws}/env.dump"));
            assert_eq!(env.get("TMPDIR").map(String::as_str), Some(dir.as_str()));
            assert_eq!(
                env.get("CARGO_TARGET_DIR").map(String::as_str),
                Some(dir.as_str())
            );
        }
        assert!(
            !std::path::Path::new(&dir).exists(),
            "dropping the session must remove the run's scratch directory"
        );
    }

    /// The un-set default is unchanged: a session nobody called `set_run_id` on (a coordinator
    /// session, or any Teams-off dispatch) emits NO run-id env at all, exactly as Go does when
    /// `SetRunID` is never called. This is the byte-identical half of the change.
    #[tokio::test]
    async fn run_turn_without_set_run_id_emits_no_run_id_env() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-NORUNID");
        let (_s, script) = env_dump_script();
        let r = new_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("r2", "MT-NORUNID"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (_res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "RunTurn err = {err:?}");
        let env = read_env_dump(&format!("{ws}/env.dump"));
        assert!(
            !env.contains_key("SYMPHONY_RUN_ID") && !env.contains_key("RHAPSODY_RUN_ID"),
            "an unset run id must emit no run-id env"
        );
        assert_ne!(
            env.get("COMPOSE_PROJECT_NAME").map(String::as_str),
            Some("rhapsody-0"),
            "an unset run id must not pin a run compose project"
        );
    }

    /// STUDIO-1584: a project that binds a 1Password credential gets its token in the agent child
    /// env as `OP_SERVICE_ACCOUNT_TOKEN`, and every run — bound or not — carries
    /// `OP_BIOMETRIC_UNLOCK_ENABLED=false` so an unbound `op` call fails fast instead of raising a
    /// Touch ID prompt that would grant the operator's whole account.
    #[tokio::test]
    async fn run_turn_injects_the_onepassword_token_and_always_disables_biometric_unlock() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-OP-BOUND");
        let (_s, script) = env_dump_script();
        let r = new_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("r5", "MT-OP-BOUND"), None)
            .await
            .expect("start session");
        sess.set_onepassword_token(Some("ops_sentinel_value".to_string()));
        let (_t, on_event) = type_collector();
        let (_res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "RunTurn err = {err:?}");
        let env = read_env_dump(&format!("{ws}/env.dump"));
        assert_eq!(
            env.get("OP_SERVICE_ACCOUNT_TOKEN").map(String::as_str),
            Some("ops_sentinel_value"),
            "a bound run must carry its token"
        );
        assert_eq!(
            env.get("OP_BIOMETRIC_UNLOCK_ENABLED").map(String::as_str),
            Some("false"),
            "biometric unlock must be disabled for every run"
        );
    }

    #[tokio::test]
    async fn github_credentials_reach_the_child_and_absent_config_is_identity() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "FAKE-GH-1");
        let (_s, script) = env_dump_script();
        let runner = new_runner(&script, &root.path());
        let sess = runner
            .start_session(&ws, issue("gh1", "FAKE-GH-1"), None)
            .await
            .unwrap();
        let (_, on_event) = type_collector();
        let (_, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none());
        let baseline = read_env_dump(&format!("{ws}/env.dump"));
        sess.set_github_auth(None);
        let (_, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none());
        assert_eq!(baseline, read_env_dump(&format!("{ws}/env.dump")));
        sess.set_github_auth(Some(Arc::new(
            rhapsody_workspace::github::RunAuth::new("fake-studio49dev-token".into()).unwrap(),
        )));
        let (_, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none());
        let env = read_env_dump(&format!("{ws}/env.dump"));
        assert_eq!(env["GH_TOKEN"], "fake-studio49dev-token");
        assert_eq!(env["GITHUB_TOKEN"], "fake-studio49dev-token");
        assert_eq!(env["GIT_SSH_COMMAND"], "false");
        assert_eq!(env["GIT_CONFIG_VALUE_3"], "!gh auth git-credential");
        assert_eq!(std::fs::read_dir(&env["GH_CONFIG_DIR"]).unwrap().count(), 0);
        assert_ne!(env["GH_CONFIG_DIR"], format!("{}/.config/gh", env["HOME"]));
    }

    #[tokio::test]
    async fn run_turn_without_a_token_emits_no_token_but_still_disables_biometric_unlock() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-OP-UNBOUND");
        let (_s, script) = env_dump_script();
        let r = new_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("r6", "MT-OP-UNBOUND"), None)
            .await
            .expect("start session");
        let (_t, on_event) = type_collector();
        let (_res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "RunTurn err = {err:?}");
        let env = read_env_dump(&format!("{ws}/env.dump"));
        assert!(
            !env.contains_key("OP_SERVICE_ACCOUNT_TOKEN"),
            "an unbound run must carry no token"
        );
        assert_eq!(
            env.get("OP_BIOMETRIC_UNLOCK_ENABLED").map(String::as_str),
            Some("false"),
            "biometric unlock must be disabled even with no token"
        );
    }

    /// STUDIO-715 (design record `~/.rhapsody/docs/STUDIO-703-ticketless-pr-review.md`, §14.1
    /// F-SHA): a review run's head SHA is pinned ONCE, when its detached worktree is checked out,
    /// and reaches the agent as `SYMPHONY_REVIEW_HEAD` so the reviewer reports on the commit it is
    /// actually reading rather than re-asking GitHub for a head that may have moved since.
    #[tokio::test]
    async fn run_turn_emits_review_head_env_after_set_review_head() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "pr_o_r_7_alice");
        let (_s, script) = env_dump_script();
        let r = new_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("pr:o/r#7@alice", "pr:o/r#7@alice"), None)
            .await
            .expect("start session");
        let head = "0123456789abcdef0123456789abcdef01234567";
        sess.set_review_head(head);
        let (_t, on_event) = type_collector();
        let (_res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "RunTurn err = {err:?}");
        let env = read_env_dump(&format!("{ws}/env.dump"));
        assert_eq!(
            env.get("SYMPHONY_REVIEW_HEAD").map(String::as_str),
            Some(head),
            "SYMPHONY_REVIEW_HEAD must carry the pinned head"
        );
        assert_eq!(
            env.get("RHAPSODY_REVIEW_HEAD").map(String::as_str),
            Some(head),
            "RHAPSODY_REVIEW_HEAD (STUDIO-603's twin spelling) must match"
        );
    }

    /// The inertness half: every non-review run — which is every run this slice ships, since nothing
    /// dispatches a review yet — emits no review env at all, so the agent child's environment is
    /// byte-identical to one built before review mode existed.
    #[tokio::test]
    async fn run_turn_without_set_review_head_emits_no_review_env() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-NOREVIEW");
        let (_s, script) = env_dump_script();
        let r = new_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("r4", "MT-NOREVIEW"), None)
            .await
            .expect("start session");
        // An empty pin is the same as never pinning: a non-review dispatch must not emit the var.
        sess.set_review_head("");
        let (_t, on_event) = type_collector();
        let (_res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "RunTurn err = {err:?}");
        let env = read_env_dump(&format!("{ws}/env.dump"));
        assert!(
            !env.contains_key("SYMPHONY_REVIEW_HEAD") && !env.contains_key("RHAPSODY_REVIEW_HEAD"),
            "a non-review run must emit no review env"
        );
    }

    /// A zero id is a no-op, mirroring Go's `SetRunID` guard: the store being disabled (or
    /// `start_run` having failed) must not emit `SYMPHONY_RUN_ID=0`, which would resolve to no run
    /// and produce a confusing failure instead of the honest "not set".
    #[tokio::test]
    async fn set_run_id_zero_emits_no_run_id_env() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-ZERORUNID");
        let (_s, script) = env_dump_script();
        let r = new_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("r3", "MT-ZERORUNID"), None)
            .await
            .expect("start session");
        sess.set_run_id(0);
        let (_t, on_event) = type_collector();
        let (_res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "RunTurn err = {err:?}");
        let env = read_env_dump(&format!("{ws}/env.dump"));
        assert!(
            !env.contains_key("SYMPHONY_RUN_ID") && !env.contains_key("RHAPSODY_RUN_ID"),
            "a zero run id must emit no run-id env"
        );
    }

    /// STUDIO-840. An operator Stop cancels a run by DROPPING the worker's future (`spawn_worker`'s
    /// `tokio::select!` on the run's `CancelSignal`), and a dropped `tokio::process::Child` kills
    /// nothing — the `claude` group, spawned into its OWN process group, simply carried on. In
    /// production that meant a stopped run kept committing for 35 minutes and opened a pull request
    /// for a ticket the same Stop had already parked in Backlog.
    ///
    /// The property is "no process of the run survives the drop", which the entry map cannot observe.
    /// So this asserts on a GRANDCHILD the fake forks: it outlives its parent, and it writes the
    /// marker only if something the drop's kill missed was still running a second after the drop.
    /// Killing just the direct child (`kill_on_drop`) leaves it, so the assertion reds on that too.
    /// The grandchild stays in the agent's own group, so this pins 840's half; STUDIO-871's escaped
    /// tool child is pinned in `proctree` and in `filetracker_e2e`.
    #[tokio::test]
    async fn dropping_a_turn_kills_the_whole_agent_process_group() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-840");
        let survivor = root.join("survivor");
        // Fork the grandchild BEFORE announcing the session, so the init event proves it exists.
        let (_s, script) = write_fake_claude(&format!(
            "#!/usr/bin/env bash\n\
             head -n 1 >/dev/null\n\
             ( sleep 1; : > {survivor} ) &\n\
             echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}}'\n\
             sleep 30\n"
        ));
        // A long turn timeout: the deadline kill must not be what stops this run, or the test would
        // pass while the cancellation path is still inert.
        let r = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            turn_timeout: Duration::from_secs(60),
            ..Default::default()
        });
        let sess = r
            .start_session(&ws, issue("840", "MT-840"), None)
            .await
            .expect("start session");
        let (types, on_event) = type_collector();
        let mut turn = Box::pin(sess.run_turn("p", None, None, &on_event));
        // Drive the turn until the child has announced itself (and so has forked the grandchild).
        let started = async {
            loop {
                tokio::select! {
                    _ = &mut turn => panic!("the fake turn ended on its own"),
                    _ = tokio::time::sleep(Duration::from_millis(20)) => {
                        if !types.lock().expect("types lock").is_empty() {
                            break;
                        }
                    }
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), started)
            .await
            .expect("the agent child never started");

        drop(turn); // the Stop: `terminate` fires the cancel and the worker drops this future

        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(
            !std::path::Path::new(&survivor).exists(),
            "a process of the stopped run survived the cancellation and kept working ({survivor})"
        );
    }

    // ── Bounded post-result cleanup (STUDIO-1231) ─────────────────────────────────────────────
    fn assert_process_dead(pid: i32) {
        let out = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .expect("ps process state");
        let state = String::from_utf8_lossy(&out.stdout);
        assert!(
            state.trim().is_empty() || state.trim().starts_with('Z'),
            "process {pid} survived turn cleanup: {state}"
        );
    }

    async fn lingering_result_case(close_pipes: &str, is_error: bool) {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-1231");
        let (_s, script) = write_fake_claude(&format!(
            "#!/usr/bin/env bash\n\
             read -r prompt\n\
             echo $$ > leader.pid\n\
             set -m\n\
             sleep 60 >/dev/null &\n\
             echo $! > child.pid\n\
             ps -o pgid= -p \"$!\" > child.pgid\n\
             echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}}'\n\
             echo '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":{is_error},\"result\":\"captured handoff\",\"usage\":{{\"input_tokens\":2,\"output_tokens\":3}}}}'\n\
             {}\n\
             wait\n",
            close_pipes
        ));
        let grace = Duration::from_millis(200);
        let r = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            turn_timeout: Duration::from_secs(60),
            result_grace: grace,
            ..Default::default()
        });
        let sess = r
            .start_session(&ws, issue("1231", "MT-1231"), None)
            .await
            .expect("start session");
        sess.set_run_id(1231);
        let completed_at = Mutex::new(None);
        let on_event = |ev: Event| {
            if matches!(
                ev.event_type.as_str(),
                EVENT_TURN_COMPLETED | EVENT_TURN_FAILED
            ) {
                *completed_at.lock().unwrap() = Some(StdInstant::now());
            }
        };
        let (res, err) = tokio::time::timeout(
            grace + Duration::from_secs(2),
            sess.run_turn("p", None, None, &on_event),
        )
        .await
        .expect("a captured result must finish within its exit grace plus cleanup epsilon");
        let elapsed = completed_at
            .lock()
            .unwrap()
            .expect("result event")
            .elapsed();
        assert!(elapsed >= grace, "the live fake must get its exit grace");
        assert!(elapsed < grace + Duration::from_secs(2));
        assert_eq!(
            res.status,
            if is_error {
                TURN_FAILED
            } else {
                TURN_SUCCEEDED
            }
        );
        assert_eq!(res.result_text, "captured handoff");
        assert_eq!(res.usage.total_tokens, 5);
        if is_error {
            assert!(matches!(err, Some(AgentError::TurnFailed)));
        } else {
            assert!(err.is_none(), "captured success changed: {err:?}");
        }
        let leader = std::fs::read_to_string(format!("{ws}/leader.pid")).unwrap();
        let child_group = std::fs::read_to_string(format!("{ws}/child.pgid")).unwrap();
        assert_ne!(
            leader.trim(),
            child_group.trim(),
            "tool child must escape the CLI group"
        );
        for file in ["leader.pid", "child.pid"] {
            let pid = std::fs::read_to_string(format!("{ws}/{file}"))
                .expect("fake pid")
                .trim()
                .parse()
                .expect("numeric pid");
            assert_process_dead(pid);
        }
    }

    #[tokio::test]
    async fn result_then_lingering_process_completes_turn_successfully() {
        lingering_result_case(":", false).await;
    }

    #[tokio::test]
    async fn result_then_stdout_eof_still_bounds_stderr_and_process_cleanup() {
        lingering_result_case("exec 1>&-", false).await;
    }

    #[tokio::test]
    async fn result_then_both_pipes_close_still_bounds_process_wait() {
        lingering_result_case("exec 1>&- 2>&-", false).await;
    }

    #[tokio::test]
    async fn failed_result_then_lingering_process_preserves_failure() {
        lingering_result_case(":", true).await;
    }

    #[tokio::test]
    async fn result_grace_does_not_bound_work_before_a_result() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-1231-WORK");
        let (_s, script) = write_fake_claude(
            "read -r prompt\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"apiKeySource\":\"none\"}'\n\
             sleep 0.2\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\"}'\n",
        );
        let r = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            turn_timeout: Duration::from_secs(5),
            result_grace: Duration::from_millis(50),
            ..Default::default()
        });
        let sess = r
            .start_session(&ws, issue("1231", "MT-1231-WORK"), None)
            .await
            .unwrap();
        let (res, err) = sess.run_turn("p", None, None, &|_| {}).await;
        assert!(
            err.is_none(),
            "work before the result was bounded by exit grace: {err:?}"
        );
        assert_eq!(res.status, TURN_SUCCEEDED);
    }

    #[tokio::test]
    async fn result_then_prompt_exit_is_unchanged() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-1231-EXIT");
        let line = br#"{"type":"result","subtype":"success","result":"unchanged","usage":{"input_tokens":2,"output_tokens":3}}"#;
        let (_s, script) = write_fake_claude(&format!(
            "read -r prompt\necho '{{\"type\":\"system\",\"subtype\":\"init\",\"apiKeySource\":\"none\"}}'\necho '{}'\n",
            String::from_utf8_lossy(line)
        ));
        let r = Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.path(),
            result_grace: Duration::from_secs(3),
            ..Default::default()
        });
        let sess = r
            .start_session(&ws, issue("1231", "MT-1231-EXIT"), None)
            .await
            .unwrap();
        let (res, err) = tokio::time::timeout(
            Duration::from_secs(1),
            sess.run_turn("p", None, None, &|_| {}),
        )
        .await
        .expect("prompt exit must not wait for grace");
        assert!(err.is_none(), "{err:?}");
        assert_eq!(res, classify(line).result);
    }

    // ── Per-teammate model/effort (STUDIO-868) ──────────────────────────────────────────────────
    //
    // The property under test is WHICH ARGV a given identity produces, so these assert on the
    // argv the child process actually received (`args.log`, written by the fake from `"$@"`) —
    // never on the config that argv was built from.

    /// Writes a fake claude that appends its own argv to `args.log` in its cwd and then emits a
    /// successful one-turn stream.
    fn write_argv_recording_claude() -> (TempDir, String) {
        write_fake_claude(
            "#!/usr/bin/env bash\n\
             echo \"$@\" >> args.log\n\
             head -n 1 >/dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"none\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n",
        )
    }

    /// Runs ONE turn in its own workspace under `root` and returns the argv line the child saw.
    async fn argv_of_one_turn(
        r: &Runner,
        root: &TempDir,
        ws_id: &str,
        over: Option<crate::ModelOverride>,
    ) -> String {
        let ws = make_ws(root, ws_id);
        let sess = r
            .start_session(&ws, issue(ws_id, ws_id), None)
            .await
            .expect("start session");
        if let Some(o) = over {
            sess.set_model_override(o);
        }
        let (_t, on_event) = type_collector();
        let (_res, err) = sess.run_turn("p", None, None, &on_event).await;
        assert!(err.is_none(), "{ws_id}: {err:?}");
        std::fs::read_to_string(format!("{ws}/args.log"))
            .expect("read args.log")
            .trim()
            .to_string()
    }

    /// A runner over the argv-recording fake carrying the INSTALLATION-WIDE model/effort — the
    /// single global pair every run shared before STUDIO-868.
    fn global_model_runner(script: &str, root: &str) -> Runner {
        Runner::new(Config {
            command: format!("bash {script}"),
            workspace_root: root.to_string(),
            turn_timeout: Duration::from_secs(5),
            model: "global-model".to_string(),
            effort: "medium".to_string(),
            ..Default::default()
        })
    }

    /// **The STUDIO-868 acceptance criterion.** Two teammates whose profiles name different
    /// model/effort produce different `--model`/`--effort` on the wire — from ONE runner, which is
    /// the whole point: a runner is built per project and shared, and Teams picks the identity
    /// later.
    #[tokio::test]
    async fn two_teammates_argv_carry_their_own_profile_model_and_effort() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let (_s, script) = write_argv_recording_claude();
        let r = global_model_runner(&script, &root.path());

        let staff = argv_of_one_turn(
            &r,
            &root,
            "MT-STAFF",
            Some(crate::ModelOverride {
                identity: "alice".to_string(),
                model: "strong-model".to_string(),
                effort: "xhigh".to_string(),
            }),
        )
        .await;
        let swe1 = argv_of_one_turn(
            &r,
            &root,
            "MT-SWE1",
            Some(crate::ModelOverride {
                identity: "jerry".to_string(),
                model: "cheap-model".to_string(),
                effort: "low".to_string(),
            }),
        )
        .await;

        assert!(
            staff.contains("--model strong-model") && staff.contains("--effort xhigh"),
            "the staff engineer's profile must reach the argv: {staff:?}"
        );
        assert!(
            swe1.contains("--model cheap-model") && swe1.contains("--effort low"),
            "the SWE I's profile must reach the argv: {swe1:?}"
        );
        assert!(
            !staff.contains("global-model") && !swe1.contains("global-model"),
            "a profile value REPLACES the global, it does not join it: {staff:?} / {swe1:?}"
        );
        assert_ne!(
            staff, swe1,
            "alice and jerry must stop being the same engineer"
        );
    }

    /// **The regression that would silently re-model every existing run.** A teammate whose profile
    /// leaves model/effort empty — which is every built-in (`swe`, `reviewer`, `sre` all ship
    /// `model: ""`) — gets argv BYTE-IDENTICAL to the global-only path. Asserted as equality
    /// against a session that was never given an override at all, not as a substring.
    #[tokio::test]
    async fn an_inheriting_teammate_gets_argv_byte_identical_to_the_global_only_path() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let (_s, script) = write_argv_recording_claude();
        let r = global_model_runner(&script, &root.path());

        // No override at all: an installation with no `teams/profiles/` directory, or Teams off.
        let untouched = argv_of_one_turn(&r, &root, "MT-GLOBAL", None).await;
        // Routed to a teammate whose resolved profile names neither value.
        let inheriting = argv_of_one_turn(
            &r,
            &root,
            "MT-INHERIT",
            Some(crate::ModelOverride {
                identity: "jimmy".to_string(),
                model: String::new(),
                effort: String::new(),
            }),
        )
        .await;

        assert_eq!(
            inheriting, untouched,
            "an empty profile must leave the argv byte-identical to today"
        );
        assert!(
            untouched.contains("--model global-model") && untouched.contains("--effort medium"),
            "and that argv is still the global pair: {untouched:?}"
        );
    }

    /// Precedence is per-FIELD, not all-or-nothing: a profile that names only a model inherits the
    /// global effort, and vice versa.
    #[tokio::test]
    async fn a_half_filled_profile_overrides_only_the_field_it_names() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let (_s, script) = write_argv_recording_claude();
        let r = global_model_runner(&script, &root.path());

        let model_only = argv_of_one_turn(
            &r,
            &root,
            "MT-MODEL",
            Some(crate::ModelOverride {
                identity: "alice".to_string(),
                model: "strong-model".to_string(),
                effort: String::new(),
            }),
        )
        .await;
        assert!(
            model_only.contains("--model strong-model") && model_only.contains("--effort medium"),
            "an unnamed effort inherits the global: {model_only:?}"
        );

        let effort_only = argv_of_one_turn(
            &r,
            &root,
            "MT-EFFORT",
            Some(crate::ModelOverride {
                identity: "alice".to_string(),
                model: String::new(),
                effort: "xhigh".to_string(),
            }),
        )
        .await;
        assert!(
            effort_only.contains("--model global-model") && effort_only.contains("--effort xhigh"),
            "an unnamed model inherits the global: {effort_only:?}"
        );
    }

    /// The override is re-read every turn, so a `--resume` continuation stays on the teammate's
    /// model. `build_args` runs per turn, not per runner — this pins that that stays true.
    #[tokio::test]
    async fn a_continuation_turn_keeps_the_teammates_model() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-RESUME");
        let (_s, script) = write_argv_recording_claude();
        let r = global_model_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("RESUME", "MT-RESUME"), None)
            .await
            .expect("start session");
        sess.set_model_override(crate::ModelOverride {
            identity: "alice".to_string(),
            model: "strong-model".to_string(),
            effort: "xhigh".to_string(),
        });
        let (_t, on_event) = type_collector();
        let (_r1, e1) = sess.run_turn("first", None, None, &on_event).await;
        assert!(e1.is_none(), "turn 1: {e1:?}");
        let (_r2, e2) = sess.run_turn("continue", Some(2), None, &on_event).await;
        assert!(e2.is_none(), "turn 2: {e2:?}");

        let log = std::fs::read_to_string(format!("{ws}/args.log")).expect("read args.log");
        let lines: Vec<&str> = log.trim().split('\n').collect();
        assert_eq!(lines.len(), 2, "expected 2 invocations: {log:?}");
        for (n, line) in lines.iter().enumerate() {
            assert!(
                line.contains("--model strong-model") && line.contains("--effort xhigh"),
                "turn {} lost the teammate's model: {line:?}",
                n + 1
            );
        }
        assert!(
            lines[1].contains("--resume s"),
            "turn 2 resumes: {:?}",
            lines[1]
        );
    }

    /// **Decision 1 of STUDIO-868.** A profile naming a model the CLI rejects FAILS the run — that
    /// is not softened — but the failure must say whose profile asked for it. The CLI's own refusal
    /// is a non-zero exit with a one-line stderr that names neither the teammate nor the fact that
    /// the value came from a profile at all.
    #[tokio::test]
    async fn a_rejected_profile_model_fails_naming_the_teammate_and_the_model() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-BADMODEL");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             echo 'error: unknown model' >&2\n\
             exit 1\n",
        );
        let r = global_model_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("BAD", "MT-BADMODEL"), None)
            .await
            .expect("start session");
        sess.set_model_override(crate::ModelOverride {
            identity: "jerry".to_string(),
            model: "no-such-model".to_string(),
            effort: String::new(),
        });
        let (res, err) = sess.run_turn("p", None, None, &type_collector().1).await;
        assert_eq!(res.status, TURN_FAILED, "the run still fails");
        let msg = err
            .expect("a rejected model must fail the turn")
            .to_string();
        assert!(
            msg.contains("jerry") && msg.contains("no-such-model"),
            "the failure must name the teammate and the model it asked for: {msg:?}"
        );
        assert!(
            msg.contains("unknown model"),
            "and must not swallow the CLI's own stderr: {msg:?}"
        );
    }

    /// The other half of the same decision: with no profile override in play the failure text is
    /// BYTE-IDENTICAL to what a daemon built before STUDIO-868 produced — no empty brackets, no
    /// dangling "teammate ".
    #[tokio::test]
    async fn a_failure_with_no_override_carries_no_attribution_at_all() {
        let _env = ENV_GUARD.read().await;
        let root = TempDir::new();
        let ws = make_ws(&root, "MT-BADPLAIN");
        let (_s, script) = write_fake_claude(
            "#!/usr/bin/env bash\n\
             echo 'error: unknown model' >&2\n\
             exit 1\n",
        );
        let r = global_model_runner(&script, &root.path());
        let sess = r
            .start_session(&ws, issue("PLAIN", "MT-BADPLAIN"), None)
            .await
            .expect("start session");
        let (_res, err) = sess.run_turn("p", None, None, &type_collector().1).await;
        let msg = err.expect("the turn fails").to_string();
        assert_eq!(
            msg, "turn_failed: exit status: 1: error: unknown model\n",
            "an unrouted run's failure text must be unchanged"
        );
    }

    // STUDIO-900: Claude is re-expressed behind the pluggable-harnesses contract. This pins the
    // declared identity/capabilities rather than just the fact that `Runner` implements `Harness`
    // (the compiler already enforces that); a mutation that routed the claude backend through the
    // wrong `HarnessId` or reported a capability Claude does not actually have would pass every
    // other test in this file while failing only this one.
    #[test]
    fn claude_runner_declares_its_identity_and_capabilities() {
        let r = Runner::new(Config::default());
        assert_eq!(r.id(), HarnessId::Claude);
        let caps = r.capabilities();
        assert_eq!(
            caps.events,
            EventFidelity::Structured {
                tool_level: ToolEventGranularity::FileLevel
            }
        );
        assert_eq!(caps.steering, Steering::Live, "INF-250 holds stdin open");
        assert_eq!(caps.resume, Resume::Flags, "--resume <thread_id>");
        assert!(caps.mcp, "the daemon's MCP server is injected by default");
        assert_eq!(caps.sandbox, Sandbox::ToolAllowlist);
        assert_eq!(
            caps.usage,
            UsageDetail::TokensAndCost,
            "the harness reports total_cost_usd, even though Usage does not extract it yet"
        );
        assert!(
            !caps.budgets,
            "the daemon's turn deadline is not a CLI budget"
        );
        assert_eq!(caps.tool_naming, ToolNaming::McpDoubleUnderscore);
        assert_eq!(caps.stdin, StdinPolicy::HeldOpen);
    }

    /// STUDIO-1468 (review B1): the gate is only live because the REAL claude runner exposes its
    /// configured command to it. The acceptance tests in `rhapsody-orchestrator` drive the stand-in
    /// `agentfake::Fake` with the command injected by hand, so before this test they never touched
    /// this wiring — returning `None` here left the whole workspace green while the gate went inert
    /// in production. MUTATION: return `None` here and this test reds.
    #[test]
    fn claude_runner_exposes_its_configured_command_to_the_version_gate() {
        let r = Runner::new(Config {
            command: "my-claude".to_string(),
            ..Default::default()
        });
        assert_eq!(r.cli_command().as_deref(), Some("my-claude"));
    }

    /// CAPABILITY HONESTY (design §8; the ticket's mutation discipline: "flip an adapter declaration
    /// to claim resume or MCP support without fixture evidence; a capability-honesty test must
    /// fail"). Every declared capability that the committed STUDIO-869 capture can witness is
    /// crossed against it, so a declaration claiming something the measured CLI does not do reds
    /// HERE rather than silently breaking the refusal logic it exists to drive.
    ///
    /// The fixture is committed in-tree, so this needs no paid provider and no CLI installed.
    #[test]
    fn declared_capabilities_match_the_committed_capture() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../harness/harness-spike/claude");
        let read = |name: &str| {
            let p = root.join(name);
            std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
        };
        let happy = read("happy.jsonl");
        let resume = read("resume.jsonl");
        let caps = *Runner::new(Config::default()).capabilities();
        assert_eq!(
            crate::harness::declared_capabilities(HarnessId::Claude),
            caps,
            "the by-name reader must return the SAME constant this adapter declares"
        );

        // events: FileLevel — the happy capture carries a typed tool_use block, which a
        // command-only harness cannot emit.
        assert_eq!(
            caps.events,
            EventFidelity::Structured {
                tool_level: ToolEventGranularity::FileLevel
            }
        );
        assert!(
            happy.contains("\"type\":\"tool_use\""),
            "FileLevel evidence: happy.jsonl must carry a tool_use block"
        );

        // mcp: true + tool_naming: McpDoubleUnderscore — the capture calls the daemon's own tool and
        // spells it `mcp__<server>__<tool>`.
        assert!(
            caps.mcp,
            "the capture proves Claude reaches the daemon's tools"
        );
        assert!(
            happy.contains("mcp__symphony__symphony_state"),
            "McpDoubleUnderscore evidence: happy.jsonl must name the daemon's tool that way"
        );
        assert_eq!(caps.tool_naming, ToolNaming::McpDoubleUnderscore);

        // resume: Flags — the resume capture continues the SAME session the happy capture opened, so
        // `--resume <id>` is exercised, not merely declared.
        assert_eq!(caps.resume, Resume::Flags);
        let session_id = |text: &str| {
            text.split("\"session_id\":\"")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .map(str::to_string)
        };
        let happy_sid = session_id(&happy).expect("happy capture carries a session_id");
        let resume_sid = session_id(&resume).expect("resume capture carries a session_id");
        assert_eq!(
            happy_sid, resume_sid,
            "resume evidence: the resume capture must continue the happy capture's session"
        );

        // The coupled pair is independent for Claude, and the sandbox is the tool allowlist.
        assert_eq!(caps.sandbox, Sandbox::ToolAllowlist);
        assert_eq!(caps.mcp_sandbox, McpSandboxCoupling::Independent);

        // stdin: HeldOpen is the INF-250 mailbox; claude's own runner tests pin the held-open write
        // path, so the declaration is asserted here and exercised there.
        assert_eq!(caps.stdin, StdinPolicy::HeldOpen);
    }
}
