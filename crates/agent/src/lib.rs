//! rhapsody-agent — parity port of Go `internal/agent` (Symphony v0.4.0).
//!
//! Rhapsody's pluggable coding-agent abstraction and backends. It is backend-agnostic
//! (upstream §10): this crate ports `agent.go` (the `EventType`/`TurnStatus` value sets, `Usage`,
//! `Event`, `TurnResult`, `Transcript`, and the [`Runner`]/[`Session`] traits), `errors.go` (the
//! typed [`AgentError`] sentinels), `humanize.go` (the UI event humanizer — see [`humanize`]), and
//! the in-process [`fake::Fake`] backend (P5's test double). The `claude` subprocess backend lands
//! in the later P4 tasks (A2/A3).
//!
//! Porting decisions carried across the whole crate:
//! * Go's `type EventType string` / `type TurnStatus string` (whose zero value is the empty string
//!   and whose members are documented string values) map to `&'static str` constants + plain
//!   `String` fields, exactly as `rhapsody-store` ports Go's outcome/claim string enums. This keeps
//!   the "same string values" contract and lets a zero-value [`TurnResult`] carry an empty status,
//!   the parity mirror of Go's `var tr TurnResult; tr.Status == ""`.
//! * Go's `ctx context.Context` first argument becomes async cancellation (implicit; the traits are
//!   async, driven by the tokio orchestrator), so it is dropped from the Rust signatures.
//! * Go's `int` maps to `i64` (matching `rhapsody-store`); Go pointer fields (`*Usage`, `*int`,
//!   `time.Time` used as unset-able) become `Option<…>`.

pub mod claude;
pub mod cluster;
pub mod dispatch;
pub mod fake;
pub mod harness;
pub mod harness_version;
pub mod humanize;
pub mod lander;
pub mod manager;
pub mod onepassword;
pub mod opencode;
pub mod proctree;
pub mod ratelimit;
pub mod scratch;

pub use dispatch::{
    DispatchRefusal, DispatchRunner, LaunchContext, PreparedHarnessSpec, PreparedProvider,
    SessionStart, StartedSession, bridge_dispatch_runner, build_dispatch_runner,
    lower_provider_limits, lower_provider_plan, prepare_provider,
};
pub use harness::{
    BrokeredOpenCodeRefusal, CapabilityRefusal, CredentialTransport, Degradation, DispatchVerdict,
    EventFidelity, HARNESS_REGISTRY, Harness, HarnessCapabilities, HarnessId, HarnessKnobs,
    HarnessRegistryEntry, HarnessSpec, McpSandboxCoupling, ProviderLimits, ProviderOrigins,
    ProviderProtocol, ResolvedProviderPlan, Resume, SUPPORTED_OPENCODE_VERSIONS, Sandbox,
    StdinPolicy, Steering, ToolEventGranularity, ToolNaming, UsageDetail, WorkRequirements,
    brokered_opencode_version_row, check_brokered_opencode_controls, credential_transport,
    declared_capabilities, harness_id_for_name, harness_supports_protocol, validate,
};
pub use humanize::{LogEntry, humanize_stream_line};

/// Payload-free liveness notification, independent of agent events and transcripts.
pub type ActivityCallback = std::sync::Arc<dyn Fn() + Send + Sync>;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rhapsody_core::Issue;
use rhapsody_provider_broker::BrokerTurnAttempt;
use tokio::sync::mpsc;

// --- EventType (upstream §10.4) ---------------------------------------------------------------
// Normalized agent events forwarded to the orchestrator. Go models these as `type EventType
// string`; the six documented string values are the wire/observable contract, reproduced verbatim.

/// A backend session became live.
pub const EVENT_SESSION_STARTED: &str = "session_started";
/// A turn finished cleanly.
pub const EVENT_TURN_COMPLETED: &str = "turn_completed";
/// A turn failed.
pub const EVENT_TURN_FAILED: &str = "turn_failed";
/// A mid-turn notification (short summarized payload).
pub const EVENT_NOTIFICATION: &str = "notification";
/// The backend failed to start a session.
pub const EVENT_STARTUP_FAILED: &str = "startup_failed";
/// `EVENT_OPERATOR_MESSAGE` is synthesized LOCALLY by the runner when an operator message is
/// actually written to the live turn's stdin (INF-250). It is NEVER parsed from claude's output; it
/// records the delivery ([`Event::message`] = the operator's text, [`Event::turn`] = the turn it was
/// folded into) so the orchestrator can mark the stored row delivered.
pub const EVENT_OPERATOR_MESSAGE: &str = "operator_message";
/// An additive account-limit observation (STUDIO-1123); never carries token usage.
pub const EVENT_LIMIT_OBSERVED: &str = "limit_observed";
/// Internal, nonsecret session authentication classification; consumed by the worker bridge.
pub const EVENT_ACCOUNT_AUTH: &str = "account_auth";

