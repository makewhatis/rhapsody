//! orchestrator — parity port of the core state + constructor from Go
//! `internal/orchestrator/orchestrator.go`.
//!
//! The [`Orchestrator`] owns all scheduling state; only the control task mutates it (Go: "only the
//! Run goroutine mutates it"). The Go orchestrator is loop-confined — every tracker write and
//! state-map mutation happens on the one control goroutine; the Rust design keeps that discipline
//! as a single owning task with channels in / channels out (no `Mutex` webs). O1 delivers the owned
//! state + constructor; the control loop, workers, persistence, and telemetry that read and mutate
//! this state land in later P5 tickets (O2–O7), each extending this struct and the entry types with
//! the fields its behavior needs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;

use chrono::{DateTime, Utc};
use rhapsody_core::{Issue, normalize_state};
use rhapsody_store::{self as store, Store};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;

use crate::control_loop::{CancelSignal, CancelWait, DEFAULT_RETENTION_DAYS, Event, WaitGroup};
use crate::effective::Effective;
use crate::warnings::WarningsState;

/// The worker-spawn seam signature (Go `spawn func(wctx, iss, attempt *int, re *runningEntry)`). The
/// Go `context` is dropped — the Rust worker is a task whose abort handle O7 owns, so cancellation is
/// a dropped future (mirroring `worker.rs`); [`Orchestrator::dispatch_issue`] passes the freshly-built
/// running entry so the spawn can stamp the worker's project deps / run id. See [`Orchestrator::spawn`].
pub(crate) type SpawnFn = Box<dyn Fn(&Issue, Option<i64>, &RunningEntry) + Send + Sync>;

/// One observed agent event, for the per-issue `recent_events` ring surfaced in the API. Mirrors Go
/// `EventRecord`.
#[derive(Debug, Clone, PartialEq)]
pub struct EventRecord {
    pub at: DateTime<Utc>,
    pub event: String,
    pub message: String,
}

/// Tracks a live worker (upstream §4.1.6, §4.1.8). Mirrors Go `runningEntry`.
///
/// The worker-machinery fields Go carries here — the cancellation handle (`cancel`), the per-run
/// operator-message mailbox (`mailbox`, INF-250), and the dispatch span context
/// (`dispatchSpanContext`) — need types that arrive with the worker (O3) and telemetry (P6); they
/// are added by those tickets. Fields are control-task-owned except the worker emission watermark.
#[derive(Debug, Clone, PartialEq)]
pub struct RunningEntry {
    pub issue: rhapsody_core::Issue,
    pub started_at: DateTime<Utc>,
    pub retry_attempt: i64,

    /// The worker's cancellation trigger (Go `runningEntry.cancel context.CancelFunc`), armed by
    /// [`dispatch_issue`](Orchestrator::dispatch_issue) before the spawn and fired by `terminate` /
    /// `shutdown` to kill the run (the SIGKILL path in production). The [`empty`](RunningEntry::empty)
    /// default is UNARMED (Go leaves `cancel` nil for test / legacy entries that never spawned a
    /// cancelable worker); its trivial `PartialEq`/`Debug` keep [`RunningEntry`]'s derives. An
    /// unarmed signal makes `cancel()` a silent no-op, so `handle_stop_run` checks
    /// `CancelSignal::is_armed` and refuses the stop outright rather than reporting a kill it did
    /// not deliver (STUDIO-840).
    pub(crate) cancel: CancelSignal,

    /// Owning project (Phase 2). Empty in the legacy single-project / test-injected path; stamped at
    /// dispatch from the resolved project. `project_repo` is carried for Phase 3 (worktrees).
    /// `project_group` is the stable per-project key shared by every slug of the same multi-slug
    /// project, so the per-project concurrency cap is counted across the whole group (falls back to
    /// `project_slug` for the legacy single-project path).
    pub project_slug: String,
    pub project_group: String,
    pub project_repo: String,
    /// The effective claude model for this dispatch, stamped from the owning project (or top-level).
    /// Carried so exit/terminate can label the run + token metrics by model without re-resolving the
    /// project. Empty when unset.
    pub model: String,

    /// The graphite-mode predecessor stacking hint passed to the worker on its first turn. Empty for
    /// every dispatch except a graphite-mode auto-promote (INF-318).
    pub stack_context: String,

    /// The rendered capability-instruction text prepended to the worker's first-turn prompt (BO-12).
    /// Computed at dispatch from the owning project's default capabilities ∪ the ticket's `rhapsody:*`
    /// labels, rendered through the capabilities registry. Empty when nothing resolves.
    pub capabilities_section: String,

    /// The Rhapsody Teams identity this run was routed to (STUDIO-643, T3a; design record
    /// `~/.rhapsody/docs/STUDIO-572-rhapsody-teams.md`, §3.1). Empty when Teams is off or when
    /// nobody was routed — in which case the run is byte-identical to a Teams-off dispatch.
    ///
    /// **In memory only.** The `runs` table is frozen: this is never persisted as a column, and the
    /// decision's per-run record is the `teams.route` / `teams.unrouted` *events* row instead
    /// (§3.4). Its one live consumer is
    /// [`LoadSnapshot::from_running`](crate::teams::LoadSnapshot::from_running), which counts live
    /// runs per identity so the router's tie-break can prefer the least busy teammate.
    pub identity: String,

    /// The rendered teammate section prepended to the worker's first-turn prompt (STUDIO-643) — the
    /// identity header plus the identity's resolved profile text. Empty when Teams is off, when
    /// nobody was routed, or when the profile failed to resolve; the `if !x.is_empty()` guard in
    /// `build_turn_prompt` then skips it and the prompt is byte-identical (§2.4 row 5), exactly as
    /// `capabilities_section` behaves.
    pub teammate_section: String,

    /// The model/effort this run's routed teammate's PROFILE asks for, resolved at dispatch from the
    /// same `profiles::resolve` call that produced `teammate_section` (STUDIO-868). Empty when Teams
    /// is off, when nobody was routed, when the profile failed to resolve, or — the common case —
    /// when the profile names neither, in which case the run inherits the installation-wide
    /// `claude.model` / `claude.effort` and its argv is byte-identical to today.
    ///
    /// **In memory only as a field**, and SNAPSHOTTED at dispatch into the durable per-run
    /// provenance (STUDIO-909: `rhapsody_run_provenance`, model + `model_origin` + provider), so the
    /// model a finished run actually used survives the config hot-reloads that motivated the
    /// record. The `teams.route` events row remains the routing record that names it too.
    pub model_override: rhapsody_agent::ModelOverride,

    /// The `agent.backend` the routed teammate's profile asked for (STUDIO-902). Empty ⇒ the
    /// configured backend, which is every dispatch that routed to nobody or to a teammate whose
    /// profile is silent about it.
    ///
    /// **Persisted** at dispatch as part of the run's provenance (STUDIO-909): the harness actually
    /// run (this value when the build implements it, else the configured backend) is written to
    /// `rhapsody_run_provenance` beside `harness_origin` and the model.
    pub harness: String,
    /// Frozen at dispatch from the selected runner, never re-resolved after a workflow reload.
    pub(crate) messages_next_turn: bool,
    /// Actual dispatch-time harness for credential failure attribution, independent of reloads.
    pub(crate) credential_harness: String,

    /// The config key that named the harness (STUDIO-909), so an operator can tell a profile's
    /// choice from the installation default. `profile` when the routed teammate's profile named an
    /// implemented harness, `agent.backend` otherwise. Persisted with the run.
    pub harness_origin: String,

    /// The config key that supplied the run's model (STUDIO-909): `review.model.<harness>` for a
    /// review run the override rewrote, `review.model` for the legacy bare-scalar spelling,
    /// `profile` for the routed teammate's own profile, else the harness's own key
    /// (`claude.model` / `opencode.model`). Persisted beside `harness_origin`; the model VALUE is
    /// resolved in [`persist_start_run`](Orchestrator::persist_start_run) from the same facts, so a
    /// hot-reload later cannot change what this run says it ran on.
    pub model_origin: String,

    /// The `latest_summon_at` of the most recent mid-run summons already delivered to this run's
    /// mailbox (INF-448). The poll-side router delivers a summons only when it is strictly after BOTH
    /// `started_at` and this watermark, then advances it — so a stable summons is injected at most
    /// once. Zero value = nothing delivered yet.
    pub last_delivered_summon_at: DateTime<Utc>,

    pub thread_id: String,
    pub session_id: String,
    /// Frozen for this run; policy must end the run before choosing another engine.
    pub engine_index: usize,
    pub engine: Option<crate::dispatch::DispatchEngine>,
    pub resume_session: String,
    pub(crate) resume_after_drain: bool,
    pub turn_count: i64,
    /// The last observed agent event type (one of `rhapsody_agent`'s `EVENT_*` values; Go's
    /// `agent.EventType`).
    pub last_event: String,
    pub last_message: String,
    pub last_event_at: DateTime<Utc>,
    /// Worker-stamped liveness, independent of the control loop's applied event/history time.
    pub(crate) worker_emit_time: crate::liveness::WorkerEmitTime,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,

    /// Live in-flight (current-turn) token estimate, set LAST-WINS from per-message assistant usage
    /// events while a turn is running (assistant `message.usage` is cumulative-within-the-turn, so
    /// the latest snapshot IS the current-turn total, NOT a delta to sum). RESET to 0 when the
    /// authoritative result event commits the per-turn total into `input_tokens`/etc., so the
    /// committed totals stay authoritative (no double-count) while `cur_*` gives a live mid-turn
    /// estimate for the dashboard. `cur_total_tokens` is billed-inclusive (upstream §13.5).
    pub cur_input_tokens: i64,
    pub cur_output_tokens: i64,
    pub cur_total_tokens: i64,

    /// Phase 4 durable-history bookkeeping. `run_id` is the `StartRun`-assigned run row id (0 ⇒
    /// store disabled / `StartRun` failed; every persist helper no-ops on 0). `event_seq` is the
    /// monotonic per-run event sequence for the history events table.
    pub run_id: i64,
    pub event_seq: i64,

    /// The CONCRETE per-run transcript file (the timestamped `*.jsonl`, NOT the `latest.jsonl`
    /// alias) reported by the worker once it opens the transcript. Threaded onto
    /// `runs.transcript_path` so a past run row resolves to its OWN transcript. Empty until the
    /// worker opens a transcript (or when local logging is disabled).
    pub transcript_path: String,

    /// Liveness probe state (CPU-based stall detection). `pgid` is the process-group id (== agent
    /// pid; 0 until the first PID event). `last_cpu_ticks` is the last observed cumulative group CPU;
    /// `cpu_sampled` whether it holds a prior sample; `last_cpu_active_at` the last time group CPU
    /// exceeded the configured CPU/wall-time fraction.
    pub pgid: i32,
    pub last_cpu_ticks: u64,
    pub cpu_sampled: bool,
    pub last_cpu_active_at: DateTime<Utc>,
    pub last_cpu_sample_at: DateTime<Utc>,
    pub cpu_failure_since: Option<DateTime<Utc>>,
    pub cpu_failure_logged: bool,
    /// Open calls in the current turn; never persisted or inherited by a retry.
    pub open_tool_calls: HashSet<String>,
    pub tool_turn_finished: bool,
    /// A captured result is awaiting runner cleanup, not stalled model work. Reset every turn.
    pub terminal_result_seen: bool,

    pub recent_events: Vec<EventRecord>,

    /// The review coordinates when this run is a ticketless PR review rather than a ticket run
    /// (STUDIO-715); `None` for every ticket dispatch, which is every dispatch this slice ships.
    ///
    /// Stamped by [`Orchestrator::dispatch_issue`] from `pending_review`, and read at exit to tear
    /// the detached worktree down — a `pr:` id never reaches a terminal tracker state, so
    /// `reconcile`'s cleanup never fires for one. `pub(crate)` like `cancel`: it is dispatch
    /// machinery, not part of the entry's observable shape.
    pub(crate) review: Option<crate::review::ReviewRun>,
    pub(crate) landing: Option<crate::landing::LandingRun>,

    /// Whether this run is a BROKERED dispatch — one prepared through the private provider broker
    /// (STUDIO-1002). `false` for every legacy native-login dispatch, which is byte-identical to
    /// before the feature.
    ///
    /// **In memory only, and deliberately narrow.** It is NOT the broker session (design §10.3 keeps
    /// that out of `RunningEntry`); it is the single boolean the token accounting needs, because the
    /// broker's finalized receipt is the run's authoritative usage while the child's own figures are
    /// comparison-only diagnostics (design §7.3). [`Orchestrator::on_agent_update`] therefore keeps
    /// the child's committed total on the ENTRY (the per-run token ceiling and the INF-208 floor
    /// still read it) but does NOT fold it into the cumulative `totals`, which is settled from the
    /// receipt alone. That is what makes the cancellation correction exact (STUDIO-1047): a run whose
    /// entry has already been terminated can be reconciled from the receipt without needing to know
    /// what the child had contributed, because it contributed nothing to the aggregate.
    pub(crate) brokered: bool,
    pub(crate) pricing: crate::budget::RunPricing,
}