// --- TurnStatus -------------------------------------------------------------------------------
// The outcome of a single turn. Go models these as `type TurnStatus string`.

/// The turn completed successfully.
pub const TURN_SUCCEEDED: &str = "succeeded";
/// The turn failed.
pub const TURN_FAILED: &str = "failed";
/// The turn exceeded its timeout.
pub const TURN_TIMED_OUT: &str = "timed_out";

/// `Usage` holds token counts (upstream §13.5).
///
/// `input_tokens`/`output_tokens` are the UNCACHED input/output counts (so the "(in/out)"
/// breakdown stays meaningful). `total_tokens` is the BILLED total = uncached input + output +
/// cache-creation + cache-read; the cache portion is (`total_tokens` − `input_tokens` −
/// `output_tokens`). This doc contract is carried over verbatim from Go — downstream billing math
/// depends on it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Usage {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
    pub total_tokens: i64,
}

/// `Event` is one normalized agent update.
///
/// `event_type` is Go's `Type EventType` (one of the `EVENT_*` constants); it is named `event_type`
/// because `type` is a Rust keyword. `timestamp` is Go's `time.Time`, modeled as
/// `Option<DateTime<Utc>>` so a zero-value `Event` is `Default`-constructible (`None` = unset); the
/// stream-json parser (A2) and runner (A3) fill it. `usage` is Go's `*Usage` pointer — present only
/// on usage-bearing events.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct Event {
    pub event_type: String,
    pub timestamp: Option<DateTime<Utc>>,
    /// subprocess pid (0 if unknown)
    pub pid: i64,
    /// short summarized payload
    pub message: String,
    /// present on usage-bearing events
    pub usage: Option<Usage>,
    /// Dollars reported by the harness, cumulative within this turn (STUDIO-1124).
    /// None is absent; subscription OpenCode commonly reports Some(0), not a free API price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// `turn` is the 1-based turn number the event belongs to; set on `EVENT_OPERATOR_MESSAGE` so
    /// the orchestrator can record which turn an operator message was delivered into (INF-250).
    /// Zero on events that don't carry a turn.
    pub turn: i64,
    /// Rhapsody-only payload; absent on every existing event.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<ratelimit::LimitObs>,
    /// Portable tool lifecycle, scoped to the harness session and current turn.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ToolCall {
    pub session_id: String,
    pub id: String,
    pub open: bool,
}

impl Event {
    pub fn limit_observed(obs: ratelimit::LimitObs) -> Self {
        Self {
            event_type: EVENT_LIMIT_OBSERVED.into(),
            timestamp: chrono::DateTime::from_timestamp(obs.observed_at_s, 0),
            limit: Some(obs),
            ..Default::default()
        }
    }
}

/// `TurnResult` summarizes a completed turn.
///
/// `status` is Go's `Status TurnStatus` (one of the `TURN_*` constants; empty on a zero value).
/// `usage` is a value (Go's `Usage`, not a pointer).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnResult {
    pub status: String,
    pub usage: Usage,
    /// `result_text` is the TAIL (last 4KB) of the final result text the agent emitted on this
    /// turn; empty on no-result exits. The hand-off marker lives at the END of the message, so the
    /// head is dropped on overflow. (taxonomy v2, INF-272)
    pub result_text: String,
}

/// `Transcript` captures an agent run's raw I/O for local logging (design spec §3).
///
/// Either field may be `None`. Passing `None` for the whole transcript (Go's `nil *Transcript`)
/// disables transcript capture. Go's `io.Writer` fields become boxed [`std::io::Write`] trait
/// objects — the runner (A3) writes the raw protocol stream one line per event, mirroring Go's
/// synchronous writes.
pub struct Transcript {
    /// raw protocol stream (e.g. stream-json), one line per event
    pub stdout: Option<Box<dyn std::io::Write + Send>>,
    /// agent diagnostics
    pub stderr: Option<Box<dyn std::io::Write + Send>>,
}

/// The model/effort a dispatched teammate's resolved profile asks for, overriding the
/// installation-wide `claude.model` / `claude.effort` for that ONE session (STUDIO-868).
///
/// Rhapsody-only (no Go counterpart — the frozen reference has no Teams). A field is "unset" when
/// empty, and an unset field INHERITS the global: a teammate whose profile names neither produces a
/// byte-identical argv to a daemon built before this existed, which is what keeps an installation
/// with no `~/.rhapsody/teams/profiles/` unchanged.
///
/// `identity` is carried for diagnostics alone — it never reaches the argv. It exists so a profile
/// naming a model the CLI rejects fails as "jimmy's profile asked for `<model>`" rather than as a
/// bare non-zero exit that names nobody.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelOverride {
    /// The routed teammate. Diagnostics only; empty when Teams is off, nobody was routed, or
    /// (STUDIO-901) `model`/`effort` came from `review.model`/`review.effort` rather than the
    /// routed teammate's own profile — so an empty `identity` no longer implies nobody was routed;
    /// `re.identity` on the dispatch is the real routing record.
    pub identity: String,
    /// `claude --model`; empty ⇒ inherit [`crate::claude::Config::model`].
    pub model: String,
    /// `claude --effort`; empty ⇒ inherit [`crate::claude::Config::effort`].
    pub effort: String,
}

impl ModelOverride {
    /// Whether this override changes any flag. A `false` override is indistinguishable from never
    /// having called [`Session::set_model_override`] at all.
    pub fn is_empty(&self) -> bool {
        self.model.is_empty() && self.effort.is_empty()
    }
}

/// `Session` is one live coding-agent conversation for one issue. The thread stays logically alive
/// across continuation turns (upstream §7.1, §10.3).
///
/// The trait is `Send + Sync` so the P5 orchestrator can hold a `Box<dyn Session>` across `.await`
/// points and share it between tasks.
#[async_trait]
pub trait Session: Send + Sync {
    /// Installs a run-local liveness sink for partial model output. Backends without partial
    /// output need no sink; complete messages continue through the ordinary event callback.
    fn set_activity_callback(&self, _callback: ActivityCallback) {}

    /// Authentication actually observed by this session. None means unknown, never inferred
    /// from the model. Read in the worker's event callback; contains no credential or I/O.
    fn account_oauth(&self) -> Option<bool> {
        None
    }

    /// Returns `"<thread_id>-<turn_id>"` for the most recent turn (upstream §10.2).
    fn id(&self) -> String;

    /// Returns the stable backend thread/session id (empty before turn 1).
    fn thread_id(&self) -> String;

    /// Restore a parked conversation. Refuse instead of silently starting fresh when unsupported.
    fn resume_from(&self, _thread_id: &str) -> Result<(), AgentError> {
        Err(AgentError::Other(
            "session resume is not supported by this harness".into(),
        ))
    }

    /// Forget an unavailable conversation before a single fresh-session fallback. Called only
    /// after resume failed before agent work started; never a retry for a failed tool/model turn.
    fn reset_conversation(&self) -> Result<(), AgentError> {
        Err(AgentError::Other(
            "fresh-session fallback is not supported by this harness".into(),
        ))
    }

    /// Preserve a conversation after a limit handoff or drain (including a successful last turn).
    fn retain_for_limit(&self) {}

    /// Records the store run-row id for this session, so the backend can expose it to the agent
    /// child as `SYMPHONY_RUN_ID`/`RHAPSODY_RUN_ID` (the "me" identity env, INF-473). Mirrors Go's
    /// `SetRunID`, which the worker calls once right after `StartSession` and before the first
    /// turn; a zero id (store disabled, or `start_run` failed) is a no-op, leaving the env unset
    /// rather than naming a run that does not exist.
    ///
    /// Takes `&self` because the worker holds the session behind a `Box<dyn Session>` — backends
    /// keep the id in interior-mutable state, as they already do for `thread_id`/`turn_n`.
    ///
    /// Defaulted to a no-op: Go reaches this through an OPTIONAL interface assertion
    /// (`sess.(interface{ SetRunID(int64) })`), so a backend that carries no run id is required to
    /// ignore it rather than to implement it.
    fn set_run_id(&self, _id: i64) {}