impl RunningEntry {
    /// A running entry for `issue` with every scheduling/telemetry field at its zero value (times at
    /// the [`zero_time`] epoch, per the port's "never observed" convention). [`Orchestrator::dispatch_issue`]
    /// builds one and then stamps the dispatch fields (`started_at`, `retry_attempt`, the owning-project
    /// slug/group/repo, `model`, `stack_context`); `run_id` is stamped afterwards by `persist_start_run`.
    /// The worker-machinery fields Go sets in `dispatchIssue` (`cancel`, `mailbox`) are O7's.
    pub(crate) fn empty(issue: Issue) -> RunningEntry {
        RunningEntry {
            issue,
            landing: None,
            started_at: zero_time(),
            retry_attempt: 0,
            cancel: CancelSignal::default(),
            project_slug: String::new(),
            project_group: String::new(),
            project_repo: String::new(),
            model: String::new(),
            stack_context: String::new(),
            capabilities_section: String::new(),
            identity: String::new(),
            teammate_section: String::new(),
            model_override: rhapsody_agent::ModelOverride::default(),
            harness: String::new(),
            messages_next_turn: false,
            credential_harness: String::new(),
            harness_origin: String::new(),
            model_origin: String::new(),
            last_delivered_summon_at: zero_time(),
            review: None,
            brokered: false,
            pricing: crate::budget::RunPricing::default(),
            thread_id: String::new(),
            session_id: String::new(),
            engine_index: 0,
            engine: None,
            resume_session: String::new(),
            resume_after_drain: false,
            turn_count: 0,
            last_event: String::new(),
            last_message: String::new(),
            last_event_at: zero_time(),
            worker_emit_time: crate::liveness::WorkerEmitTime::default(),
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            cur_input_tokens: 0,
            cur_output_tokens: 0,
            cur_total_tokens: 0,
            run_id: 0,
            event_seq: 0,
            transcript_path: String::new(),
            pgid: 0,
            last_cpu_ticks: 0,
            cpu_sampled: false,
            last_cpu_active_at: zero_time(),
            last_cpu_sample_at: zero_time(),
            cpu_failure_since: None,
            cpu_failure_logged: false,
            open_tool_calls: HashSet::new(),
            tool_turn_finished: true,
            terminal_result_seen: false,
            recent_events: Vec::new(),
        }
    }
}

/// Tracks a scheduled retry (upstream §4.1.7). Mirrors Go `retryEntry`.
///
/// Go also carries the live `*time.Timer` here; the Rust retry timer arrives with the retry queue
/// (O5) and is added then.
#[derive(Debug, Clone, PartialEq)]
pub struct RetryEntry {
    pub issue_id: String,
    pub identifier: String,
    pub attempt: i64,
    pub due_at: DateTime<Utc>,
    pub err: String,

    /// Owning project (Phase 2), so the retry re-fetches from the right slug and re-checks the right
    /// per-project caps. Empty in the legacy single-project path.
    pub project_slug: String,
    pub project_repo: String,

    /// The last-known full issue for a LIVE retry (carried from the running entry at schedule time).
    /// It lets `on_retry` continue already-in-flight work that has dropped OUT of the candidate set
    /// without being terminal — filter narrowing gates fresh dispatch only, not the lifecycle of
    /// work in flight. Zero-value (`id == ""`) for boot-recovered entries and legacy/test paths.
    pub issue: rhapsody_core::Issue,

    /// The teammate this parked work belongs to (carried from the running entry at schedule time,
    /// exactly like [`issue`](Self::issue) above), so a run backing off still counts against its
    /// owner's implementation capacity in
    /// [`LoadSnapshot::from_running_and_retries`](crate::teams::LoadSnapshot::from_running_and_retries)
    /// instead of reading as idle for the whole backoff window.
    ///
    /// Zero-value (`""`) for boot-recovered entries and legacy/test paths — the same gap `issue`
    /// carries, and stated rather than discovered. **A retry recovered after a daemon restart
    /// therefore does NOT count toward capacity until it re-dispatches**, because the identity was
    /// never persisted and re-deriving it by routing would be circular (routing needs the very load
    /// snapshot being built).
    ///
    /// The gap closes on a SUCCESSFUL re-dispatch, not on one retry fire: every requeue path in
    /// `on_retry` — continuation and backoff poll failure, in-flight state recheck failure, and
    /// slot parking — retains the identity it just took out, so an entry that keeps missing a slot
    /// or keeps hitting a flaky tracker carries the
    /// empty string forward for as long as that lasts. Accepted: it is the pre-Teams behaviour, and
    /// the alternative is persisting a routing decision that re-dispatch is entitled to revisit.
    pub identity: String,

    /// Phase 4 recovery bookkeeping. `due_at_ms` is the wall-clock unix-ms persisted due time (for
    /// `SaveRetry` + boot re-arm). `recovered` marks a boot-recovered entry keyed by IDENTIFIER
    /// (`issue_id == ""`); `on_retry` matches its candidate by `.identifier` and re-keys to the real
    /// opaque id before dispatch (Phase 4 §3.7).
    pub due_at_ms: i64,
    pub recovered: bool,
}

/// Aggregates token + runtime accounting (upstream §4.1.8, §13.5). Mirrors Go `Totals`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Totals {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    pub seconds_running: f64,
}

/// A graphite-mode predecessor stacking FACT (issue id → {branch, PR}), carried from the
/// auto-promote pass to the next tick's standard dispatch. Storing the raw fact (not a rendered
/// string) means the "STACK ON: …" hint is built with the DISPATCH-time `workspace_mode`, so a
/// config reload between promote and dispatch can't hand the agent a wrong-mode recipe. Mirrors Go
/// `stackHint`. The promote pass that produces it and the dispatch that consumes it land in O6/O2.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StackHint {
    pub branch: String,
    pub pr_number: i64,
}

/// Owns all scheduling state; only the control task mutates it. Mirrors Go `Orchestrator`.
///
/// O1 roots the state the loop schedules against — the running / claimed / retrying / completed
/// maps, the pending-stack map, token totals, the injectable clock, and the resolved [`Effective`]
/// config. Later P5 tickets add their state to this struct: the control-event channel + drain
/// bookkeeping (O7), the durable store + async event writer (O4), telemetry handles (P6), the
/// per-project warning maps + read-only tracker surfaces (O6/O4), the worker-spawn seam (O3), and
/// the GitHub-summons source (O6).
pub struct Orchestrator {
    pub github_credentials: Arc<rhapsody_workspace::github::Credentials>,
    pub(crate) landing_requests: Vec<crate::landing::LandingRequest>,
    pub(crate) pending_landing: HashMap<String, crate::landing::LandingRun>,
    pub(crate) landing_refusals: HashSet<(crate::prstate::PrCoord, String)>,
    /// The `(pull request, head)` pairs for which the watcher has already logged that an APPROVED
    /// pull request is not being offered to auto-merge because its origin subject is parked for a
    /// human (STUDIO-1441), mirroring [`landing_refusals`](Orchestrator::landing_refusals).
    ///
    /// The park gate is the ONE early return in `service_review_pr` that can refuse an approved,
    /// at-head pull request without any auto-merge line — in booch#641 it did exactly that for 1.5h
    /// while the daemon kept ticking. The log is the fix; this set is only its once-per-head guard,
    /// so the watcher does not repeat the same sentence about the same commit every 22s. Dropped
    /// with the pull request when it leaves the watch set.
    pub(crate) parked_merge_refusals: HashSet<(crate::prstate::PrCoord, String)>,
    pub(crate) landing_operator_pending: HashSet<i64>,
    pub(crate) landing_task: Option<crate::landing::LandingTask>,
    /// Landing-enabled merge plans reserve project admission before GitHub runs, through the
    /// later observation that confirms an ambiguous attempt or durably admits the merged row.
    pub(crate) landing_merges:
        HashMap<crate::prstate::PrCoord, crate::automerge::LandingMergeState>,
    /// The path of the WORKFLOW.md this orchestrator loads and watches (the HTTP config endpoint
    /// reads and rewrites it; the watcher then hot-reloads).
    pub workflow_path: String,
    /// Injectable clock (Go `now func() time.Time`), defaulted to [`Utc::now`]. The whole control
    /// loop reads time through this so tests can pin it. Boxed (not a bare `fn` pointer) to match
    /// Go's closure-capable `func() time.Time`: later tickets' tests inject a *fixed captured*
    /// instant (`o.now = Box::new(move || fixed)`), which a non-capturing `fn` pointer could not
    /// represent. `Send + Sync` so the owning control task (O7) stays `Send`.
    pub now: Box<dyn Fn() -> DateTime<Utc> + Send + Sync>,

    /// The worker-spawn TEST seam (Go's injectable `spawn func(...)`). `None` = production: dispatch
    /// launches the real worker via [`spawn_worker`](Orchestrator::spawn_worker) (a tokio task driving
    /// `run_agent_attempt`, forwarding its per-turn events + exit back onto the control channel). O5's
    /// retry/recovery tests + O7's loop/stop tests inject a recorder here (`Some(..)`), exactly as the
    /// Go tests set `o.spawn` — the seam can't be a closure over `&self` (the real spawn needs
    /// `o.eff`/`o.events`/`o.wg`), so the production default is `None` rather than a self-capturing
    /// closure. [`dispatch_issue`](Orchestrator::dispatch_issue) hands the just-built running entry to
    /// the injected seam, or to the real spawn when none is set.
    pub(crate) spawn: Option<SpawnFn>,

    /// The live config + built deps the loop schedules against; `None` until `Run`/reload builds it
    /// (O7). Mirrors Go `eff *effective` (nil until the first `reloadFromDisk`). Rebuilt and swapped
    /// atomically on reload — the swap is the control task's, so no lock is needed.
    pub eff: Option<Effective>,

    /// The agent-capabilities registry loaded from `~/.rhapsody/capabilities.yaml` at daemon startup
    /// (BO-12). `None` when the daemon runs without a durable on-disk home (tests / storage disabled) or
    /// when the file fails to load — in which case capability rendering is a no-op, never a hard failure.
    /// [`dispatch_issue`](Orchestrator::dispatch_issue) renders the per-run capability section through it.
    pub capabilities_registry: Option<Vec<rhapsody_config::capabilities::CapabilityDef>>,

    /// The Rhapsody Teams config loaded from `~/.rhapsody/teams.yaml` at daemon startup (STUDIO-639,
    /// design record `~/.rhapsody/docs/STUDIO-572-rhapsody-teams.md`). `None` when the daemon runs
    /// without a durable on-disk home to anchor the file to (tests / storage disabled); otherwise the
    /// loaded config, which is [`Teams::disabled`](rhapsody_config::teams::Teams::disabled) when the
    /// file is absent (the shipped state, §2.1), malformed, or invalid.
    ///
    /// **Nothing reads this yet.** T1 carries the toggle and the roster inert; routing (T3a), triage
    /// (T3b) and memory (T4) are the slices that consume it. Any future consumer must gate on
    /// `.enabled` — `Some(..)` only means a file location existed, not that Teams is on.
    pub teams: Option<rhapsody_config::teams::Teams>,

    /// The Rhapsody Teams PROFILES directory (`<runtime home>/teams/profiles/`, STUDIO-642),
    /// resolved at daemon startup beside [`teams`](Orchestrator::teams). `None` when the daemon runs
    /// without a durable on-disk home — the same condition that leaves `teams` `None`, so in
    /// production the two are set together.
    ///
    /// Read-only and never created: an absent directory simply means every profile resolves to its
    /// built-in (§4). `dispatch_issue` resolves the routed identity's profile through it (T3a); a
    /// failure logs and drops the section rather than failing the run.
    pub teams_profiles_dir: Option<std::path::PathBuf>,

    /// The path `teams.yaml` was loaded from (STUDIO-1976), or `None` when the daemon runs without
    /// an on-disk runtime home. [`start_watch_teams`](Orchestrator::start_watch_teams) polls this
    /// file's mtime and folds a validated change's ROUTING fields into
    /// [`teams`](Orchestrator::teams) at the next control tick — the live model/provider switch,
    /// with no restart.
    pub teams_config_path: Option<std::path::PathBuf>,

    /// The daemon's off-loop observer of a teams ROUTING reload (STUDIO-1976), mirroring
    /// [`provider_reload`](Orchestrator::provider_reload). Installed by the composition root so a
    /// boot-captured off-loop consumer (the triage task's one-shot manager turn) can see the same
    /// routing the control task just applied. `None` for tests and any embedding with no off-loop
    /// Teams consumer, which keeps the path byte-identical.
    pub teams_routing_sink: Option<Arc<dyn crate::teamsreload::TeamsRoutingSink>>,

    /// The Rhapsody Teams **local** memory bank the dispatch path recalls from (STUDIO-645, T4;
    /// design record §5.2). `None` whenever there is nothing to recall: Teams off, no on-disk
    /// runtime home, or `memory.backend` set to anything other than `local`.
    ///
    /// **The concrete [`LocalBank`](rhapsody_config::memory::LocalBank), deliberately never a
    /// `dyn MemoryBackend`.** `dispatch_issue` runs inline on the single control task and is `fn`,
    /// not `async fn`; the trait is async precisely because T8's `hindsight` backend does network
    /// I/O. Holding the concrete local type here makes "zero network I/O on the dispatch path" a
    /// property a reviewer can clear by reading one type name — a remote backend is not merely
    /// forbidden here, it is unrepresentable. When T8 lands, its recall is prefetched off the
    /// dispatch path and hands the SAME plain-data `Fact` slice to the same renderer.
    pub teams_bank: Option<Arc<rhapsody_config::memory::LocalBank>>,