    /// Records the pull-request head SHA a REVIEW run was dispatched against, so the backend can
    /// expose it to the agent child as `SYMPHONY_REVIEW_HEAD`/`RHAPSODY_REVIEW_HEAD`.
    ///
    /// Rhapsody-only (no Go counterpart — the frozen reference has no review feature; design record
    /// `~/.rhapsody/docs/STUDIO-703-ticketless-pr-review.md`, §14.1 F-SHA), and shaped exactly like
    /// [`Session::set_run_id`]: `&self`, called once by the worker after `start_session` and before
    /// the first turn, defaulted to a no-op, and empty means "not a review" and emits nothing.
    ///
    /// The value is the SHA pinned when the review worktree was checked out. It exists so the agent
    /// reports on the commit it is actually looking at rather than re-asking GitHub for the head —
    /// a re-query mid-review returns a SHA whose changes were never read.
    fn set_review_head(&self, _sha: &str) {}

    /// Records the dispatched teammate's profile model/effort, so THIS session's turns run on that
    /// teammate's model instead of the installation-wide one (STUDIO-868).
    ///
    /// Rhapsody-only, and shaped exactly like [`Session::set_run_id`] and
    /// [`Session::set_review_head`]: `&self`, called once by the worker after `start_session` and
    /// before the first turn, defaulted to a no-op so a backend that cannot vary its model ignores
    /// it rather than implementing it. An override whose fields are all empty
    /// ([`ModelOverride::is_empty`]) changes nothing — the session keeps the global values.
    ///
    /// It lands on the SESSION rather than the runner because a runner is built once per
    /// `Effective`/`ResolvedProject` and shared by every teammate, while Teams picks the identity at
    /// dispatch. Moving runner construction to dispatch is the pluggable-harnesses design's slice 4
    /// (`~/.rhapsody/docs/pluggable-harnesses-design.md` §4.1) and is deliberately NOT done here:
    /// swapping a whole harness needs a different runner, but changing `--model` inside one does not.
    fn set_model_override(&self, _over: ModelOverride) {}

    /// Records the 1Password service-account token for this run (STUDIO-1584), so the backend can
    /// expose it to the agent child as `OP_SERVICE_ACCOUNT_TOKEN`.
    ///
    /// Rhapsody-only, and shaped exactly like [`Session::set_run_id`] and
    /// [`Session::set_review_head`]: `&self`, called once by the worker after `start_session` and
    /// before the first turn, defaulted to a no-op so a backend that cannot carry the token ignores
    /// it. `None` (the default) means the run's project binds no credential — the backend still
    /// disables 1Password biometric unlock, so an unbound `op` call fails fast with an auth error
    /// rather than raising a Touch ID prompt that would grant the operator's whole account.
    ///
    /// The value is injected into the agent subprocess env only; it must never be logged, recorded in
    /// a run's environment/transcript, or returned by an API.
    fn set_onepassword_token(&self, _token: Option<String>) {}
    /// Run-owned owner-scoped GitHub credentials; never passed to a manager session.
    fn set_github_auth(&self, _auth: Option<std::sync::Arc<rhapsody_workspace::github::RunAuth>>) {}

    /// Runs one turn with the given prompt, forwarding events to `on_event`. The returned
    /// `(TurnResult, Option<AgentError>)` mirrors Go's `(TurnResult, error)`: a `Some` error means
    /// the turn failed/timed out, and the `TurnResult` STILL carries the status (both are
    /// meaningful, so this is a tuple, not a `Result` that would drop one on error).
    ///
    /// `attempt` is Go's `*int` (the optional retry-attempt number). `messages` is the per-run
    /// operator mailbox (INF-250): while the turn is in flight the runner writes each received
    /// string to the agent's held-open stdin (folded into the ongoing turn at the next step
    /// boundary) and synthesizes an `EVENT_OPERATOR_MESSAGE`. `None` is valid and never yields —
    /// zero-cost for backends/tests with no mailbox. The SAME channel is passed across continuation
    /// turns, so a message that arrives between turns is drained at the start of the next turn.
    async fn run_turn(
        &self,
        prompt: &str,
        attempt: Option<i64>,
        messages: Option<&mut mpsc::Receiver<String>>,
        on_event: &(dyn Fn(Event) + Send + Sync),
    ) -> (TurnResult, Option<AgentError>);