    /// The Rhapsody Teams **prefetched** memory the dispatch path reads when the bank is remote
    /// (STUDIO-660, T8; design record §5, §5.4). `Some` only for `memory.backend: hindsight` with
    /// a roster; `None` for `local`, `none`, and Teams off — so those configurations reach exactly
    /// the code they reached before this field existed.
    ///
    /// It is [`teams_bank`](Orchestrator::teams_bank)'s counterpart, not its replacement, and the
    /// two are mutually exclusive by construction at the composition root: `local` gets a bank and
    /// no cache, `hindsight` gets a cache and no bank. The rule that forces the split is the same
    /// one `teams_bank`'s doc states — the control task may not await — and the cache is how a
    /// remote bank obeys it. All of its network I/O happened earlier, on
    /// [`crate::teamsprefetch`]'s own task; what dispatch does here is
    /// [`PrefetchCache::try_get`](crate::teamsprefetch::PrefetchCache::try_get), a **non-blocking**
    /// map read that cannot wait, cannot fail and does no I/O. A miss, a stale entry or a
    /// contended lock all render no memory section, which is byte-for-byte `backend: none`.
    pub teams_prefetch: Option<Arc<crate::teamsprefetch::PrefetchCache>>,

    /// The seam between this task and the off-loop **triage** task (STUDIO-669; design record
    /// `~/.rhapsody/docs/STUDIO-668-multi-team.md` §A.3.2, §A.3.4): the selection gate kicks a
    /// triage cycle through it, and the router reads its pending-assignment map when a label write
    /// has failed.
    ///
    /// **`Some` exactly when a triage task was spawned**, which is what makes §A.3.1's hold safe:
    /// [`teams_awaiting_assignment`](Orchestrator::teams_awaiting_assignment) answers `false`
    /// without a handle, so no boot can hold work for a manager that does not exist.
    pub teams_triage: Option<Arc<crate::triage::TriageHandle>>,

    /// The `gh` seams the console's merge action drives (STUDIO-767). Built by the daemon when
    /// Teams is on, and snapshotted onto [`crate::ControlHandle`] — never used from the control
    /// task, which makes no network call. `None` ⇒ no merge path exists at all, and the endpoint
    /// answers `teams_disabled`.
    pub merge_deps: Option<std::sync::Arc<crate::runmerge::MergeDeps>>,
    /// The `gh` seams the console's Diff tab reads through (STUDIO-749), snapshotted onto
    /// [`crate::ControlHandle`] by [`Orchestrator::control`].
    ///
    /// **Not gated on Teams**, unlike [`Self::merge_deps`] beside it, and the contrast is the
    /// point. Teams gates Rhapsody-additive WRITE surfaces — a merge needs a manager to act as and
    /// a room to report in. A diff read writes nothing, decides nothing and reports nowhere; it
    /// answers a question about a run this daemon already serves the transcript of, from a
    /// coordinate it derived itself. Gating it would make the console's Diff tab dependency-named
    /// on a daemon that can perfectly well answer it.
    pub diff_deps: Option<std::sync::Arc<crate::rundiff::DiffDeps>>,
    /// The host's own off-loop `gh` reads behind the manager run's `manager_pr`,
    /// `manager_pr_activity` and `manager_pr_commits` (STUDIO-1014; design record
    /// `manager-agent-design.md` §4.4). Snapshotted onto the [`ControlHandle`] exactly as
    /// [`Self::diff_deps`] is, and for the same reason: every call BLOCKS on `gh`, so it runs on
    /// the HTTP request's own task, takes no claim and needs no control round-trip. Not gated on
    /// Teams — a read writes nothing and decides nothing.
    pub manager_gh_deps: Option<std::sync::Arc<dyn crate::ghsummons::ManagerGhSource>>,
    /// The off-loop `gh` seam the daemon-mediated handoff asks whether a run's branch has an OPEN
    /// pull request before it parks the ticket in review (STUDIO-1497). Snapshotted onto the
    /// [`ControlHandle`](crate::ControlHandle) exactly as [`Self::diff_deps`] is, and for the same
    /// reason: the lookup BLOCKS on `gh`, so it runs on the HTTP request's own task, and the
    /// control task stays network-free. `None` ⇒ the handoff cannot ask, so it treats the answer as
    /// UNKNOWN and parks exactly as a daemon built before this ticket — the fail-open direction that
    /// keeps an installation without GitHub byte-identical.
    ///
    /// Not gated on Teams, for [`Self::diff_deps`]'s reason: the decision it feeds writes nothing
    /// beyond the daemon's own local advisory, and a ticket with no pull request is exactly the
    /// stall the ticket exists to close whatever Teams is configured to do.
    pub pr_source: Option<std::sync::Arc<dyn crate::ghsummons::OpenPrSource>>,
    /// The Rhapsody Teams **room** the dispatch path catches up from (STUDIO-650, T5; design
    /// record §0.5, §0.11.4). `None` whenever there is no room to read: Teams off, or no on-disk
    /// runtime home to anchor `~/.rhapsody/teams/room/` to.
    ///
    /// **The concrete [`LocalRoom`](rhapsody_config::room::LocalRoom)**, for
    /// [`teams_bank`](Orchestrator::teams_bank)'s reason and one more: `RoomLog` is already sync,
    /// so it could not `.await` even as a trait object, and holding the local type additionally
    /// says which backend this is. A relay backend (§0.10's deferred Nostr leg) is unrepresentable
    /// here, which is how "zero network I/O on the dispatch path" stays checkable from a type name.
    pub teams_room: Option<Arc<rhapsody_config::room::LocalRoom>>,

    /// Where each identity's room watermark lives (STUDIO-650, T5; §0.11.4: the identity's own
    /// state, `<banks>/<bank-id>/cursor`, never the parity store). `None` on exactly the same
    /// conditions as [`teams_room`](Orchestrator::teams_room), and set with it.
    ///
    /// Read at turn-1 composition and written back ONLY after a catch-up that actually returned
    /// messages — so a room that is absent or quiet writes nothing and creates nothing.
    pub teams_cursors: Option<Arc<rhapsody_config::room::Cursors>>,

    /// Ticket identifier → its state, as last seen by the poller **in memory** (STUDIO-645, T4).
    /// Refreshed each tick from the candidate fetch, before dispatch, so a recall rendered during
    /// that tick re-grounds against what the daemon already knows.
    ///
    /// This map is the WHOLE of §5.2's re-grounding, by design: §0.11.3 corrected the original
    /// "free map lookup" pricing — a ticket now Done is never in the candidate fetch (active ∪
    /// review only), so it simply is not here and the fact renders flagged `(state not
    /// re-verified)`. The network fallback that would resolve it is deferred to an off-loop
    /// improvement; a tracker call at dispatch is exactly the head-of-line stall the design review
    /// forbade.
    pub issue_states: HashMap<String, String>,

    /// Per-identity load, as last seen by the poller **in memory** (STUDIO-659, T7; §0.11.1's
    /// load = open tickets carrying `rhapsody:@x`). Refreshed each tick from the candidate fetch by
    /// [`record_quorum_state`](Orchestrator::record_quorum_state), and read by the review quorum's
    /// reviewer selection so a handoff never costs a tracker round-trip on the control task.
    ///
    /// Empty and never written when the quorum is off, which is the whole of "zero behaviour change
    /// with `quorum.enabled: false`" on the control-loop side.
    pub(crate) quorum_load: HashMap<String, i64>,

    /// Tracker issue id → what the last candidate sweep learned about it for quorum purposes: its
    /// open linked PR and whether it already carries the `rhapsody:quorum-requested` marker
    /// (STUDIO-659, T7). Refreshed and gated exactly like
    /// [`quorum_load`](Orchestrator::quorum_load).
    pub(crate) quorum_facts: HashMap<String, crate::quorum::QuorumFacts>,

    /// The off-loop review-quorum task's inbox (STUDIO-659, T7). `None` whenever the quorum is off
    /// or no task was spawned, in which case a handoff sends nothing — the fan-out is
    /// unrepresentable rather than merely skipped.
    ///
    /// Cloned into every [`ControlHandle`](crate::stop::ControlHandle), which is what actually
    /// sends: the request is built ON the loop (`plan_quorum`) but only dispatched AFTER the
    /// off-loop review-state move succeeds, so a handoff whose Linear write failed never fans out.
    pub(crate) quorum_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::quorum::QuorumRequest>>,

    /// The off-loop ticketless review INTRODUCTION task's inbox (STUDIO-720, slice 6). `None`
    /// whenever the ticketless path is off or no task was spawned, in which case a handoff
    /// introduces nothing — unrepresentable rather than merely skipped, which for this channel is a
    /// security property and not an optimisation: a request on it names the repository a
    /// `bypassPermissions` agent will check out (design §14.1 F-SEC).
    ///
    /// Cloned into every [`ControlHandle`](crate::stop::ControlHandle), which sends it after the
    /// review-state move succeeds — a handoff Linear refused has not happened, so it introduces
    /// nothing, exactly as it fans nothing out.
    pub(crate) review_intro_tx:
        Option<tokio::sync::mpsc::UnboundedSender<crate::reviewintro::ReviewIntroRequest>>,

    /// When each ticket was last considered by the ticketless ADOPTION sweep (STUDIO-838), so the
    /// same ticket is not resolved to a pull request on every poll tick. Loop-confined, and swept
    /// of anything older than
    /// [`REVIEW_ADOPT_PROBE_INTERVAL`](crate::reviewadopt::REVIEW_ADOPT_PROBE_INTERVAL) on every
    /// sweep — an entry that old paces nothing — so it holds the review column as it stands rather
    /// than every ticket this daemon has ever seen parked.
    pub(crate) review_adopt_probed: std::collections::HashMap<String, std::time::Instant>,

    /// The off-loop ticketless review NOTIFICATION task's inbox (STUDIO-723, slice 9). `None`
    /// whenever the ticketless path is off or no task was spawned, in which case a review's exit
    /// posts nothing — so a Teams-off daemon and one on the ticket fan-out cannot comment on a pull
    /// request even by mistake.
    ///
    /// Unlike [`Self::review_intro_tx`] this one is never cloned onto a
    /// [`ControlHandle`](crate::stop::ControlHandle): its only sender is
    /// [`Orchestrator::on_review_exit`], which runs ON the control task, so the handle has no
    /// business holding a second way to post a comment as the daemon.
    pub(crate) review_notify_tx:
        Option<tokio::sync::mpsc::UnboundedSender<crate::reviewnotify::ReviewCompletion>>,

    /// The **off-loop** Teams memory runtime (STUDIO-645, T4): the loaded config, the constructed
    /// backend, and the live run → identity binding a `teams_retain` is stamped from. Shared by
    /// `Arc` with the daemon's HTTP layer.
    ///
    /// This is the fourth sanctioned off-loop seam (see `crates/orchestrator/CLAUDE.md`), and it
    /// exists because §5.1 requires a retain to be "best-effort, never fatal, **never blocking the
    /// control task**". The control task's only interaction with it is two `HashMap` operations —
    /// [`bind_run`](crate::teamsmemory::TeamsMemory::bind_run) at dispatch and
    /// [`release_run`](crate::teamsmemory::TeamsMemory::release_run) at run exit — with no I/O and
    /// no lock held across an `.await`. `None` when the daemon has no Teams runtime at all.
    pub teams_memory: Option<Arc<crate::teamsmemory::TeamsMemory>>,