    /// Runs one BROKERED turn: the worker has already synchronously armed the turn receipt and
    /// passes the paired move-only [`BrokerTurnAttempt`] here (design §10.2/§10.3). A brokered
    /// adapter re-probes its command, mints at most one `TurnAccess` from the attempt, generates its
    /// per-turn capability config/auth, and revokes the access before process-tree teardown.
    ///
    /// The DEFAULT is the legacy behavior: it drops any attempt (finalizing the pre-armed receipt as
    /// `no_capability`) and runs the ordinary [`Session::run_turn`]. That keeps every existing
    /// backend — and every run with no explicit provider — byte-identical, while a backend that
    /// materializes a broker session (`crate::opencode`) overrides it. Passing `Some` to a session
    /// that does not consume it is therefore fail-closed: the capability is never minted.
    async fn run_turn_brokered(
        &self,
        prompt: &str,
        attempt: Option<i64>,
        messages: Option<&mut mpsc::Receiver<String>>,
        on_event: &(dyn Fn(Event) + Send + Sync),
        broker: Option<BrokerTurnAttempt>,
    ) -> (TurnResult, Option<AgentError>) {
        drop(broker);
        self.run_turn(prompt, attempt, messages, on_event).await
    }

    /// Releases any backend resources held by the session. Per-turn backends (like Claude, which
    /// spawns a fresh process per turn) may implement this as a no-op, since no persistent process
    /// outlives a turn.
    async fn stop(&self) -> Result<(), AgentError>;
}

/// `Runner` starts a coding-agent session bound to a workspace and issue.
#[async_trait]
pub trait Runner: Send + Sync {
    /// Prepares a session whose subprocess(es) run with the given absolute workspace path as cwd
    /// (upstream §10.1, §10.2). A `None` transcript disables local raw-output logging.
    ///
    /// **Child stdin is per-harness, not a shared assumption** (`harness::StdinPolicy`,
    /// STUDIO-900): Claude requires it held open as the INF-250 operator-message mailbox
    /// (`claude::runner`'s `ClaudeSession::run_turn`), while codex hangs forever if it is (design
    /// record `~/.rhapsody/docs/pluggable-harnesses-design.md` §7.2). An implementation of this
    /// trait owns that decision for its own child process; nothing here defaults it.
    async fn start_session(
        &self,
        workspace_path: &str,
        issue: Issue,
        transcript: Option<Transcript>,
    ) -> Result<Box<dyn Session>, AgentError>;

    /// Starts a new conversation after an engine switch, never adopting a retained session.
    /// The default is correct for harnesses (including Claude) that start fresh on every dispatch.
    async fn start_fresh_session(
        &self,
        workspace_path: &str,
        issue: Issue,
        transcript: Option<Transcript>,
    ) -> Result<Box<dyn Session>, AgentError> {
        self.start_session(workspace_path, issue, transcript).await
    }
}

/// Typed agent error categories (upstream §10.6, §14.1) — the parity mirror of Go `errors.go`.
///
/// Each unit variant's `Display` reproduces the Go sentinel's exact text (e.g.
/// `ErrAgentNotFound = errors.New("agent_not_found")`), which is the observable contract callers
/// match on. [`AgentError::Other`] is the carrier for arbitrary/wrapped failures — the mirror of
/// Go's `errors.New`/`fmt.Errorf` values (a test-injected fake error, a backend transport failure).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentError {
    /// executable missing / not launchable
    #[error("agent_not_found")]
    AgentNotFound,
    #[error("agent_command_invalid")]
    InvalidCommand,
    #[error("startup_failed")]
    StartupFailed,
    #[error("turn_failed")]
    TurnFailed,
    #[error("turn_timeout")]
    TurnTimeout,
    /// A retained conversation is absent/expired, before any new model/tool work started.
    #[error("resume_unavailable")]
    ResumeUnavailable,
    /// Returned when the billing guard fails: the first system/init event did not report
    /// `apiKeySource == "none"`, so the agent would bill the metered API.
    #[error("billing_guard_failed")]
    BillingGuard,
    /// An arbitrary/wrapped failure carrying its message (Go's opaque `errors.New`/`fmt.Errorf`).
    #[error("{0}")]
    Other(String),
    /// The provider rejected the run's native login and the operator's current login is the very
    /// one that was rejected, so no retry can succeed until a human logs in again (STUDIO-1118). The
    /// message (`opencode_auth_needed: …`) names the fix. Rhapsody-only: typed so the orchestrator
    /// can hold the issue for a human instead of burning a timed retry every few minutes.
    #[error("{0}")]
    AuthNeeded(String),
    /// A manager entry's credential was rejected; selection may fall back to another harness.
    /// Rhapsody-only (STUDIO-1120), distinct from the native worker's human-login hold.
    #[error("{0}")]
    AuthFailed(String),
}