    /// Live workers, keyed by opaque issue id.
    pub running: HashMap<String, RunningEntry>,
    /// Issue ids currently claimed (dispatched or in a claim election), a set.
    pub claimed: HashSet<String>,
    /// Author runs stopped at the token ceiling, independent of the PR review watch set.
    pub(crate) token_ceiling_holds: HashMap<String, crate::agentupdate::TokenCeilingHold>,
    /// Claims created by rejected-login exits, so removing the human label by hand does not
    /// make resume-hold refuse them. Loop-confined; retired on resume or a new dispatch.
    pub(crate) auth_hold_claims: HashSet<String>,
    /// Scheduled retries, keyed by opaque issue id (or identifier for boot-recovered entries).
    pub retry_attempts: HashMap<String, RetryEntry>,
    /// How many candidates the last selection pass **withheld** for each teammate because that
    /// teammate was at their `max_concurrent` (STUDIO-802; design record
    /// `~/.rhapsody/docs/per-role-concurrency-design.md` §4.5). Derived per tick — cleared at the
    /// top of every tick's dispatch and refilled by the pass, so it is never older than the tick
    /// reading it even when the candidate fetch fails. There is no durable queue and no stable
    /// queue position (D4): a teammate who frees up simply stops appearing here on the next tick.
    ///
    /// Keyed by identity from the outset because that is its final shape: the console renders a
    /// per-teammate count, so a scalar would have to be widened again a ticket later. Empty
    /// whenever Teams is off, which is what lets a later re-arm keep costing a Teams-off daemon
    /// nothing (D5).
    ///
    /// Loop-confined, like every other scheduling map here: the ladder takes `&self` and returns
    /// this tally, and the `&mut self` caller stores it.
    pub(crate) held_for_capacity: HashMap<String, i64>,
    /// The `rhapsody:human` hold ledger (STUDIO-949): the once-per-ticket log dedupe and the
    /// CURRENT hold set the console reads off `/api/v1/state`.
    ///
    /// Shared behind an [`Arc`] rather than loop-confined because the selection pass that discovers
    /// the holds takes `&self` by design; the control task assembles the snapshot from the same cell.
    /// Unlike [`held_for_capacity`](Orchestrator::held_for_capacity) the announced set must SURVIVE
    /// a pass, so the ledger is not simply overwritten by the caller. See
    /// [`HumanHoldLedger`](crate::dispatch::HumanHoldLedger) and the seam list in
    /// `crates/orchestrator/CLAUDE.md`.
    pub(crate) human_holds: Arc<crate::dispatch::HumanHoldLedger>,
    /// The per-provider daily budget ledger (STUDIO-957): the CURRENT refused set the console reads
    /// off `/api/v1/state`, the once-per-subject log dedupe, and a short-lived spend cache. Behind an
    /// [`Arc`] for [`human_holds`](Orchestrator::human_holds)'s reason — the gates take `&self` and
    /// the control task assembles the snapshot from the same cell. Rhapsody-only.
    pub(crate) budget_ledger: crate::budget::SharedBudgetLedger,
    /// The runaway-loop breaker's off-loop inbox (STUDIO-1026). `None` whenever no task was spawned,
    /// in which case a crossing is still detected and persisted but nobody is notified — the same
    /// stance [`Self::review_notify_tx`] takes. Its only sender is
    /// [`crate::breaker::Orchestrator::reconcile_breaker`] (and the escalation notify), both on the
    /// control task.
    pub(crate) breaker_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::breaker::BreakerPlan>>,
    /// The one-way notification task's off-loop inbox (STUDIO-1504). `None` whenever no task was
    /// spawned, in which case a trigger still reserves its dedup marker but nothing is delivered —
    /// the same stance [`Self::breaker_tx`] takes. Its only sender is
    /// [`crate::notify::Orchestrator::request_notify`], on the control task.
    pub(crate) notify_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::notify::Notification>>,
    /// The per-process once-per-occurrence dedup for the notification triggers (STUDIO-1504),
    /// keyed `notify:<kind>:<occurrence>`. The durable restart half lives in the store.
    ///
    /// A `Mutex` because the `rhapsody:human` trigger reaches it from `&self` (the selection pass
    /// is `&self` by design, as [`crate::dispatch::HumanHoldLedger`] is). It is taken for one set
    /// operation and never held across an `.await`, and — unlike that ledger — it is touched ONLY
    /// by the control task, so it is not a cross-task seam.
    pub(crate) notify_sent: std::sync::Mutex<HashSet<String>>,
    /// Escalation notify dedupe (STUDIO-1026), keyed `pr@head`. Loop-confined; a restart re-notifies
    /// at worst once, which the module docs state.
    pub(crate) escalation_notified: HashSet<String>,
    /// Pending desktop notifications (STUDIO-1026), shared `Arc` with the off-loop breaker task's
    /// macOS channel. The control task's snapshot reads it on `/api/v1/state`.
    pub(crate) notifications: Arc<crate::breaker::NotificationsState>,
    /// Issue ids whose work has completed this process lifetime, a set.
    pub completed: HashSet<String>,
    /// Graphite-mode stacking facts carried from the auto-promote pass to the next tick's dispatch
    /// (written by `promote_unblocked`, consumed by `dispatch_issue`, both on the control task).
    /// INF-318 / INF-418.
    pub pending_stack: HashMap<String, StackHint>,
    /// Review-run coordinates carried from [`Orchestrator::dispatch_review`] to the
    /// `dispatch_issue` it makes (written and consumed on the control task, exactly as
    /// `pending_stack` is). The worker spawn happens inside `dispatch_issue`, so the pinned head has
    /// to be in place before the call rather than stamped on afterwards. STUDIO-715.
    pub(crate) pending_review: crate::review::PendingReviews,
    /// Manager-run coordinates carried from [`Orchestrator::dispatch_manager`] to the
    /// `dispatch_issue` it makes (written and consumed on the control task, exactly as
    /// `pending_review` is). STUDIO-1049.
    pub(crate) pending_manager: crate::managerrun::PendingManagers,
    /// Control-owned attempt cursor and provenance. Infrastructure failures advance this cursor;
    /// a malformed decision keeps its selected entry. A new intervention resets it.
    pub(crate) manager_attempts: HashMap<String, crate::managerrun::ManagerAttempt>,
    /// The §4.7 startup self-test's recorded verdict (STUDIO-1049), behind a lock because the boot
    /// gate (off the control task) writes it and [`Orchestrator::manager_launch_permitted`] reads it.
    /// A version change invalidates it; see [`crate::managerselftest::ManagerSelfTestState`].
    pub(crate) manager_selftest: std::sync::Arc<crate::managerselftest::ManagerSelfTestState>,
    /// T4: Docker work runs off-loop; control only binds/releases live manager run ids.
    pub investigate: Option<Arc<crate::investigate::Investigations>>,
    /// The off-loop manager APPLIER's inbox (STUDIO-1016, design §7.6): the control task hands it
    /// [`ManagerApplyRequest`](crate::managerapply::ManagerApplyRequest)s and folds the results back
    /// in through [`Orchestrator::handle_manager_effect`]. `None` in tests and whenever the manager
    /// never applies (the composition root installs the real task). A missing applier means effects
    /// are retried on recovery rather than applied inline on the control task.
    pub manager_apply: Option<std::sync::Arc<dyn crate::managerapply::ManagerApplySink>>,
    /// T2: owned off-loop lead dependencies; bookkeeping below remains control-confined.
    pub lead_runtime: Option<Arc<crate::leadexec::LeadRuntime>>,
    pub lead_reports: Option<Arc<crate::leadreport::LeadReports>>,
    pub lead_report_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    pub(crate) lead_pending: HashSet<i64>,
    pub(crate) lead_cursor: i64,
    /// Round-robin cursor for bounded state reads of parked tickets, including excluded states.
    pub(crate) parked_state_cursor: usize,
    /// Consecutive failed/inconclusive scoped reads and their next allowed attempt, by ticket.
    pub(crate) parked_state_retries: HashMap<String, (i64, tokio::time::Instant)>,
    pub(crate) lead_cases:
        HashMap<String, (crate::leadexec::LeadCase, crate::managerrun::ManagerRun)>,
    /// Intervention ids already handed to the off-loop applier THIS PROCESS, so a `validated` or
    /// `applying` row is not re-submitted on every tick while its effects are in flight. A restart
    /// starts empty, which is exactly how recovery re-submits after a crash. Control-task-confined.
    pub(crate) manager_apply_submitted: std::collections::HashSet<String>,
    /// How many review ROUNDS each watched pull request has been given this daemon lifetime — the
    /// force-push churn floor (STUDIO-721; design §14.2). Written and read only by the watcher's
    /// loop-side handler, and dropped when the pull request leaves the watch set.
    pub(crate) review_rounds: crate::reviewwatch::ReviewRounds,
    /// Failed launches/read attempts, separate from verdict round accounting (STUDIO-1129).
    pub(crate) review_attempts:
        HashMap<rhapsody_store::ReviewWatchKey, crate::reviewwatch::FailedReviewAttempt>,
    /// AUTHOR rounds each watched pull request has dispatched but that no reviewer has answered yet
    /// (STUDIO-1004), keyed by [`churn_key`](crate::reviewwatch::churn_key) exactly as
    /// [`review_rounds`](Orchestrator::review_rounds) is and dropped with it when the pull request
    /// leaves the watch set.
    ///
    /// Each entry is the SET of heads the pull request STOOD AT when that author round was recorded,
    /// so [`Orchestrator::settle_author_round`] can charge the round only once a reviewer's verdict
    /// lands at a head outside that set — an author dispatch no reviewer ever read must not advance
    /// the adjudication counter. The set, not one head, because the rows of a round are dispatched at
    /// different times under review concurrency and disagree about their requested head for a whole
    /// queue wait. In memory only: it records dispatches that have not been charged, and a restart
    /// losing one can only DELAY a charge, never invent one.
    pub(crate) author_rounds_pending: crate::reviewwatch::PendingAuthorRounds,
    /// What the watcher has already ANNOUNCED about each watched pull request's auto-merge plan,
    /// keyed by [`churn_key`](crate::reviewwatch::churn_key) exactly as
    /// [`review_rounds`](Orchestrator::review_rounds) is, and dropped with it when the pull request
    /// leaves the watch set. Written and read only by the watcher's loop-side handler. STUDIO-881.
    ///
    /// It remembers what was SAID, never what was decided: the plan itself is re-formed from the
    /// watch rows on every tick and this map has no say in it. See
    /// [`AutoMergeLedger`](crate::runautomerge::AutoMergeLedger), which does the same job for the
    /// refusals on the other side of the seam.
    pub(crate) auto_merge_announced: crate::reviewwatch::AnnouncedPlans,
    /// The HEAD at which each watched pull request was last routed back to its author for a
    /// CONFLICT (STUDIO-961), and when, keyed by coordinate. Written by the watcher's loop-side
    /// handler and read by both it and the reconciliation sweep — which uses the instant to keep
    /// its own silence from outliving the transition — and dropped when the pull request leaves the
    /// watch set, exactly as [`auto_merge_announced`](Orchestrator::auto_merge_announced) is.
    ///
    /// The HEAD is the once-per-conflicted-HEAD guard: the conflict persists across every poll
    /// until a push lands, so without it a naive trigger would re-route and re-summons the author
    /// into a loop. The instant is what lets the reconciliation sweep stop reporting the pull
    /// request as needing a human while the author has been handed it — the transition IS the
    /// progress — without that silence outliving the transition: a route-back the author never
    /// answers stops being progress once it is itself stale.
    pub(crate) conflict_routed: HashMap<crate::prstate::PrCoord, crate::reviewwatch::ConflictRoute>,
    /// Head-scoped CI rerun/summons ledger, confined to the control task.
    pub(crate) ci_routed: HashMap<crate::prstate::PrCoord, crate::reviewci::CiState>,
    /// Per-pull-request draft-poke bookkeeping (STUDIO-962), keyed by
    /// [`churn_key`](crate::reviewwatch::churn_key) exactly as the two above are, and dropped with
    /// them when the pull request leaves the watch set. Written and read only by the watcher's
    /// loop-side handler.
    ///
    /// It remembers which HEAD was last poked, how many times the pull request has been poked
    /// (attempts, not distinct heads), and whether a human has already been handed the pull request
    /// — the state that makes the poke once per head consecutively and the escalation once ever,
    /// rather than once per tick.
    pub(crate) draft_pokes: HashMap<String, crate::draftpoke::DraftPokeState>,
    /// Open drafts from the watcher's latest observations, for the local-only held-PR report.
    /// Independent of poke state: a human-held draft must never spend that budget.
    pub(crate) review_observed_drafts: HashSet<crate::prstate::PrCoord>,
    /// Latest observed PR-level holds, keyed like draft_pokes; value dedupes the held-head log.
    pub(crate) review_pr_holds: HashMap<String, String>,
    /// The round each watched pull request was DEFERRED behind a live author run (STUDIO-1025),
    /// keyed by coordinate, holding the run's identifier and the head the branch stood at when the
    /// deferral was recorded. Written and read only by the watcher's loop-side handler, and dropped
    /// when the pull request leaves the watch set.
    ///
    /// It is not what KEEPS the round owed — `handle_review_head_advanced` has already re-armed the
    /// row to `requested`, and that arm is what survives the run — but it is how the deferral and
    /// its resolution are LOGGED (debug on the deferral, info on the arming) and how an operator can
    /// see WHICH run a watched pull request is waiting on. A restart forgets it and can only lose a
    /// log line: the row is re-read, the run is re-read, and the round is re-decided.
    pub(crate) review_deferred_by_author:
        HashMap<crate::prstate::PrCoord, crate::reviewwatch::AuthorDeferral>,
    /// How many CONSECUTIVE watcher sweeps each review row has found nobody eligible to take it
    /// (STUDIO-891), keyed by the same `review:<owner>/<repo>#<n>@<reviewer>` id `running` and
    /// `claimed` use. Written and read only by the watcher's loop-side handler, cleared the moment
    /// a row gets a reviewer, and dropped when the pull request leaves the watch set.
    ///
    /// Separate from [`Orchestrator::review_rounds`] because it counts the opposite thing: that one
    /// bounds how much review a pull request may be GIVEN, this one notices when it is being given
    /// none at all.
    pub(crate) review_unassignable: HashMap<String, usize>,
    /// The ticketless review rounds the watcher deferred for want of a global slot on its most
    /// recent sweep (STUDIO-950), keyed by the same `review:<owner>/<repo>#<n>@<reviewer>` id
    /// `running` and `claimed` use. Written and read only by the watcher's loop-side handler.
    ///
    /// It is refreshed PER PULL REQUEST, not cleared wholesale: processing a pull request's
    /// observation drops the holds for its rounds, and the capacity branch re-records every round
    /// that tick still defers. A pull request the cursor did NOT reach — a sweep visits only
    /// `MAX_PR_STATE_CALLS_PER_TICK` of the watch set per tick — therefore KEEPS the hold it was last
    /// given, because not being re-evaluated is not evidence the hold ended; clearing it wholesale
    /// made a continuously-held round's annotation blink present/absent every tick, which re-logged
    /// the reconciliation sweep's capacity line and half the time its false "nothing has reported it
    /// blocked" one (STUDIO-950 round 10). Only the watcher's own liveness — [`Orchestrator::review_watch_swept`]
    /// aged against the watcher's `CAPACITY_HOLD_TTL` — expires such a hold, so it is retained for
    /// exactly as long as the watcher keeps sweeping, however many rotations that takes. Two paths
    /// return before any clearing and likewise leave the previous records in place:
    /// the watcher not ticketless-enabled, and a store read of the watch set that FAILED. For the
    /// store-read failure that is DELIBERATE — a round that really is held keeps its annotation
    /// instead of paging a human with "nothing has reported it blocked" because the watcher could
    /// not read its own watch set. So an absent entry means "the last sweep that RE-EVALUATED this
    /// round did not defer it", never merely "we did not look"; a future reader must not iterate
    /// this map expecting only the current tick's rows, and `fresh_capacity_hold` reads it by key.
    ///
    /// It exists so the reconciliation sweep can name a DELIBERATE capacity hold — a wait the
    /// operator can see in `reviewwatch`'s own log — as the cause, instead of reporting an
    /// unexplained stall (the second instance of the STUDIO-923 class). It ANNOTATES the sweep's
    /// report; it never suppresses it, because a row held for capacity is still a pull request whose
    /// board state and activity disagree — the signal this sweep exists to raise.
    pub(crate) review_capacity_held: crate::reviewwatch::CapacityHolds,
    /// When the review watcher last SWEPT (STUDIO-950), stamped once at the top of every
    /// [`Orchestrator::handle_review_sweep_slots`] call. The reconciliation sweep ages THIS against
    /// `CAPACITY_HOLD_TTL` — not each hold's own `recorded` — to decide whether a capacity hold is
    /// still being refreshed.
    ///
    /// It has to be the watcher's own clock, not the hold's. The watcher's cursor visits only
    /// `MAX_PR_STATE_CALLS_PER_TICK` pull requests per tick, so on a watch set larger than that a
    /// continuously-held round is re-evaluated once per ROTATION, not once per tick. Ageing the
    /// individual hold against a one-tick TTL expired a hold a healthy watcher was still carrying,
    /// blinking its annotation off and re-emitting the false "nothing has reported it blocked" page
    /// this ticket exists to stop. A hold's own `recorded` is retained only as the fallback for a
    /// hold that predates any sweep — a state only this module's fixtures can reach.
    ///
    /// A stamp that has itself aged past `CAPACITY_HOLD_TTL` means the watcher STOPPED, so the first
    /// sweep after it returns also DROPS every hold the gap left behind rather than re-dating them:
    /// freshness only filters a hold on read, and re-stamping liveness would resurrect a round
    /// nothing had re-observed since before the outage (STUDIO-950 round 12).
    pub(crate) review_watch_swept: Option<DateTime<Utc>>,
    /// The pull requests whose `gh` lookups have FAILED for a CONSECUTIVE run of ATTEMPTS, counted
    /// (STUDIO-950 rounds 14–15). Keyed by COORDINATE, not by review id: one lookup answers for
    /// every reviewer row of a pull request, so a failure there makes every one of its holds
    /// unconfirmable.
    ///
    /// It exists because [`Orchestrator::review_watch_swept`] alone cannot distinguish a healthy
    /// round the rotating cursor has not reached from one whose pull request GitHub has stopped
    /// answering for. The watcher stamps its global liveness on every tick that answers ANYTHING, so
    /// one answering sibling keeps a stale hold fresh indefinitely — the stale-holder-count defect
    /// this map closes. A failure increments the coordinate's counter, a success removes it, and
    /// [`Orchestrator::fresh_capacity_hold`](crate::reviewreconcile) drops a hold whose counter has
    /// reached [`UNREADABLE_ATTEMPTS_TO_DROP_HOLD`](crate::reviewwatch::UNREADABLE_ATTEMPTS_TO_DROP_HOLD).
    ///
    /// It is a COUNT of consecutive failed attempts and deliberately NOT a wall-clock deadline
    /// (STUDIO-950 round 15). The quantity being bounded is how long until the rotating cursor next
    /// REACHES this pull request, which is a ROTATION of `ceil(watch_set / MAX_PR_STATE_CALLS_PER_TICK)`
    /// ticks — not the one-tick `CAPACITY_HOLD_TTL`. Any constant sized against the tick is shorter
    /// than a rotation on a large watch set, so one transient `gh` failure would blink a live
    /// annotation off for one sweep and re-emit the false page this ticket exists to stop. Counting
    /// ATTEMPTS makes the bound rotation-independent by construction: the counter only moves on a
    /// tick that actually ASKED this coordinate. The grace of one attempt keeps a single transient
    /// rate-limit from blinking a live annotation off and on; a second consecutive failure — two
    /// ticks on which GitHub would not answer — is enough to stop naming the hold.
    pub(crate) review_watch_unreadable: HashMap<crate::prstate::PrCoord, u32>,
    /// The head SHA the review watcher most recently OBSERVED for each open pull request
    /// (STUDIO-1005), keyed by coordinate. Written by the watcher's loop-side handler
    /// ([`Orchestrator::handle_review_sweep_slots`]) from the head its own `gh` lookup already
    /// returned, and read by the reconciliation sweep to tell whether an escalation's recorded head
    /// is still the branch's current head.
    ///
    /// **This is the whole point of the ticket.** An adjudication's `reason` is written once and
    /// never revalidated; before this map existed, nothing local knew the head had moved, so the
    /// operator-facing report repeated the escalation's present-tense findings as current fact long
    /// after an author had pushed past them. Comparing a stored string is not a network call, which
    /// is what keeps the sweep local-only — the head here is a by-product of a lookup the watcher had
    /// already made.
    ///
    /// In-memory rather than durable on purpose: this is a derived freshness signal, not a decision.
    /// A restart empties it, and the watcher refills it as its rotating cursor reaches the
    /// coordinate — at most `MAX_PR_STATE_CALLS_PER_TICK` coordinates a tick, so within
    /// `ceil(N / MAX_PR_STATE_CALLS_PER_TICK)` ticks (one `polling.pr_state_interval_ms`, 15s by
    /// default) on a watch set of N. Until then the entry is absent, and an absent entry renders
    /// exactly as before this ticket — never a false claim that a current escalation is stale. The
    /// escalation itself, and the head it was computed at, are durable in `rhapsody_review_bound`.
    /// STUDIO-988 extends the stored value with whether the pull request was observed OPEN, so the
    /// same memo answers both STUDIO-1005's escalation-supersede comparison (by `.head`) and
    /// prepared-review completion revalidation (by `.open` + `.head`).
    pub(crate) review_observed_head:
        HashMap<crate::prstate::PrCoord, crate::prepare::ReviewHeadObservation>,
    pub(crate) review_surfaces:
        HashMap<crate::prstate::PrCoord, (String, crate::ghsummons::ReviewSurface)>,
    /// The evidence ledger's per-pull-request last-seen fingerprint and revision (STUDIO-1009;
    /// design record `manager-agent-design.md` §5.2). Written and read ONLY on the control task,
    /// beside `review_rounds`. The revision half is durable (`rhapsody_review_bound.evidence_rev`);
    /// the fingerprint half is in-memory, so a restart re-baselines it on the first observation
    /// (which does not increment) while the revision itself survives.
    pub(crate) review_evidence: HashMap<crate::prstate::PrCoord, (String, i64)>,
    /// What the reconciliation sweep is currently REPORTING: one entry per pull request whose board
    /// state and activity disagree (STUDIO-898). Recomputed from scratch each sweep — it is a
    /// derived view of the watch set and the `runs` ledger, never an accumulator — and read by
    /// `project_statuses` and `build_snapshot` to surface it.
    pub(crate) review_divergence: Vec<crate::reviewreconcile::Divergence>,
    /// How many CONSECUTIVE sweeps each reported pull request has been diverged, keyed by
    /// `owner/repo#number` (STUDIO-898). Only the log rate-limit reads it: the crossing sweep and
    /// the recovery say so loudly, and the steady state repeats at
    /// [`RECONCILE_LOG_EVERY`](crate::reviewreconcile::RECONCILE_LOG_EVERY) instead of every tick.
    ///
    /// Separate from [`Orchestrator::review_divergence`] because it must SURVIVE a sweep that
    /// reports the same pull request again; the vector above is replaced wholesale.
    pub(crate) review_divergent: HashMap<String, usize>,
    /// The current disk-pressure hold reason, or `None` when dispatch is not held (STUDIO-1993).
    /// Recomputed at the top of every `on_tick` — BEFORE the snapshot is published — and read by
    /// [`Orchestrator::scratch_human_feed`] so the plain reason reaches the reconciliation surface
    /// (`/api/v1/state`'s `review_divergence`) rather than only the log. Loop-confined.
    pub(crate) scratch_hold: Option<String>,
    /// Read-only handle onto the off-loop auto-merge half's own report of what it has already SAID
    /// about a pull request ([`crate::runautomerge::AutoMergeLedger`], STUDIO-874) — the control
    /// task never writes it. Shared for one reason (STUDIO-923):
    /// [`Orchestrator::reconcile_review_divergence`] independently reports an approved-and-open
    /// pull request as diverged, and when auto-merge has been declining that SAME pull request the
    /// whole time, its report should name the reason instead of claiming nothing has said anything.
    /// `None` whenever the off-loop half was never built — the review watcher did not spawn — and
    /// the sweep then falls back to its unenriched wording; see `runautomerge`'s module doc for why
    /// a refusal is otherwise never surfaced outside the log.
    ///
    /// `pub`, like [`Orchestrator::merge_deps`]/[`Orchestrator::diff_deps`] beside it: the daemon's
    /// composition root (`rhapsodyd::run`) sets it before `o.run()` moves the orchestrator into the
    /// control task, the same inject-before-`run()` pattern that crate's `CLAUDE.md` documents.
    pub automerge_ledger: Option<Arc<crate::runautomerge::AutoMergeLedger>>,
    /// Shared with the review watcher's off-loop adjudication half (STUDIO-956): the control task
    /// READS what the manager decided about a pull request that reached its round threshold, and the
    /// watcher's task WRITES it after the turn. `None` whenever the threshold is unset or the
    /// watcher never spawned, in which case no adjudication is ever requested.
    ///
    /// `pub` for [`Orchestrator::automerge_ledger`]'s reason: the composition root sets it before
    /// `o.run()` moves the orchestrator into the control task.
    pub adjudication_ledger: Option<Arc<crate::reviewadjudicate::AdjudicationLedger>>,
    /// Pull-request coordinates a console merge is currently attempting, and since when
    /// (STUDIO-767; design §3/G4's single-flight). Keyed by `owner/repo:branch` rather than by run
    /// id, because two runs of one ticket share a branch and therefore share the pull request a
    /// second click would merge twice. Written and read only by
    /// [`Orchestrator::plan_run_merge`]/[`settle_run_merge`](Orchestrator::settle_run_merge), both
    /// on the control task, which is what makes the check-then-claim atomic.
    pub(crate) merge_inflight: HashMap<String, std::time::Instant>,
    /// Aggregate token + runtime accounting.
    pub totals: Totals,