/// Serializes every test that spawns an agent child against the two that MUTATE the process
/// environment.
///
/// `run_turn` builds its child's environment from `std::env::vars_os()`, and Rust's `std::env` is
/// not internally synchronized the way Go's `os` package is — so a test calling `set_var` while
/// another is reading the whole environment is a real race. Every `run_turn`-invoking test takes
/// the READ lock; the two that `set_var`/`remove_var` take the WRITE lock, which excludes all
/// readers.
///
/// ⚠️ It lives at the CRATE root rather than inside one backend's test module (where it was until
/// STUDIO-902) because there are now two backends whose runners read the environment. A per-module
/// guard would serialize each backend's tests against itself and against nothing else, which is
/// exactly the race it exists to prevent. A tokio `RwLock` (not std) so the guard may be held
/// across an `await` without tripping `clippy::await_holding_lock`.
#[cfg(test)]
pub(crate) static ENV_GUARD: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_existing_event_serializes_without_an_additive_limit_key() {
        for kind in [
            EVENT_SESSION_STARTED,
            EVENT_TURN_COMPLETED,
            EVENT_TURN_FAILED,
            EVENT_NOTIFICATION,
            EVENT_STARTUP_FAILED,
            EVENT_OPERATOR_MESSAGE,
        ] {
            let event = Event {
                event_type: kind.into(),
                timestamp: chrono::DateTime::from_timestamp(1000, 0),
                pid: 42,
                message: "payload".into(),
                usage: Some(Usage {
                    input_tokens: 7,
                    total_tokens: 7,
                    ..Default::default()
                }),
                turn: 1,
                ..Default::default()
            };
            let expected = format!(
                r#"{{"event_type":"{kind}","timestamp":"1970-01-01T00:16:40Z","pid":42,"message":"payload","usage":{{"input_tokens":7,"output_tokens":0,"cache_creation_tokens":0,"cache_read_tokens":0,"total_tokens":7}},"turn":1}}"#
            );
            assert_eq!(serde_json::to_string(&event).unwrap(), expected);
        }
    }

    // Mirrors Go `agent.TestEnumsAndZeroValues` (agent_test.go). Go asserts the constants are
    // non-empty; we assert their exact string VALUES (the "same string values" contract) for all
    // six event types + three turn statuses, then the zero-value shapes.
    #[test]
    fn enums_and_zero_values() {
        assert_eq!(EVENT_SESSION_STARTED, "session_started");
        assert_eq!(EVENT_TURN_COMPLETED, "turn_completed");
        assert_eq!(EVENT_TURN_FAILED, "turn_failed");
        assert_eq!(EVENT_NOTIFICATION, "notification");
        assert_eq!(EVENT_STARTUP_FAILED, "startup_failed");
        assert_eq!(EVENT_OPERATOR_MESSAGE, "operator_message");

        assert_eq!(TURN_SUCCEEDED, "succeeded");
        assert_eq!(TURN_FAILED, "failed");
        assert_eq!(TURN_TIMED_OUT, "timed_out");

        // Event.usage is None on a zero value (Go's `*Usage` nil).
        let ev = Event::default();
        assert!(
            ev.usage.is_none(),
            "Event.usage should be None on zero value"
        );

        // TurnResult zero status is the empty string (Go's `tr.Status == ""`).
        let tr = TurnResult::default();
        assert!(
            tr.status.is_empty(),
            "TurnResult zero status should be empty"
        );
    }

    // The typed sentinels' Display text is the observable contract; assert it byte-for-byte against
    // the Go `errors.New(...)` strings.
    #[test]
    fn agent_error_display_matches_go_sentinels() {
        assert_eq!(AgentError::AgentNotFound.to_string(), "agent_not_found");
        assert_eq!(
            AgentError::InvalidCommand.to_string(),
            "agent_command_invalid"
        );
        assert_eq!(AgentError::StartupFailed.to_string(), "startup_failed");
        assert_eq!(AgentError::TurnFailed.to_string(), "turn_failed");
        assert_eq!(AgentError::TurnTimeout.to_string(), "turn_timeout");
        assert_eq!(AgentError::BillingGuard.to_string(), "billing_guard_failed");
        assert_eq!(AgentError::Other("boom".into()).to_string(), "boom");
    }
}