    /// Per-process daemon identity embedded in pool-mode claim markers (`daemon=<viewerID>/<uuid>`,
    /// alongside the API-key viewer id). It is the audit/identity token in a claim comment; the
    /// claim election ([`crate::claim`]) decides the winner by the immutable comment `createdAt` and
    /// tie-breaks on comment id, so `daemon_id` is NOT load-bearing for election correctness. O1's
    /// constructor deferred it (the claim election is its sole consumer); O2 introduces it. Mirrors
    /// Go `daemonID`. INF-477.
    pub daemon_id: String,

    /// The durable history + recovery store (NEVER an absent handle: defaulted to [`store::Noop`] in
    /// [`Orchestrator::new`] and replaced with a real store by [`Orchestrator::set_store`] / the Run
    /// bootstrap), so every store call site is guard-free. O2 is its first consumer — the
    /// summons-suppression read (`last_run_started_at`) queries `issue_history`; the write-side run
    /// lifecycle lands in O4. Held behind [`Arc`] so the future off-loop HTTP read path (P6) can
    /// share it. Mirrors Go `pstore` (Go additionally guards it with `storeMu` for those off-loop
    /// reads, which arrive in P6; O2's access is control-task-confined, so it needs no lock).
    pub store: Arc<dyn Store + Send + Sync>,

    /// Account-level tracker plus resolved key backing the read-only Linear surfaces (the Settings
    /// identity endpoint and the add-agent projects picker, INF-224), which the P6 HTTP path serves
    /// OFF the control loop. Unlike the loop-confined scheduling state, these are read concurrently by
    /// HTTP tasks while the reload path ([`Orchestrator::set_reads_target`], O7) swaps them, so they
    /// sit behind an [`RwLock`] (Go `readsMu` guarding `readsTracker`/`readsAPIKey`). Empty until the
    /// first config load — the reads helpers surface [`crate::reads::ReadsError::ConfigNotLoaded`]
    /// until then. Held behind [`Arc`] (F1) so the daemon's off-loop [`crate::ControlHandle`] shares
    /// the SAME live target after the orchestrator moves into the control-loop task — the reload path
    /// still updates the one shared cell, so the HTTP reads reflect hot-reloads.
    pub(crate) reads: Arc<RwLock<crate::reads::ReadsTarget>>,

    /// The async event-writer feed (Phase 4 §3.1): coarse per-event history rows are handed to the
    /// batched writer thread through this bounded channel. A full buffer SHEDS the event (counted in
    /// [`Orchestrator::dropped`]) rather than block the control task — the raw `.jsonl` transcript on
    /// disk stays the lossless record. `None` once [`stop_event_writer`](Orchestrator::stop_event_writer)
    /// drops the sender to close the channel. Mirrors Go `storeEvents` (a buffered `chan storeEventWrite`).
    pub(crate) store_events_tx: Option<SyncSender<crate::persist::StoreEventWrite>>,
    /// The receive end, held until [`start_event_writer`](Orchestrator::start_event_writer) hands it
    /// to the writer thread. Wrapped in a `Mutex` solely so the `Orchestrator` stays `Sync` for the
    /// off-loop HTTP path (a bare [`Receiver`] is `!Sync`); it is taken exactly once, on the control
    /// task. Go keeps no separate handle — its writer goroutine ranges the channel directly.
    pub(crate) store_events_rx: Mutex<Option<Receiver<crate::persist::StoreEventWrite>>>,
    /// The event-writer thread handle, set by [`start_event_writer`](Orchestrator::start_event_writer)
    /// and joined by [`stop_event_writer`](Orchestrator::stop_event_writer). Go coordinates the same
    /// lifecycle with `writerWG` + `writerOnce`.
    pub(crate) writer_handle: Option<JoinHandle<()>>,
    /// Count of history events shed because [`Orchestrator::store_events_tx`] was full when the control
    /// task tried to enqueue them (the enqueue never blocks the loop). Mirrors Go `dropped`.
    pub(crate) dropped: AtomicI64,

    /// Per-run operator-message mailboxes (INF-250), keyed by opaque issue id (one live run per
    /// issue). Created at dispatch ([`dispatch_issue`](Orchestrator::dispatch_issue)) and dropped at
    /// run end ([`persist_end_run`](Orchestrator::persist_end_run)). Go carries the channel as a
    /// `runningEntry` field; a Rust [`mpsc`](tokio::sync::mpsc) split cannot be a `Clone` entry field,
    /// so the mailbox lives here as a side map (see [`crate::message`]). The [`Mutex`] keeps the
    /// `Orchestrator` `Sync` for the off-loop HTTP path (a bare `mpsc::Receiver` is `!Sync`); it is
    /// only touched on the control task. O7's real spawn takes each mailbox's receiver.
    pub(crate) mailboxes: Mutex<HashMap<String, crate::message::Mailbox>>,

    // --- O7: the control loop + its runtime handles (Go `orchestrator.go`'s `events` / `tickTimer` /
    //     `ctx` / `wg`, plus the reload-owned ghSource / retention / warning state). ---
    /// The control-event feed. Workers, timers, the config watcher, and the off-loop
    /// [`ControlHandle`](crate::stop::ControlHandle) SEND here; the single owning control task
    /// ([`run_loaded`](Orchestrator::run_loaded)) receives + dispatches. Unbounded (Go: buffered 256)
    /// so the worker's synchronous per-event forwarding closure can enqueue without blocking/awaiting
    /// and no control event is ever shed. Mirrors Go `events chan event`.
    pub(crate) events: UnboundedSender<Event>,
    /// The receive end, taken by [`run_loaded`](Orchestrator::run_loaded) exactly once. Behind a
    /// `Mutex` solely so the `Orchestrator` stays `Sync` (a bare receiver is `!Sync`); the loop takes
    /// it on the control task. Go's loop ranges the channel directly with no separate handle.
    pub(crate) events_rx: Mutex<Option<UnboundedReceiver<Event>>>,
    /// The always-readable published runtime snapshot (STUDIO-551) — the `GET /api/v1/state` source.
    /// The control task republishes it after every event it handles (and mid-tick, right after
    /// `reconcile`); the off-loop [`ControlHandle`](crate::stop::ControlHandle) READS the latest value
    /// without touching the control channel, so `/state` can never be starved behind a network-bound
    /// tick. `None` until the loop publishes its first snapshot, which keeps the pre-loop
    /// "snapshot unavailable" 503 that the `evSnapshot` round-trip used to produce via its timeout.
    pub(crate) snapshot_pub: watch::Sender<Option<Arc<crate::snapshot::Snapshot>>>,
    /// The orchestrator lifetime cancellation (Go `ctx context.Context`), set at the start of the
    /// control loop before the HTTP server accepts requests. `None` until the loop starts (some unit
    /// tests round-trip without it); read off-loop by Stop/Resume reply waits + the warning resolver.
    pub(crate) ctx: Option<CancelWait>,
    /// The armed poll-tick timer task (Go `tickTimer *time.Timer`); aborted + replaced by
    /// [`schedule_tick`](Orchestrator::schedule_tick), stopped on shutdown.
    pub(crate) tick_timer: Option<tokio::task::JoinHandle<()>>,
    /// The armed retry timer tasks keyed by issue id (Go `retryEntry.timer`, held here so
    /// [`RetryEntry`] keeps its derives). `schedule_retry_for` arms one; `clear_retry` / shutdown abort
    /// them. Go's `time.AfterFunc` fires `evRetry`; the Rust task sleeps then sends [`Event::Retry`].
    pub(crate) retry_timers: HashMap<String, tokio::task::JoinHandle<()>>,
    /// The workers-and-resolvers barrier `shutdown` waits on (Go `sync.WaitGroup`). Each spawned worker
    /// + off-loop warning resolver holds a [`WgGuard`](crate::control_loop::WgGuard) for its lifetime.
    pub(crate) wg: WaitGroup,
    /// The GitHub-summons source: `Some` iff the feature is enabled for the legacy config or a resolved
    /// project, else `None` (the poll path stays byte-identical when off — every enrichment site gates
    /// on `o.gh_source.is_some()`). Built once in `Run` and rebuilt on reload from the freshly-swapped
    /// `eff` via [`new_github_summon_source`](Orchestrator::new_github_summon_source). Mirrors Go
    /// `ghSource` (O6's `ghsummons::GH` polling source). Control-task-owned.
    pub(crate) gh_source: Option<Box<dyn crate::ghsummons::SummonSource>>,
    /// Where the poll path's bounded GitHub-summons enrichment starts its per-repo round-robin
    /// (STUDIO-811). Advanced by the number of repos a poll ATTEMPTED, so the next tick starts at
    /// the first repo the previous one never reached and no repo starves behind the config order.
    /// Counting attempted rather than covered is deliberate: a repo that spends the rest of the
    /// budget timing out has had its turn, and counting only successes would pin the cursor on it.
    /// An [`AtomicUsize`] purely so
    /// `poll_all_projects` can stay `&self`; it is control-task-owned like every field here and is
    /// NOT a sixth off-loop seam.
    pub(crate) gh_enrich_cursor: AtomicUsize,
    /// Which "a summons was dropped because this ticket has no linked pull request" warnings have
    /// already been said (STUDIO-875). Interior-mutable for `poll_all_projects`' `&self`, exactly
    /// as [`Self::gh_enrich_cursor`] is, and control-task-owned for the same reason: it is NOT a
    /// sixth off-loop seam.
    pub(crate) summon_drops: crate::ghenrich::SummonDropLog,
    /// Which "a summon-token comment was created inside this ticket's own author-run window, so it
    /// is not a summons" notices have already been logged (STUDIO-1045). Interior-mutable for the
    /// `&self` predicates exactly as [`Self::summon_drops`] is, and control-task-owned for the same
    /// reason: it is NOT an off-loop seam.
    pub(crate) ignored_author_summons: crate::dispatch::IgnoredSummonLog,
    /// The effective `storage.retention_days` mirrored as an atomic so the daemon's prune scheduler
    /// (P6) reads it without racing the control task's reload (default 30 until the first reload).
    /// Mirrors Go `retentionDays`.
    pub(crate) retention_days: Arc<AtomicI64>,
    /// Flips true the first time [`reload_from_disk`](Orchestrator::reload_from_disk) stores the
    /// effective retention_days, so the prune scheduler can skip the startup worktree GC while
    /// `current_retention_days` still returns the `New` default. Mirrors Go `retentionLoaded`.
    pub(crate) retention_loaded: Arc<AtomicBool>,
    /// The effective `polling.pr_state_interval_ms` mirrored as an atomic so the off-loop review
    /// watcher reads a hot-reloaded cadence without racing the control task's reload (STUDIO-974).
    /// Defaults to `DEFAULT_PR_STATE_INTERVAL_MS` (15s) at boot, then follows the decoded config.
    /// Rhapsody-only; no Go counterpart.
    pub(crate) pr_state_interval_ms: Arc<AtomicI64>,
    /// Per-project-group warning strings surfaced on the project status (INF-277 / INF-279), resolved
    /// OFF the control task by the reload/worker-exit resolver. `Arc` so the off-loop resolver tasks
    /// share it while the control task reads it in `project_statuses`. Mirrors Go's `warningsMu` +
    /// `projectWarnings` / `projectFileWarnings` + the two generation counters.
    pub(crate) warnings: Arc<WarningsState>,
    /// The TTL cache of ticket lifecycle states behind `GET /api/v1/history/issues`'s lifecycle
    /// fields (STUDIO-702). Purely a read-path memo — the control task never reads or writes it —
    /// held here rather than on the handle alone so every clone of [`crate::ControlHandle`] shares
    /// ONE freshness window. See `lifecycle.rs`.
    pub(crate) lifecycle: Arc<crate::lifecycle::LifecycleCache>,
    /// Whether a store was injected via [`set_store`](Orchestrator::set_store) (Go `storeInjected`),
    /// short-circuiting `Run`'s disk-open path so tests / callers own the store lifecycle.
    pub(crate) store_injected: bool,

    // --- BO-59: dispatch credential-liveness preflight (Rhapsody-only; see `preflight.rs`). ---
    /// The injectable credential-liveness probe seam. `None` disables the credential preflight →
    /// dispatch is byte-identical to the pre-feature behavior (the default for tests and any build that
    /// does not install one). Production installs a [`ClaudeCredentialProbe`](crate::preflight::ClaudeCredentialProbe)
    /// via [`set_credential_probe`](Orchestrator::set_credential_probe).
    pub(crate) cred_probe: Option<Arc<dyn crate::preflight::CredentialProbe>>,
    /// The cached credential-probe verdict for the dispatch preflight. Mutated only by on_tick's
    /// `credential_preflight` on the single control task, so it needs no lock. Keyed by credential
    /// context; an empty map means no probe verdicts yet.
    pub(crate) probe_cache: BTreeMap<crate::preflight::ProbeKey, crate::preflight::CachedProbe>,
    /// Confirmed run login failures, scoped by harness/account; only positive recovery clears them.
    pub(crate) credential_rejections: BTreeMap<(String, String), crate::accounts::CredentialView>,
    /// Last rejection/admitted canary, loop-owned and scoped to the same credential hold.
    pub(crate) credential_canaries: BTreeMap<(String, String), DateTime<Utc>>,
    /// Failed authors retain one fresh admission after login recovery, even with an existing PR.
    pub(crate) credential_resume: HashSet<String>,
    /// The per-probe timeout bound: no answer is unknown, permits dispatch and retries next tick.
    /// A field (not a const) so tests can shrink it; defaulted to
    /// [`PROBE_TIMEOUT`](crate::preflight::PROBE_TIMEOUT).
    pub(crate) probe_timeout: std::time::Duration,

    // --- STUDIO-880: drain (Rhapsody-only; see `drain.rs`). ---
    /// The shared "stop starting new work" flag, cloned onto every dispatched worker and onto the
    /// off-loop [`ControlHandle`](crate::stop::ControlHandle) the HTTP layer drives. Default (never
    /// armed) makes the whole mechanism inert, so a daemon nobody drains behaves exactly as it did
    /// before the feature existed.
    pub(crate) drain: crate::drain::DrainSignal,
    /// Account observations written on the control task and read off-loop by HTTP.
    pub(crate) accounts: Arc<crate::accounts::AccountLedger>,
    pub(crate) chatgpt_queued: bool,
    pub(crate) claude_queued: bool,
    pub(crate) claude_probe_in_flight: bool,
    pub(crate) claude_probe_last_attempt_s: Option<i64>,
    pub(crate) limit_policy: crate::limitpolicy::LimitPolicy,
    /// What the last tick observed about the armed drain, for the gate's logging. `Some` exactly
    /// when the previous tick found the drain armed, which is what makes the cancel transition
    /// observable. Mutated only by `on_tick` on the single control task, like [`Self::probe_cache`].
    pub(crate) drain_gate: Option<crate::drain::DrainGateLog>,
    /// Retry-backed drain continuations, keyed by the store's human identifier.
    pub(crate) drain_continuations: HashMap<String, crate::drain::DrainContinuation>,

    // --- STUDIO-988: asynchronous prepared-dispatch + zero-turn refusal (Rhapsody-only; `prepare.rs`). ---
    /// The loop-owned `preparing` reservations — the duplicate/concurrency gate that exists before a
    /// `RunningEntry`. Control-task-confined, like every scheduling map here. Empty (and never read)
    /// unless a preparation resolver is installed, so the default daemon is byte-identical.
    pub(crate) preparing: crate::prepare::PreparingReservations,
    /// The injected preparation resolver. `None` ⇒ no asynchronous preparation: every dispatch path
    /// runs inline exactly as before the feature existed (the default for tests and any build PB7 has
    /// not wired yet).
    pub(crate) prepare_resolver: Option<Arc<dyn crate::prepare::PreparationResolver>>,
    /// The config generation a preparation began under; bumped on every reload so a stale completion
    /// can never mutate state.
    pub(crate) prepare_generation: u64,
    /// The per-preparation timeout. A field (not a const) so tests can shrink it.
    pub(crate) prepare_timeout: std::time::Duration,
    /// How long a completion whose revalidation could not read the tracker waits before it is
    /// re-checked, when the tracker names no rate-limit reset of its own (STUDIO-1896). A field
    /// (not a const) so tests can shrink it.
    pub(crate) revalidation_retry_delay: std::time::Duration,
    /// The open tick's candidate reads, shared by its retries and its poll (STUDIO-1896); `None`
    /// outside a tick, so nothing read in one tick is ever served in another. See
    /// [`crate::retry::TickCandidates`].
    pub(crate) tick_candidates: std::sync::Mutex<Option<crate::retry::TickCandidates>>,
    /// The daemon-wide bound on concurrent resolver tasks. Shared with each spawned task, which holds
    /// its permit for the task's whole lifetime.
    pub(crate) prepare_semaphore: Arc<tokio::sync::Semaphore>,
    /// The bounded refusal gate: suppresses the identical `(identity, selection, credential
    /// revision)` refusal until an input changes or its next-probe time arrives.
    pub(crate) refusal_gate: crate::prepare::RefusalGate,
    /// The credential revision the loop currently expects, PER PROVIDER (PB7, STUDIO-1002; design
    /// §12). Keyed by the non-secret provider stable id a prepared completion carries, so two
    /// providers never cross-drop each other's completions. An entry whose observed revision differs
    /// is stale and its move-only payload is dropped; the map is empty (no opinion) for a daemon
    /// with no provider subsystem.
    pub(crate) prepare_expected_revisions: HashMap<String, u64>,
    /// The daemon's per-credential observed-revision watermark (PB7, STUDIO-1002; design §12).
    /// `None` by default, so the check is inert for tests; the composition root installs the adapter
    /// over the shared `CredentialResolver`, so a completion whose read observed an OLDER owner
    /// revision than a later read on the same provider is dropped before it can become a session.
    pub credential_revisions: Option<Arc<dyn crate::prepare::CredentialRevisionSource>>,
    /// A reopening ticket's captured summons, held from `promote_and_dispatch` until
    /// `dispatch_issue` makes the run live and seeds it (STUDIO-988). Needed because the run does not
    /// exist until an asynchronous preparation is accepted, which can be several events later. Empty
    /// on every non-reopen dispatch.
    pub(crate) pending_reopen_summons: HashMap<String, (DateTime<Utc>, String)>,
    /// A manager wake obligation whose author run does not exist yet, held from the admission
    /// (`managerwake.rs`) until `dispatch_issue_prepared` makes the run live and seeds the body
    /// (STUDIO-1017, §7.9). Needed because the run does not exist until an asynchronous
    /// preparation is accepted, which can be several events later — and the obligation must not be
    /// marked spent before the dispatch is recoverable. Empty on every non-wake dispatch.
    pub(crate) pending_manager_wakes: HashMap<String, rhapsody_store::ManagerWakeRow>,

    // --- STUDIO-999 (PB4): the daemon's broker registration handle (Rhapsody-only). ---
    /// The cloneable provider-broker registration handle the composition root injects before
    /// [`control`](Orchestrator::control) moves the orchestrator into the control task (design
    /// §11.1). It is create-only: preparation can register a move-only broker session and observe
    /// availability, but it holds no credential and cannot enumerate or revoke sessions.
    ///
    /// **`None` is the default for tests and any embedding with no broker**; PB7's prepared dispatch
    /// is its first consumer. PB4 only carries it — nothing reads it yet, and when the broker is
    /// unavailable, `register_session` on the handle returns the typed `provider_broker_unavailable`
    /// refusal rather than any direct-key fallback.
    pub provider_broker: Option<rhapsody_provider_broker::BrokerRegistrar>,

    /// The daemon's 1Password service-account source (STUDIO-1584, Rhapsody-only). `None` by default,
    /// so a bare CLI run or a test resolves every bound id as `Absent`; the composition root installs
    /// the real one before `Run`. The source hands a token to a dispatch's agent env and nowhere
    /// else — never logged, recorded, or returned by an API.
    pub onepassword_source: Option<Arc<dyn crate::onepassword::OnePasswordSource>>,

    /// The `op` command the 1Password health probe runs (STUDIO-1584). Defaults to
    /// [`crate::onepassword::DEFAULT_OP_COMMAND`]; a test points it at a fake script.
    pub onepassword_op_command: String,

    /// The bound 1Password credentials whose service account is currently unusable (STUDIO-1584),
    /// keyed by credential id with the operator-facing reason. Loop-confined: written by
    /// `on_worker_exit` (a refusal) and by `onepassword_preflight` (a release), read by the dispatch
    /// gate. Keyed by credential id, not project, because a teammate's profile can override the
    /// project's binding (review B6). A run that would resolve to a held credential is refused at
    /// selection until a probe succeeds and clears it.
    pub(crate) onepassword_holds:
        std::collections::BTreeMap<String, crate::onepassword::OnePasswordHold>,

    /// The last health probe of each bound 1Password credential (STUDIO-1584, AC5), keyed by
    /// credential id. Loop-confined, written only by `onepassword_preflight`, read by the state
    /// snapshot so Settings can show the probe result (account type/vaults/expiry, or the non-secret
    /// reason) without reading the log. Never carries a token.
    pub(crate) onepassword_status:
        std::collections::BTreeMap<String, crate::onepassword::OnePasswordStatus>,

    /// The last ticket run's in-run 1Password auth-failure advisory per project (STUDIO-1584, AC6),
    /// keyed by project slug. Written by `on_worker_exit` from the worker's best-effort detection
    /// (an unbound project's failed `op` call, which no dispatch-time hold can catch), cleared by a
    /// later run that shows none, and read by `onepassword_human_feed`. Non-secret; never a token.
    pub(crate) onepassword_inrun_failures: std::collections::BTreeMap<String, String>,

    /// The daemon's provider-set reload sink (STUDIO-990, P9, Rhapsody-only). `None` by default, so
    /// the reload path is byte-identical for tests and any embedding with no provider runtime; the
    /// composition root installs the real one before `Run`. See [`crate::providerreload`].
    pub provider_reload: Option<Arc<dyn crate::providerreload::ProviderReloadSink>>,
}

/// Returns an OS-seeded random 64-bit value without a `rand`/`getrandom`/`uuid` dependency: each
/// [`RandomState::new`](std::collections::hash_map::RandomState) draws fresh keys from the standard
/// library's OS-seeded thread-local RNG, so finishing a hasher over the empty input yields an
/// independent value per call. Used for the daemon id and the claim settle jitter — neither is
/// load-bearing for correctness (see [`new_daemon_id`] / `claim::jittered_settle`), so
/// non-cryptographic entropy is sufficient.
pub(crate) fn random_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
}

/// Generates a per-process daemon identity for pool-mode claim markers. Mirrors Go
/// `uuid.NewString()`: the value is opaque and NOT load-bearing for election correctness (the claim
/// election orders by the immutable comment `createdAt` and tie-breaks on comment id), so it needs
/// only per-process uniqueness. Rendered as a 128-bit hex id from two [`random_u64`] draws, so two
/// `Orchestrator::new()` calls get distinct ids (the contention test relies on it) and two daemon
/// processes get distinct ids (the per-process RNG seed is OS-random).
fn new_daemon_id() -> String {
    format!("{:016x}{:016x}", random_u64(), random_u64())
}

impl Orchestrator {
    /// Builds an [`Orchestrator`] for the given workflow path. The deps are loaded at `Run` time (so
    /// startup validation failures surface there), leaving [`Orchestrator::eff`] `None` here.
    /// Mirrors Go `New`.
    ///
    /// Deviation from Go: Go's `New(workflowPath, logger *slog.Logger)` threads a `slog` logger; the
    /// Rust crate emits diagnostics via `tracing` (as the sibling crates do), so the logger
    /// parameter is dropped. The pool-mode daemon identity (Go `daemonID = uuid.NewString()`) IS set
    /// here now (O2, its introducing ticket); the durable store defaults to [`store::Noop`] until a
    /// real store is injected (Go defaults `pstore` to `store.Noop()`), keeping every store call site
    /// guard-free.
    pub fn new(workflow_path: impl Into<String>) -> Orchestrator {
        // The event feed is created up front (Go makes `storeEvents` in `New`) so `enqueue_event`
        // works before the writer starts — a full/unwatched buffer just sheds events; the writer
        // thread is spawned later by `start_event_writer`.
        let (store_events_tx, store_events_rx) =
            std::sync::mpsc::sync_channel(crate::persist::EVENT_BUF_CAP);
        // The control-event channel is created up front (Go makes `events` in `New`) so the off-loop
        // Stop/Resume handle + timers can send before the loop takes the receiver.
        let (events, events_rx) = tokio::sync::mpsc::unbounded_channel();
        let notifications = Arc::new(crate::breaker::NotificationsState::default());
        let notices = notifications.clone();
        let github_credentials = Arc::new(rhapsody_workspace::github::Credentials::new(
            Arc::new(rhapsody_workspace::github::SystemKeychain),
            Arc::new(move |message| {
                tracing::warn!("{message}");
                notices.push(
                    Utc::now(),
                    "GitHub credential refusal".into(),
                    message.into(),
                    String::new(),
                    String::new(),
                );
            }),
        ));
        Orchestrator {
            github_credentials,
            workflow_path: workflow_path.into(),
            now: Box::new(Utc::now),
            // No test seam by default → dispatch launches the real `spawn_worker` (Go `New` sets
            // `o.spawn = o.spawnWorker`). O5's handler tests + O7's loop tests inject a recorder.
            spawn: None,
            eff: None,
            landing_task: None,
            landing_requests: Vec::new(),
            pending_landing: HashMap::new(),
            landing_refusals: HashSet::new(),
            parked_merge_refusals: HashSet::new(),
            landing_operator_pending: HashSet::new(),
            landing_merges: HashMap::new(),
            capabilities_registry: None,
            teams: None,
            teams_profiles_dir: None,
            teams_config_path: None,
            teams_routing_sink: None,
            teams_bank: None,
            teams_prefetch: None,
            teams_triage: None,
            merge_deps: None,
            diff_deps: None,
            manager_gh_deps: None,
            pr_source: None,
            teams_room: None,
            teams_cursors: None,
            issue_states: HashMap::new(),
            quorum_load: HashMap::new(),
            quorum_facts: HashMap::new(),
            quorum_tx: None,
            review_adopt_probed: std::collections::HashMap::new(),
            review_intro_tx: None,
            review_notify_tx: None,
            teams_memory: None,
            running: HashMap::new(),
            claimed: HashSet::new(),
            token_ceiling_holds: HashMap::new(),
            auth_hold_claims: HashSet::new(),
            retry_attempts: HashMap::new(),
            held_for_capacity: HashMap::new(),
            human_holds: Arc::new(crate::dispatch::HumanHoldLedger::default()),
            budget_ledger: Arc::new(crate::budget::BudgetLedger::default()),
            breaker_tx: None,
            notify_tx: None,
            notify_sent: std::sync::Mutex::new(HashSet::new()),
            escalation_notified: HashSet::new(),
            notifications,
            completed: HashSet::new(),
            pending_stack: HashMap::new(),
            pending_review: HashMap::new(),
            pending_manager: HashMap::new(),
            manager_attempts: HashMap::new(),
            manager_selftest: std::sync::Arc::new(
                crate::managerselftest::ManagerSelfTestState::default(),
            ),
            manager_apply: None,
            lead_runtime: None,
            lead_reports: None,
            lead_report_tx: None,
            lead_pending: HashSet::new(),
            lead_cursor: 0,
            parked_state_cursor: 0,
            parked_state_retries: HashMap::new(),
            lead_cases: HashMap::new(),
            investigate: None,
            manager_apply_submitted: std::collections::HashSet::new(),
            review_rounds: HashMap::new(),
            review_attempts: HashMap::new(),
            author_rounds_pending: HashMap::new(),
            auto_merge_announced: HashMap::new(),
            conflict_routed: HashMap::new(),
            ci_routed: HashMap::new(),
            draft_pokes: HashMap::new(),
            review_pr_holds: HashMap::new(),
            review_observed_drafts: HashSet::new(),
            review_deferred_by_author: HashMap::new(),
            review_unassignable: HashMap::new(),
            review_capacity_held: crate::reviewwatch::CapacityHolds::new(),
            review_watch_swept: None,
            review_watch_unreadable: HashMap::new(),
            review_observed_head: HashMap::new(),
            review_surfaces: HashMap::new(),
            review_evidence: HashMap::new(),
            review_divergence: Vec::new(),
            review_divergent: HashMap::new(),
            scratch_hold: None,
            automerge_ledger: None,
            adjudication_ledger: None,
            merge_inflight: HashMap::new(),
            totals: Totals::default(),
            daemon_id: new_daemon_id(),
            store: Arc::new(store::Noop),
            reads: Arc::new(RwLock::new(crate::reads::ReadsTarget::default())),
            store_events_tx: Some(store_events_tx),
            store_events_rx: Mutex::new(Some(store_events_rx)),
            writer_handle: None,
            dropped: AtomicI64::new(0),
            mailboxes: Mutex::new(HashMap::new()),
            events,
            events_rx: Mutex::new(Some(events_rx)),
            // Nothing is published until the control loop starts (see the field docs).
            snapshot_pub: watch::channel(None).0,
            ctx: None,
            tick_timer: None,
            retry_timers: HashMap::new(),
            wg: WaitGroup::new(),
            gh_source: None,
            gh_enrich_cursor: AtomicUsize::new(0),
            summon_drops: crate::ghenrich::SummonDropLog::default(),
            ignored_author_summons: crate::dispatch::IgnoredSummonLog::default(),
            retention_days: Arc::new(AtomicI64::new(DEFAULT_RETENTION_DAYS)),
            pr_state_interval_ms: Arc::new(AtomicI64::new(
                rhapsody_config::model::DEFAULT_PR_STATE_INTERVAL_MS,
            )),
            retention_loaded: Arc::new(AtomicBool::new(false)),
            warnings: Arc::new(WarningsState::default()),
            lifecycle: Arc::new(crate::lifecycle::LifecycleCache::default()),
            store_injected: false,
            // BO-59: no credential probe by default → the preflight is a no-op and dispatch is
            // byte-identical to the pre-feature behavior. The daemon installs the real probe at startup.
            cred_probe: None,
            probe_cache: BTreeMap::new(),
            credential_rejections: BTreeMap::new(),
            credential_canaries: BTreeMap::new(),
            credential_resume: HashSet::new(),
            probe_timeout: crate::preflight::PROBE_TIMEOUT,
            // STUDIO-880: never draining by default → the gate and the turn-boundary check are both
            // inert, i.e. byte-identical to a daemon built before the feature.
            drain: crate::drain::DrainSignal::new(),
            accounts: Arc::new(crate::accounts::AccountLedger::default()),
            chatgpt_queued: false,
            claude_queued: false,
            claude_probe_in_flight: false,
            claude_probe_last_attempt_s: None,
            limit_policy: crate::limitpolicy::LimitPolicy::default(),
            drain_gate: None,
            drain_continuations: HashMap::new(),
            // STUDIO-988: no resolver, no reservations, an empty gate → preparation is inert by
            // default and every dispatch path is byte-identical to a daemon built before the feature.
            preparing: crate::prepare::PreparingReservations::default(),
            prepare_resolver: None,
            prepare_generation: 0,
            prepare_timeout: crate::prepare::DEFAULT_PREPARATION_TIMEOUT,
            revalidation_retry_delay: crate::prepare::DEFAULT_REVALIDATION_RETRY_DELAY,
            tick_candidates: std::sync::Mutex::new(None),
            prepare_semaphore: Arc::new(tokio::sync::Semaphore::new(
                crate::prepare::MAX_PREPARATION_CONCURRENCY,
            )),
            refusal_gate: crate::prepare::RefusalGate::default(),
            prepare_expected_revisions: HashMap::new(),
            credential_revisions: None,
            pending_reopen_summons: HashMap::new(),
            pending_manager_wakes: HashMap::new(),
            // STUDIO-999 (PB4): no broker handle by default. The daemon injects the real one after
            // construction and before `control()`; tests leave it `None`.
            provider_broker: None,
            // STUDIO-990 (P9): no provider-reload sink by default. The daemon injects the real one
            // before `Run`; tests leave it `None`.
            provider_reload: None,
            // STUDIO-1584: no 1Password source by default. The desktop-supervised daemon injects the
            // real one before `Run`; tests leave it `None`, which resolves every bound id as Absent.
            onepassword_source: None,
            onepassword_op_command: crate::onepassword::DEFAULT_OP_COMMAND.to_string(),
            onepassword_holds: std::collections::BTreeMap::new(),
            onepassword_status: std::collections::BTreeMap::new(),
            onepassword_inrun_failures: std::collections::BTreeMap::new(),
        }
    }

    /// Returns the path of the WORKFLOW.md this orchestrator loads and watches. Mirrors Go
    /// `WorkflowPath`.
    pub fn workflow_path(&self) -> &str {
        &self.workflow_path
    }

    /// Returns the durable history + recovery store (never absent; [`store::Noop`] when disabled).
    /// Mirrors Go `Store`. O2's summons-suppression read (`last_run_started_at`) goes through it, as
    /// will O4's run-lifecycle writes.
    pub fn store(&self) -> &dyn Store {
        self.store.as_ref()
    }

    /// Injects a store handle, bypassing the Run-time open path — intended for tests (an in-memory
    /// store) and any caller that owns the store lifecycle. Marks the store as injected so `Run` skips
    /// the disk-open path. Mirrors Go `SetStore` (whose `nil → Noop` guard is unrepresentable here,
    /// since an [`Arc`] is never null).
    pub fn set_store(&mut self, st: Arc<dyn Store + Send + Sync>) {
        self.store = st;
        self.store_injected = true;
    }

    /// Injects the daemon's provider-broker registration handle (STUDIO-999, PB4; design §11.1).
    /// The composition root calls this once, before [`control`](Orchestrator::control) snapshots the
    /// off-loop handle and moves the orchestrator into the control task, so a later prepared
    /// dispatch (PB7) reads exactly the broker the daemon bound.
    pub fn set_provider_broker(&mut self, registrar: rhapsody_provider_broker::BrokerRegistrar) {
        self.provider_broker = Some(registrar);
    }

    /// Injects the daemon's 1Password service-account source (STUDIO-1584). The composition root
    /// calls this once, before [`control`](Orchestrator::control) moves the orchestrator into the
    /// control task, so a later dispatch can resolve a bound credential id to its token off the
    /// control loop. Absent (the default) resolves every id as `Absent` — no token, no prompt.
    pub fn set_onepassword_source(
        &mut self,
        source: Arc<dyn crate::onepassword::OnePasswordSource>,
    ) {
        self.onepassword_source = Some(source);
    }

    /// Installs the orchestrator's lifetime cancellation BEFORE [`Run`](Orchestrator::run) sets it, so
    /// a [`ControlHandle`](crate::ControlHandle) snapshotted via [`control`](Orchestrator::control)
    /// beforehand carries the REAL ctx (not the never-cancelling default). The daemon calls this with
    /// the same ctx it later passes to `Run`, so its off-loop stop/resume/message reply-waits are
    /// bounded by the lifetime ctx (Go's `o.ctx.Done()`), not only the control-channel teardown. `Run`
    /// re-sets the same ctx idempotently.
    pub fn set_ctx(&mut self, ctx: crate::control_loop::CancelWait) {
        self.ctx = Some(ctx);
    }

    /// The effective `storage.retention_days` (default 30 until the first reload). Read by the daemon's
    /// prune scheduler (P6) each cycle without racing the control task's reload. Mirrors Go
    /// `CurrentRetentionDays`.
    pub fn current_retention_days(&self) -> i64 {
        self.retention_days
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether [`reload_from_disk`](Orchestrator::reload_from_disk) has stored the effective
    /// retention_days at least once. The prune scheduler reads it to skip the startup worktree GC while
    /// `current_retention_days` would still return the `New` default. Mirrors Go `RetentionLoaded`.
    pub fn retention_loaded(&self) -> bool {
        self.retention_loaded
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The effective `polling.pr_state_interval_ms` (default 15_000 until the first reload), read by
    /// the off-loop review watcher each cycle without racing the control task's reload (STUDIO-974).
    /// `<= 0` is clamped to the default by the caller; this returns the raw stored value.
    pub fn current_pr_state_interval_ms(&self) -> i64 {
        self.pr_state_interval_ms
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the set of currently-running issue ids (Go `runningIDSet`). The selection pass seeds
    /// its per-tick reservation set from this so one tick cannot re-dispatch an in-flight issue.
    ///
    /// STUDIO-988 folds in the loop-owned `preparing` reservations: a preparation holds the same
    /// duplicate/concurrency reservation a running entry would, so the next tick's ladder must skip
    /// it exactly as it skips a live run.
    pub(crate) fn running_id_set(&self) -> HashSet<String> {
        let mut ids: HashSet<String> = self.running.keys().cloned().collect();
        ids.extend(self.preparing.ids().cloned());
        ids
    }

    /// Counts running issues per NORMALIZED state (Go `runningStateCounts`) — the base the selection
    /// pass measures the per-state cap against. STUDIO-988 adds the `preparing` reservations to the
    /// in-flight count so a preparation counts against its state's slot before a `RunningEntry`
    /// exists.
    pub(crate) fn running_state_counts(&self) -> HashMap<String, i64> {
        let mut counts: HashMap<String, i64> = HashMap::new();
        for re in self.running.values() {
            *counts.entry(normalize_state(&re.issue.state)).or_insert(0) += 1;
        }
        for entry in self.preparing.values() {
            let state = entry.issue_state();
            if !state.is_empty() {
                *counts.entry(normalize_state(state)).or_insert(0) += 1;
            }
        }
        counts
    }

    /// Returns the set of issue IDENTIFIERs a still-pending boot-recovered retry owns (entries in
    /// [`Orchestrator::retry_attempts`] with `recovered == true`, keyed by identifier with an
    /// unresolved opaque id). Mirrors Go `recoveredClaimIdentifiers`: the boot-race guard the
    /// selection pass consults so a poll tick firing in the recovery window never dispatches an issue
    /// out from under a recovered claim (the recovered on-retry would then delete the freshly-started
    /// live run's persisted claim row; Phase 4 §3.7). Empty in the common case, so steady-state /
    /// storage-off dispatch is unaffected.
    pub(crate) fn recovered_claim_identifiers(&self) -> HashSet<String> {
        self.retry_attempts
            .values()
            .filter(|re| re.recovered && !re.identifier.is_empty())
            .map(|re| re.identifier.clone())
            .collect()
    }
}

/// The zero / "never observed" [`DateTime`] sentinel — the Unix epoch. Go uses `time.Time{}`
/// (`IsZero`); the Rust port initializes unset entry times to this epoch, so a field still equal to
/// it means "not yet observed" (the reconcile stall detector reads it that way). Infallible via
/// `from_timestamp_nanos(0)`.
pub(crate) fn zero_time() -> DateTime<Utc> {
    DateTime::from_timestamp_nanos(0)
}

/// Returns the attempt count, treating `None` (Go nil `*int`) as 0. Mirrors Go `normalizeAttempt`.
/// (Go places this in `orchestrator.go`; O5 is its first consumer — [`crate::retry`] /
/// [`Orchestrator::dispatch_issue`].)
pub(crate) fn normalize_attempt(attempt: Option<i64>) -> i64 {
    attempt.unwrap_or(0)
}

/// Returns the candidate matching `id` by opaque tracker ID. Mirrors Go `findByID`.
pub(crate) fn find_by_id<'a>(issues: &'a [Issue], id: &str) -> Option<&'a Issue> {
    issues.iter().find(|i| i.id == id)
}

/// Returns the candidate matching `identifier` by human identifier (e.g. "MT-12"). Boot-recovered
/// retry entries key by identifier (the opaque tracker ID is unknown at restart), so `on_retry`
/// resolves their candidate by identifier (Phase 4 §3.7). Mirrors Go `findByIdentifier`.
pub(crate) fn find_by_identifier<'a>(issues: &'a [Issue], identifier: &str) -> Option<&'a Issue> {
    issues.iter().find(|i| i.identifier == identifier)
}

#[cfg(test)]
mod tests {
    use super::*;

    // O1-authored construction coverage: `New` starts with empty scheduling state, no effective
    // config yet, and a wired clock. Go tests `New` indirectly through every behavioral test (there
    // is no dedicated Go `TestNew`); this pins the initial-state contract the later tickets build on.
    #[test]
    fn new_initializes_empty_state() {
        let o = Orchestrator::new("WORKFLOW.md");
        assert_eq!(o.workflow_path(), "WORKFLOW.md");
        assert!(o.running.is_empty());
        assert!(o.claimed.is_empty());
        assert!(o.retry_attempts.is_empty());
        assert!(o.completed.is_empty());
        assert!(o.pending_stack.is_empty());
        assert!(o.eff.is_none());
        assert_eq!(o.totals, Totals::default());
        // The clock is wired (Go defaults `now` to `time.Now`).
        let _ = (o.now)();
    }
}
