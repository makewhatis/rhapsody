//! `decode` — parity port of Go `internal/config.Decode` (+ its file-local helpers).
//!
//! Converts a workflow [`Definition`] into a typed [`Config`] with per-field defaults
//! applied. It deliberately does NOT resolve `$VAR`/`~` or validate — Go's `Decode`
//! header says the same, and both are downstream tasks (Resolve = C4, Validate = C5).
//! In particular `tracker.api_key` is stored verbatim here; `$VAR` expansion happens
//! only in `resolve.go`'s `resolveVar` (the sole `os.Getenv` in the package), so this
//! port performs no environment-variable expansion.
//!
//! The Go `raw`/`rawProject`/… structs live in [`crate::model`] as the private `Raw`
//! tree; every default comes from a `yaml.v3` zero value there plus an `or*` fallback here.

use std::collections::HashMap;

use chrono::Duration;
use rhapsody_core::normalize_state;
use serde_yaml_ng::Value;

use crate::model::{
    Agent, Claude, ClaudeOverride, Codex, Comms, Config, DEFAULT_OTEL_ENDPOINT,
    DEFAULT_PR_STATE_INTERVAL_MS, Hooks, Logging, Mcp, Notify, Opencode, Otel, Polling, Project,
    ProviderBudget, Raw, RawBrokerLimits, RawClaudeOverride, RawProject, RawProviderDefinition,
    Server, Storage, Tracker, Workspace,
};
use crate::providers::{BrokerLimits, CredentialSource, ProviderDefinition};
use crate::workflow::Definition;

/// Errors from [`decode`]. `Parse` Displays with Go's `workflow_parse_error` sentinel token
/// (the same one `internal/workflow` uses) so daemon logs and config-API bodies byte-match.
/// Later config tasks (Resolve/Validate) extend this enum with their own variants.
#[derive(thiserror::Error, Debug)]
pub enum ConfigError {
    /// A front-matter (re)serialization failure, a type mismatch while decoding into the raw
    /// schema, or a malformed duration knob. Mirrors Go's `fmt.Errorf("%w: …", ErrWorkflowParse)`.
    #[error("workflow_parse_error: {0}")]
    Parse(String),
    /// The current working directory could not be determined while making a relative
    /// `workspace.root` / `logging.dir` absolute (Go `Resolve` returns the bare `filepath.Abs` →
    /// `os.Getwd` error here — the config package attaches no sentinel token, and no test exercises
    /// it, since a missing cwd aborts config load). Surfaced as a value, not a panic, to keep the
    /// crate `unwrap`-free. Constructed by [`crate::resolve::resolve`].
    #[error("could not resolve working directory: {0}")]
    WorkingDir(String),
}

/// Decodes `def` into a typed [`Config`] with defaults applied (Go `config.Decode`).
///
/// Mirrors Go's two-step `yaml.Marshal(def.Config)` → `yaml.Unmarshal(bytes, &raw)`: we
/// re-serialize the already-parsed front-matter mapping and deserialize it into [`Raw`].
/// Both error sites map to [`ConfigError::Parse`], exactly as Go wraps them in
/// `ErrWorkflowParse`.
pub fn decode(def: &Definition) -> Result<Config, ConfigError> {
    let github = def
        .config
        .get("github")
        .map(crate::github::parse)
        .transpose()
        .map_err(ConfigError::Parse)?;
    let bytes =
        serde_yaml_ng::to_string(&def.config).map_err(|e| ConfigError::Parse(e.to_string()))?;
    let r: Raw = serde_yaml_ng::from_str(&bytes).map_err(|e| ConfigError::Parse(e.to_string()))?;
    let result_grace_ms = r.claude.result_grace_ms.unwrap_or(30000);
    if result_grace_ms <= 0 {
        return Err(ConfigError::Parse(
            "claude.result_grace_ms: must be positive".into(),
        ));
    }
    let limits = r.limits.clone().unwrap_or_default();
    limits.validate().map_err(ConfigError::Parse)?;
    let scratch = r.scratch.clone().unwrap_or_default();
    scratch.validate().map_err(ConfigError::Parse)?;
    let docker_cleanup = r.docker_cleanup.clone().unwrap_or_default();
    docker_cleanup.validate().map_err(ConfigError::Parse)?;
    let review = r.review.clone().unwrap_or_default();
    if review.landing_width == 0 || r.projects.iter().any(|p| p.review.landing_width == Some(0)) {
        return Err(ConfigError::Parse(
            "review.landing_width: must be positive".into(),
        ));
    }
    if review.ci_failure_escalation_hours == 0 {
        return Err(ConfigError::Parse(
            "review.ci_failure_escalation_hours: must be positive".into(),
        ));
    }
    let credential_canary_interval_ms = r.agent.credential_canary_interval_ms.unwrap_or(1_800_000);
    if credential_canary_interval_ms <= 0 {
        return Err(ConfigError::Parse(
            "agent.credential_canary_interval_ms: must be positive".into(),
        ));
    }
    let stall_cpu_threshold = r.agent.stall_cpu_threshold.unwrap_or(0.05);
    if !stall_cpu_threshold.is_finite()
        || !(0.0 < stall_cpu_threshold && stall_cpu_threshold <= 1.0)
    {
        return Err(ConfigError::Parse(
            "agent.stall_cpu_threshold: must be finite and in (0, 1]".into(),
        ));
    }
    for (model, price) in &r.prices {
        if !model
            .split_once('/')
            .is_some_and(|(p, m)| !p.is_empty() && !m.is_empty())
        {
            return Err(ConfigError::Parse(format!(
                "prices.{model}: expected <provider>/<model>"
            )));
        }
        for (field, value) in [
            ("input", price.input),
            ("output", price.output),
            ("cache_read", price.cache_read),
            ("cache_write", price.cache_write),
        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(ConfigError::Parse(format!(
                    "prices.{model}.{field}: must be finite and nonnegative"
                )));
            }
        }
    }
    for (provider, budget) in &r.budgets {
        if let Some(usd) = budget.daily_usd
            && (!usd.is_finite() || usd < 0.0)
        {
            return Err(ConfigError::Parse(format!(
                "budgets.{provider}.daily_usd: must be finite and nonnegative"
            )));
        }
    }

    // tracker — endpoint/summon/promote/state-lists carry defaults; api_key stored verbatim
    // ($VAR resolved in C4); dependency_mode/claim_mode map verbatim (defaults materialized in
    // resolve); claim_ttl/claim_settle_delay parse from duration strings (empty ⇒ zero).
    let tracker = Tracker {
        kind: r.tracker.kind,
        endpoint: or_str(r.tracker.endpoint, "https://api.linear.app/graphql"),
        api_key: r.tracker.api_key,
        project_slug: r.tracker.project_slug,
        source: r.tracker.source,
        active_states: or_slice(
            r.tracker.active_states,
            vec!["Todo".to_string(), "In Progress".to_string()],
        ),
        terminal_states: or_slice(
            r.tracker.terminal_states,
            vec![
                "Closed".to_string(),
                "Cancelled".to_string(),
                "Canceled".to_string(),
                "Duplicate".to_string(),
                "Done".to_string(),
            ],
        ),
        canceled_states: or_slice(
            r.tracker.canceled_states,
            vec![
                "Cancelled".to_string(),
                "Canceled".to_string(),
                "Duplicate".to_string(),
            ],
        ),
        review_states: r.tracker.review_states,
        summon_token: or_str(r.tracker.summon_token, "@symphony"),
        github_summons: or_bool(r.tracker.github_summons, false),
        review_promote_state: or_str(r.tracker.review_promote_state, "In Progress"),
        milestone: r.tracker.milestone,
        labels: r.tracker.labels,
        capabilities: r.tracker.capabilities,
        dependency_mode: r.tracker.dependency_mode,
        dep_mode_prompt_file: r.tracker.dep_mode_prompt_file,
        // Mapped verbatim: empty ⇒ unset (the pre-948 "promote every backlog-type state" default).
        promote_from_states: r.tracker.promote_from_states,
        claim_mode: r.tracker.claim_mode,
        claim_ttl: parse_optional_duration(&r.tracker.claim_ttl, "claim_ttl")?,
        claim_settle_delay: parse_optional_duration(
            &r.tracker.claim_settle_delay,
            "claim_settle_delay",
        )?,
    };

    let polling = Polling {
        interval_ms: or_int(r.polling.interval_ms, 30000),
        // STUDIO-974 (Rhapsody-only): the off-loop PR-state watcher's clock, defaulting to the
        // historical pinned 120s so an unset key behaves exactly as before.
        pr_state_interval_ms: or_int(r.polling.pr_state_interval_ms, DEFAULT_PR_STATE_INTERVAL_MS),
    };

    // workspace.root resolved in C4; keep raw value for now.
    let workspace = Workspace {
        root: r.workspace.root,
    };

    let hooks = Hooks {
        after_create: r.hooks.after_create,
        before_run: r.hooks.before_run,
        after_run: r.hooks.after_run,
        before_remove: r.hooks.before_remove,
        timeout_ms: or_int(r.hooks.timeout_ms, 60000),
    };

    let agent = Agent {
        kubeconfig: r.agent.kubeconfig,
        backend: or_str(r.agent.backend, "claude"),
        // STUDIO-984: normalized provider/model selection, mapped verbatim (empty ⇒ legacy path).
        provider: r.agent.provider,
        model: r.agent.model,
        max_concurrent_agents: or_int(r.agent.max_concurrent_agents, 10),
        // STUDIO-950: no default — absent means "share `max_concurrent_agents`", the pre-key
        // behaviour. A default of 0 would be ambiguous with an explicit 0, so the raw `Option`
        // carries through and the reader treats ≤ 0 as unset.
        max_concurrent_reviews: r.agent.max_concurrent_reviews,
        // STUDIO-967: `0 = unlimited`, matching `max_concurrent_agents`' idiom — an unset or
        // non-positive key must bound nothing, so the reader only acts on `> 0`.
        max_run_tokens: or_int(r.agent.max_run_tokens, 0),
        stall_cpu_threshold,
        credential_canary_interval_ms,
        max_turns: or_int(r.agent.max_turns, 20),
        max_retry_backoff_ms: or_int(r.agent.max_retry_backoff_ms, 300000),
        max_concurrent_agents_by_state: normalize_state_map(r.agent.max_concurrent_agents_by_state),
        handoff_drain_grace_ms: or_int(r.agent.handoff_drain_grace_ms, 10000),
    };

    let codex = Codex {
        command: or_str(r.codex.command, "codex app-server"),
        approval_policy: r.codex.approval_policy,
        thread_sandbox: r.codex.thread_sandbox,
        turn_sandbox_policy: r.codex.turn_sandbox_policy,
        turn_timeout_ms: or_int(r.codex.turn_timeout_ms, 3600000),
        read_timeout_ms: or_int(r.codex.read_timeout_ms, 5000),
        stall_timeout_ms: or_int(r.codex.stall_timeout_ms, 300000),
    };

    let claude = Claude {
        command: or_str(r.claude.command, "claude"),
        model: r.claude.model,
        effort: r.claude.effort,
        permission_mode: or_str(r.claude.permission_mode, "bypassPermissions"),
        allowed_tools: r.claude.allowed_tools,
        disallowed_tools: r.claude.disallowed_tools,
        mcp_config: r.claude.mcp_config,
        setting_sources: r.claude.setting_sources,
        add_dirs: r.claude.add_dirs,
        turn_timeout_ms: or_int(r.claude.turn_timeout_ms, 3600000),
        result_grace_ms,
        read_timeout_ms: or_int(r.claude.read_timeout_ms, 5000),
        stall_timeout_ms: or_int(r.claude.stall_timeout_ms, 300000),
        extra_args: r.claude.extra_args,
        // billing_guard: absent/nil ⇒ enabled (true); explicit value honored verbatim. Kept as a
        // pointer (always Some after decode) so Encode round-trips an explicit false.
        billing_guard: Some(or_bool(r.claude.billing_guard, true)),
        // ultracode: absent/nil ⇒ disabled (false); explicit value honored verbatim.
        ultracode: or_bool(r.claude.ultracode, false),
    };

    // opencode (STUDIO-902). Rhapsody-only and purely additive: with no `opencode:` key in the
    // workflow every field below is its zero value or its default, nothing constructs an opencode
    // runner, and the decode is byte-identical to a daemon built before this block existed.
    //
    // `command` defaults to the bare name rather than an absolute path, matching how `claude` and
    // `codex` default — but ⚠️ see `Opencode::command`: a broken shim ahead of the real binary on
    // PATH is a measured hazard for this CLI specifically, so an operator should set it.
    let opencode = Opencode {
        command: or_str(r.opencode.command, "opencode"),
        model: r.opencode.model,
        variant: r.opencode.variant,
        agent: r.opencode.agent,
        // absent/nil ⇒ enabled (true), because a dispatched agent has no operator to answer a
        // permission prompt; kept as a pointer so Encode round-trips an explicit false. The same
        // shape `claude.billing_guard` uses.
        auto_approve: Some(or_bool(r.opencode.auto_approve, true)),
        turn_timeout_ms: or_int(r.opencode.turn_timeout_ms, 3600000),
        stall_timeout_ms: or_int(r.opencode.stall_timeout_ms, 300000),
        extra_args: r.opencode.extra_args,
        state_root: r.opencode.state_root,
        auth_source: r.opencode.auth_source,
    };

    let server = Server {
        port: r.server.port,
    };

    // logging.dir default: ~/.rhapsody/logs — the TRA-238 divergence from Go v0.4.0's ~/.symphony/logs
    // (Rhapsody's runtime home; see resolve.rs + the root README DIVERGENCES section). Resolve carries
    // the same default for hand-built configs.
    let logging = Logging {
        dir: or_str(r.logging.dir, "~/.rhapsody/logs"),
    };

    // storage mapped verbatim; path/retention defaults are applied in Resolve (C4).
    let storage = Storage {
        path: r.storage.path,
        retention_days: r.storage.retention_days,
    };

    // otel — default ON + hub endpoint + OTLP/HTTP when unset (INF-442/INF-299); explicit values win.
    let otel = Otel {
        enabled: or_bool(r.otel.enabled, true),
        endpoint: or_str(r.otel.endpoint, DEFAULT_OTEL_ENDPOINT),
        protocol: or_str(r.otel.protocol, "http"),
        service_name: or_str(r.otel.service_name, "symphony"),
        headers: r.otel.headers,
        insecure: r.otel.insecure,
        // No string default: empty operator means "derive in telemetry" (OS user → host).
        operator: r.otel.operator,
    };

    // mcp — default-ON injection + send_message + handoff (opt-outs); stop/resume opt-in (default OFF).
    // allow_handoff (TRA-242) gates the daemon-mediated review handoff tool; NEW beyond Go v0.4.0.
    let mcp = Mcp {
        enabled: or_bool(r.mcp.enabled, true),
        allow_send_message: or_bool(r.mcp.allow_send_message, true),
        allow_stop: or_bool(r.mcp.allow_stop, false),
        allow_resume: or_bool(r.mcp.allow_resume, false),
        allow_handoff: or_bool(r.mcp.allow_handoff, true),
    };

    // multi-project routing — overrides mapped verbatim (nil preserved) so ResolveProjects can
    // tell inherit from set; a workflow without `projects:` decodes to repo == "" and no projects.
    // Providers are consumed only by OpenCode in v1, so their capability-lifetime bound is applied at
    // read/validate time (OpenCode's effective turn deadline) rather than baked in here.
    let projects = r.projects.into_iter().map(decode_project).collect();

    // Per-provider daily token budgets (STUDIO-957). Rhapsody-only, and deliberately absent from
    // `effective_json`/`encode` parity surfaces (the `allow_handoff` pattern): an absent value is
    // unlimited, so a config that never sets one decodes to an empty map and changes nothing.
    let budgets = r
        .budgets
        .into_iter()
        .map(|(provider, b)| {
            (
                provider,
                ProviderBudget {
                    daily_usd: b.daily_usd.unwrap_or(0.0),
                    daily_tokens: b.daily_tokens.unwrap_or(0),
                    per_ticket: b.per_ticket.unwrap_or(0),
                },
            )
        })
        .collect();

    // Notify channels (STUDIO-1026). Rhapsody-only and off when absent: every value maps to its
    // zero default, so a workflow that never writes `notify:` decodes byte-identically to before.
    let notify = match r.notify {
        Some(n) => Notify {
            backend: n.backend.unwrap_or_default(),
            macos: n.macos.unwrap_or(false),
            webhook: n.webhook,
            ntfy: n.ntfy,
        },
        None => Notify::default(),
    };
    // Inbound communication backends (STUDIO-1503). Rhapsody-only and inheriting when absent: an
    // empty list is the default, so a workflow that never writes `comms:` decodes byte-identically
    // to before. Entries are trimmed and blanks dropped, so a stray `- ""` cannot resolve to a
    // backend the daemon would then warn about.
    let comms = match r.comms {
        Some(c) => Comms {
            backends: c
                .backends
                .into_iter()
                .map(|b| b.trim().to_string())
                .filter(|b| !b.is_empty())
                .collect(),
        },
        None => Comms::default(),
    };
    // Global provider definitions (STUDIO-984). Rhapsody-only and purely additive: an absent
    // `providers:` block decodes to an empty map, so a config that never writes one is byte-identical
    // to a daemon built before this existed. The map key is the provider id and is copied onto the
    // definition; canonical-syntax and ceiling checks run in `validate`.
    let providers = r
        .providers
        .into_iter()
        .map(|(id, rp)| {
            let def = decode_provider(rp);
            (id.clone(), ProviderDefinition { id, ..def })
        })
        .collect();

    Ok(Config {
        github,
        tracker,
        polling,
        workspace,
        hooks,
        agent,
        codex,
        claude,
        opencode,
        server,
        logging,
        otel,
        mcp,
        storage,
        repo: r.repo,
        projects,
        prompt_template: def.prompt_template.clone(),
        prompt_file: r.prompt_file,
        // WorkflowDir is set in Resolve (C4); WorkflowPath is stamped by the orchestrator.
        workflow_dir: String::new(),
        workflow_path: String::new(),
        git_flow: r.git_flow,
        workspace_mode: r.workspace_mode,
        // pr_label defaults to "rhapsody" so the post-run labeler is on by default but tunable.
        // Rhapsody-only divergence from Go's "symphony" default (AIE-301): the GitHub PR label now
        // carries the Rust daemon's product name. Not part of the effective-config wire view, so no
        // byte-parity golden is affected.
        pr_label: or_str(r.pr_label, "rhapsody"),
        budgets,
        prices: r.prices.into_iter().collect(),
        limits,
        scratch,
        docker_cleanup,
        review,
        notify,
        comms,
        providers,
    })
}

/// Maps one raw project entry to a typed [`Project`] (Go `decodeProject`). Override fields are
/// preserved verbatim (nil/None ⇒ inherit) with no defaults applied, except per-project hook
/// timeout which defaults like the top level.
fn decode_project(rp: RawProject) -> Project {
    // An all-empty `claude: {}` block decodes to a non-nil zero override; Go normalizes it to
    // absent so the first Encode is already canonical and the on-disk shape is save-stable
    // (INF-224). `Option::filter` drops the empty override to None, mirroring that.
    let claude = rp
        .claude
        .filter(|c| !raw_claude_override_is_empty(c))
        .map(|c| ClaudeOverride {
            command: c.command,
            model: c.model,
            effort: c.effort,
            permission_mode: c.permission_mode,
            allowed_tools: c.allowed_tools,
            disallowed_tools: c.disallowed_tools,
            mcp_config: c.mcp_config,
            setting_sources: c.setting_sources,
            add_dirs: c.add_dirs,
            turn_timeout_ms: c.turn_timeout_ms,
            read_timeout_ms: c.read_timeout_ms,
            stall_timeout_ms: c.stall_timeout_ms,
            extra_args: c.extra_args,
            billing_guard: c.billing_guard,
            ultracode: c.ultracode,
        });

    let hooks = rp.hooks.map(|h| Hooks {
        after_create: h.after_create,
        before_run: h.before_run,
        after_run: h.after_run,
        before_remove: h.before_remove,
        timeout_ms: or_int(h.timeout_ms, 60000),
    });

    Project {
        review: rp.review,
        name: rp.name,
        repo: rp.repo,
        slugs: rp.slugs,
        active_states: rp.active_states,
        terminal_states: rp.terminal_states,
        canceled_states: rp.canceled_states,
        review_states: rp.review_states,
        prompt: rp.prompt,
        prompt_file: rp.prompt_file,
        claude,
        hooks,
        max_concurrent_agents: rp.max_concurrent_agents,
        milestone: rp.milestone,
        labels: rp.labels,
        capabilities: rp.capabilities,
        git_flow: rp.git_flow,
        workspace_mode: rp.workspace_mode,
        dependency_mode: rp.dependency_mode,
        dep_mode_prompt_file: rp.dep_mode_prompt_file,
        claim_mode: rp.claim_mode,
        // Mapped verbatim (empty ⇒ inherit) so the overlay applies the inherit-vs-set distinction.
        promote_from_states: rp.promote_from_states,
        // Mapped verbatim (None preserved) so the enabled default is applied at resolve time.
        enabled: rp.enabled,
        landing: rp.landing,
        // Per-project provider definitions (STUDIO-984): mapped verbatim (empty ⇒ inherit).
        providers: rp
            .providers
            .into_iter()
            .map(|(id, rp)| {
                let def = decode_provider(rp);
                (id.clone(), ProviderDefinition { id, ..def })
            })
            .collect(),
        // Per-project 1Password binding (STUDIO-1584): an id, mapped verbatim. An empty string is
        // normalized to `None` (unset) so the effective overlay's "presence wins" rule is exact.
        onepassword: rp.onepassword.filter(|s| !s.is_empty()),
    }
}

/// Maps one raw provider definition to its typed form (STUDIO-984). All defaults are materialized
/// here — `allow_insecure_http` false, the credential source verbatim (validated later), and the V1
/// broker-limits default column — so the typed definition is complete without a second defaulting
/// stage. The capability lifetime is the one field carried as an `Option`: `None` means "derive
/// `min(1h, deadline)` at read time", so an operator's explicit value equal to today's derived default
/// is not confused with an absent one (jimmy round-6, N1). The `id` is stamped by the caller from the
/// map key.
fn decode_provider(rp: RawProviderDefinition) -> ProviderDefinition {
    ProviderDefinition {
        id: String::new(),
        protocol: rp.protocol,
        display_name: rp.display_name,
        base_url: rp.base_url,
        allow_insecure_http: or_bool(rp.allow_insecure_http, false),
        credential: rp
            .credential
            .map(|c| CredentialSource { source: c.source })
            .unwrap_or_default(),
        broker_limits: decode_broker_limits(rp.broker_limits),
    }
}

/// Materializes the V1 broker-limits default column (`provider-broker-design.md` §8.1) over an
/// optional raw block. An explicit value — including an explicit `0` — is carried verbatim and
/// validated later, so a zero is refused rather than silently defaulted away. The capability lifetime
/// stays `Option`: `None` means the V1 derived default `min(1h, deadline)` is applied when the value is
/// read or validated, which keeps "explicitly set" distinguishable from "equals today's default".
fn decode_broker_limits(raw: Option<RawBrokerLimits>) -> BrokerLimits {
    let d = BrokerLimits::default();
    let Some(r) = raw else {
        return d;
    };
    BrokerLimits {
        forwarded_requests_per_turn: r
            .forwarded_requests_per_turn
            .unwrap_or(d.forwarded_requests_per_turn),
        denied_requests_before_revocation: r
            .denied_requests_before_revocation
            .unwrap_or(d.denied_requests_before_revocation),
        concurrent_upstream_requests_per_turn: r
            .concurrent_upstream_requests_per_turn
            .unwrap_or(d.concurrent_upstream_requests_per_turn),
        json_request_bytes: r.json_request_bytes.unwrap_or(d.json_request_bytes),
        aggregate_request_bytes_per_turn: r
            .aggregate_request_bytes_per_turn
            .unwrap_or(d.aggregate_request_bytes_per_turn),
        response_bytes_per_request: r
            .response_bytes_per_request
            .unwrap_or(d.response_bytes_per_request),
        aggregate_response_bytes_per_turn: r
            .aggregate_response_bytes_per_turn
            .unwrap_or(d.aggregate_response_bytes_per_turn),
        requested_output_tokens_per_request: r
            .requested_output_tokens_per_request
            .unwrap_or(d.requested_output_tokens_per_request),
        reserved_token_units_per_turn: r
            .reserved_token_units_per_turn
            .unwrap_or(d.reserved_token_units_per_turn),
        reserved_token_units_per_session: r
            .reserved_token_units_per_session
            .unwrap_or(d.reserved_token_units_per_session),
        capability_lifetime_ms: r.capability_lifetime_ms,
        max_reserved_token_units_per_utc_day: r.max_reserved_token_units_per_utc_day,
    }
}

/// Reports whether an override carries no settings — every pointer None, every slice empty
/// (Go `rawClaudeOverrideIsEmpty`, minus its nil short-circuit which `Option::filter` handles).
fn raw_claude_override_is_empty(c: &RawClaudeOverride) -> bool {
    c.command.is_none()
        && c.model.is_none()
        && c.effort.is_none()
        && c.permission_mode.is_none()
        && c.allowed_tools.is_none()
        && c.disallowed_tools.is_none()
        && c.mcp_config.is_none()
        && c.setting_sources.is_none()
        && c.add_dirs.is_empty()
        && c.turn_timeout_ms.is_none()
        && c.read_timeout_ms.is_none()
        && c.stall_timeout_ms.is_none()
        && c.extra_args.is_empty()
        && c.billing_guard.is_none()
        && c.ultracode.is_none()
}

/// Go `orStr`: the default when `v` is empty, else `v` verbatim.
fn or_str(v: String, def: &str) -> String {
    if v.is_empty() { def.to_string() } else { v }
}

/// Go `orInt`: the default when the pointer is unset, else `*p` — an explicit `0` survives.
fn or_int(p: Option<i64>, def: i64) -> i64 {
    p.unwrap_or(def)
}

/// Go `*orBoolPtr(p, def)`: the default when the pointer is unset, else the explicit bool.
fn or_bool(p: Option<bool>, def: bool) -> bool {
    p.unwrap_or(def)
}

/// Go `orSlice`: the default when `v` is empty (len 0), else `v` verbatim.
fn or_slice(v: Vec<String>, def: Vec<String>) -> Vec<String> {
    if v.is_empty() { def } else { v }
}

/// Go `parseOptionalDuration`: an empty (trimmed) value is zero (the orchestrator materializes a
/// default later); a malformed value is a decode error, wrapped as `workflow_parse_error` and
/// labeled with the field name so the config API can surface it (INF-477).
fn parse_optional_duration(v: &str, field: &str) -> Result<Duration, ConfigError> {
    if v.trim().is_empty() {
        return Ok(Duration::nanoseconds(0));
    }
    parse_go_duration(v).map_err(|e| ConfigError::Parse(format!("{field}: {e}")))
}

/// Go `normalizeStateMap`: lowercase keys, keep only positive-integer values (upstream §5.3.5).
fn normalize_state_map(input: HashMap<String, Value>) -> HashMap<String, i64> {
    let mut out = HashMap::new();
    for (k, v) in input {
        match as_int(&v) {
            Some(n) if n > 0 => {
                out.insert(normalize_state(&k), n);
            }
            _ => {}
        }
    }
    out
}

/// Go `asInt`: an int-typed YAML value, or a whole-number float, else None. A non-numeric value
/// (string/bool) yields None. Uses a fractional-part test (never a float `==`) for the float case.
fn as_int(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    let f = v.as_f64()?;
    if f.is_finite() && f.fract().abs() < f64::EPSILON {
        Some(f as i64)
    } else {
        None
    }
}

/// Faithful port of Go `time.ParseDuration`: an optionally-signed sequence of decimal numbers,
/// each with an optional fraction and a required unit (`ns`, `us`/`µs`/`μs`, `ms`, `s`, `m`, `h`).
/// `"0"` is the only unitless form. Overflow (past `1<<63` ns) is an error, as in Go. The returned
/// [`Duration`] is nanosecond-exact; a leading `-` yields a negative duration.
pub(crate) fn parse_go_duration(orig: &str) -> Result<Duration, String> {
    const MAX: u64 = 1u64 << 63;
    let invalid = || format!("time: invalid duration \"{orig}\"");
    let b = orig.as_bytes();
    let mut i = 0usize;

    let mut neg = false;
    if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
        neg = b[i] == b'-';
        i += 1;
    }
    // Special case: "0" (with any leading sign already consumed) parses to zero with no unit.
    if &orig[i..] == "0" {
        return Ok(Duration::nanoseconds(0));
    }
    if i >= b.len() {
        return Err(invalid());
    }

    let mut total: u64 = 0; // nanoseconds
    while i < b.len() {
        // Each term must open with a digit or '.'.
        if !(b[i] == b'.' || b[i].is_ascii_digit()) {
            return Err(invalid());
        }
        // Integer part.
        let int_start = i;
        let (v_int, ni) = leading_int(b, i).map_err(|()| invalid())?;
        i = ni;
        let pre = i != int_start;

        // Fraction part.
        let mut frac: u64 = 0;
        let mut scale: f64 = 1.0;
        let mut post = false;
        if i < b.len() && b[i] == b'.' {
            i += 1;
            let frac_start = i;
            let (f, sc, ni) = leading_fraction(b, i);
            frac = f;
            scale = sc;
            i = ni;
            post = i != frac_start;
        }
        if !pre && !post {
            return Err(invalid());
        }

        // Unit: run of non-digit, non-'.' bytes (may be the multi-byte µs).
        let unit_start = i;
        while i < b.len() && !(b[i] == b'.' || b[i].is_ascii_digit()) {
            i += 1;
        }
        if i == unit_start {
            return Err(format!("time: missing unit in duration \"{orig}\""));
        }
        let unit_str = &orig[unit_start..i];
        let unit = unit_ns(unit_str)
            .ok_or_else(|| format!("time: unknown unit \"{unit_str}\" in duration \"{orig}\""))?;

        if v_int > MAX / unit {
            return Err(invalid());
        }
        let mut v = v_int * unit;
        if frac > 0 {
            // v += f * (unit / scale)
            let add = (frac as f64 * (unit as f64 / scale)) as u64;
            v = v.checked_add(add).ok_or_else(invalid)?;
            if v > MAX {
                return Err(invalid());
            }
        }
        total = total.checked_add(v).ok_or_else(invalid)?;
        if total > MAX {
            return Err(invalid());
        }
    }

    if neg {
        // total <= MAX; -(MAX) as i64 is i64::MIN, exactly Go's -Duration(1<<63).
        return Ok(Duration::nanoseconds(-(total as i128) as i64));
    }
    if total > MAX - 1 {
        return Err(invalid());
    }
    Ok(Duration::nanoseconds(total as i64))
}

/// Nanoseconds per unit for [`parse_go_duration`] (Go `unitMap`).
fn unit_ns(u: &str) -> Option<u64> {
    match u {
        "ns" => Some(1),
        "us" | "µs" | "μs" => Some(1_000),
        "ms" => Some(1_000_000),
        "s" => Some(1_000_000_000),
        "m" => Some(60_000_000_000),
        "h" => Some(3_600_000_000_000),
        _ => None,
    }
}

/// Go `leadingInt`: consume a run of ASCII digits into a `u64`, erroring on overflow past `1<<63`.
fn leading_int(b: &[u8], mut i: usize) -> Result<(u64, usize), ()> {
    const MAX: u64 = 1u64 << 63;
    let mut x: u64 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        if x > MAX / 10 {
            return Err(());
        }
        x = x * 10 + u64::from(b[i] - b'0');
        if x > MAX {
            return Err(());
        }
        i += 1;
    }
    Ok((x, i))
}

/// Go `leadingFraction`: consume a run of ASCII digits as a fraction, tracking the power-of-ten
/// scale; digits past overflow are dropped (they cannot affect the result), matching Go.
fn leading_fraction(b: &[u8], mut i: usize) -> (u64, f64, usize) {
    const MAX: u64 = 1u64 << 63;
    let mut x: u64 = 0;
    let mut scale: f64 = 1.0;
    let mut overflow = false;
    while i < b.len() && b[i].is_ascii_digit() {
        if overflow {
            i += 1;
            continue;
        }
        if x > (MAX - 1) / 10 {
            overflow = true;
            i += 1;
            continue;
        }
        let y = x * 10 + u64::from(b[i] - b'0');
        if y > MAX {
            overflow = true;
            i += 1;
            continue;
        }
        x = y;
        scale *= 10.0;
        i += 1;
    }
    (x, scale, i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::YamlMap;

    /// Build a [`Definition`] from a YAML front-matter string + prompt body, then decode it.
    /// The front matter is parsed into the same `YamlMap` the workflow loader produces, so this
    /// exercises the identical path the daemon takes (`workflow::load` → `decode`). Mirrors the Go
    /// `decode`/`decodeMap` test helpers, which pass an equivalent `map[string]any`.
    fn decode_yaml(front: &str, prompt: &str) -> Config {
        let config: YamlMap = if front.trim().is_empty() {
            YamlMap::new()
        } else {
            serde_yaml_ng::from_str(front).expect("test front matter must parse")
        };
        let def = Definition {
            config,
            prompt_template: prompt.to_string(),
        };
        decode(&def).expect("decode should succeed")
    }

    /// Like [`decode_yaml`] but returns the error, for the provider-shape refusals.
    fn try_decode_yaml(front: &str, prompt: &str) -> Result<Config, crate::decode::ConfigError> {
        let config: YamlMap = if front.trim().is_empty() {
            YamlMap::new()
        } else {
            serde_yaml_ng::from_str(front).expect("test front matter must parse")
        };
        decode(&Definition {
            config,
            prompt_template: prompt.to_string(),
        })
    }

    // MUTATION GUARD (STUDIO-984 review, sol): `credential.value` must be unrepresentable, not merely
    // unvalidated. `.` is a permissive flaw: without `deny_unknown_fields` a provider carrying
    // `credential: {source: keychain, value: sk-…}` decodes, and `effective_json::render` echoes the
    // raw front matter, publishing the secret in `GET /api/v1/config`. The same holds for an unknown
    // key on the provider block or the broker-limits block. All three must REFUSE at decode.
    #[test]
    fn provider_blocks_reject_unknown_secret_bearing_fields() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: tok\n",
            "agent:\n  backend: opencode\n  provider: fireworks\n  model: m\n",
        );
        let with_credential_value = format!(
            "{front}providers:\n  fireworks:\n    protocol: openai-compatible\n    base_url: https://api.example/v1\n    credential:\n      source: keychain\n      value: sk-review-probe\n"
        );
        assert!(
            try_decode_yaml(&with_credential_value, "body").is_err(),
            "a credential value must be refused, not silently ignored"
        );
        let with_provider_key = format!(
            "{front}providers:\n  fireworks:\n    protocol: openai-compatible\n    base_url: https://api.example/v1\n    api_key: sk-review-probe\n"
        );
        assert!(
            try_decode_yaml(&with_provider_key, "body").is_err(),
            "an unknown secret-bearing provider key must be refused"
        );
        let with_limit_key = format!(
            "{front}providers:\n  fireworks:\n    protocol: openai-compatible\n    base_url: https://api.example/v1\n    broker_limits:\n      api_key: sk-review-probe\n"
        );
        assert!(
            try_decode_yaml(&with_limit_key, "body").is_err(),
            "an unknown secret-bearing broker-limits key must be refused"
        );
        // The supported shape still decodes, so the refusal is not over-broad.
        let good = format!(
            "{front}providers:\n  fireworks:\n    protocol: openai-compatible\n    base_url: https://api.example/v1\n    credential:\n      source: keychain\n"
        );
        assert!(try_decode_yaml(&good, "body").is_ok());
    }

    // ---- config_test.go mirrors ----

    // Mirrors Go `TestDecodeAppliesDefaults`.
    #[test]
    fn decode_applies_defaults() {
        let c = decode_yaml("", "body");
        assert_eq!(c.polling.interval_ms, 30000);
        assert_eq!(
            c.polling.pr_state_interval_ms, DEFAULT_PR_STATE_INTERVAL_MS,
            "STUDIO-974: an install that never writes the key keeps the default watcher clock"
        );
        assert_eq!(c.agent.max_concurrent_agents, 10);
        assert_eq!(
            c.agent.max_concurrent_reviews, None,
            "STUDIO-950: an install that never writes the key keeps the shared review budget"
        );
        assert_eq!(
            c.agent.max_run_tokens, 0,
            "STUDIO-967: an unset per-run token ceiling is unlimited, never a finite default"
        );
        assert_eq!(c.agent.max_turns, 20);
        assert_eq!(c.agent.max_retry_backoff_ms, 300000);
        assert_eq!(c.agent.handoff_drain_grace_ms, 10000);
        assert_eq!(c.agent.backend, "claude");
        assert_eq!(c.hooks.timeout_ms, 60000);
        assert_eq!(c.tracker.endpoint, "https://api.linear.app/graphql");
        assert_eq!(c.tracker.active_states.len(), 2);
        assert_eq!(c.tracker.active_states[0], "Todo");
        assert_eq!(c.tracker.terminal_states.len(), 5);
        assert_eq!(c.tracker.canceled_states.len(), 3);
        assert_eq!(c.tracker.canceled_states[0], "Cancelled");
        assert_eq!(c.claude.command, "claude");
        assert_eq!(c.codex.command, "codex app-server");
        assert_eq!(c.prompt_template, "body");
    }

    // STUDIO-950: `agent.max_concurrent_reviews` is optional and Rhapsody-only. Absent ⇒ `None`
    // (the shared budget); present ⇒ carried verbatim, including a zero the reader normalizes away.
    #[test]
    fn decode_max_concurrent_reviews_is_optional_and_verbatim() {
        let c = decode_yaml("agent:\n  max_concurrent_reviews: 2\n", "body");
        assert_eq!(c.agent.max_concurrent_reviews, Some(2));

        let explicit_zero = decode_yaml("agent:\n  max_concurrent_reviews: 0\n", "body");
        assert_eq!(
            explicit_zero.agent.max_concurrent_reviews,
            Some(0),
            "decode keeps the raw value; `Effective` normalizes ≤ 0 to unset"
        );

        let absent = decode_yaml("agent:\n  max_concurrent_agents: 4\n", "body");
        assert_eq!(absent.agent.max_concurrent_reviews, None);
    }

    // STUDIO-967: `agent.max_run_tokens` is Rhapsody-only and `0 = unlimited`. Absent ⇒ 0 (bound
    // nothing); present ⇒ carried verbatim, including a negative the reader also treats as unset.
    #[test]
    fn decode_max_run_tokens_defaults_to_zero_and_is_verbatim() {
        assert_eq!(
            decode_yaml("", "body").agent.max_run_tokens,
            0,
            "absent ⇒ 0"
        );

        let c = decode_yaml("agent:\n  max_run_tokens: 2500000\n", "body");
        assert_eq!(
            c.agent.max_run_tokens, 2_500_000,
            "an explicit ceiling is carried verbatim"
        );

        let explicit_zero = decode_yaml("agent:\n  max_run_tokens: 0\n", "body");
        assert_eq!(
            explicit_zero.agent.max_run_tokens, 0,
            "an explicit 0 is the same unlimited key"
        );

        let negative = decode_yaml("agent:\n  max_run_tokens: -5\n", "body");
        assert_eq!(
            negative.agent.max_run_tokens, -5,
            "decode is verbatim; the reader treats a non-positive value as unlimited"
        );
    }

    #[test]
    fn credential_canary_interval_defaults_and_requires_positive_milliseconds() {
        assert_eq!(
            decode_yaml("", "body").agent.credential_canary_interval_ms,
            1_800_000
        );
        assert_eq!(
            decode_yaml("agent:\n  credential_canary_interval_ms: 60000\n", "body")
                .agent
                .credential_canary_interval_ms,
            60_000
        );
        for value in ["0", "-1"] {
            assert!(
                try_decode_yaml(
                    &format!("agent:\n  credential_canary_interval_ms: {value}\n"),
                    "body"
                )
                .unwrap_err()
                .to_string()
                .contains("agent.credential_canary_interval_ms")
            );
        }
    }

    #[test]
    fn decode_stall_cpu_threshold_defaults_and_rejects_invalid_fractions() {
        assert_eq!(decode_yaml("", "body").agent.stall_cpu_threshold, 0.05);
        for value in ["0.2", "1"] {
            let yaml = format!("agent:\n  stall_cpu_threshold: {value}\n");
            assert_eq!(
                decode_yaml(&yaml, "body").agent.stall_cpu_threshold,
                value.parse::<f64>().unwrap()
            );
        }
        for value in ["0", "-0.1", "1.01", ".nan", ".inf"] {
            let yaml = format!("agent:\n  stall_cpu_threshold: {value}\n");
            let err = try_decode_yaml(&yaml, "body").unwrap_err();
            assert!(
                err.to_string().contains("agent.stall_cpu_threshold"),
                "{value}: {err}"
            );
        }
    }

    #[test]
    fn decode_claude_result_grace_defaults_overrides_and_rejects_nonpositive() {
        assert_eq!(decode_yaml("", "body").claude.result_grace_ms, 30000);
        assert_eq!(
            decode_yaml("claude:\n  result_grace_ms: 200\n", "body")
                .claude
                .result_grace_ms,
            200
        );
        for value in [0, -1] {
            let yaml = format!("claude:\n  result_grace_ms: {value}\n");
            let err =
                try_decode_yaml(&yaml, "body").expect_err("nonpositive exit grace must be refused");
            assert!(err.to_string().contains("claude.result_grace_ms"));
        }
    }

    // STUDIO-974: the PR-state watcher's clock is a Rhapsody-only key beside `polling.interval_ms`.
    // Defaulted to `DEFAULT_PR_STATE_INTERVAL_MS` (15s; the conditional transport retires the
    // historical 120s rate-limit argument) and carried verbatim when set. The engine's hot-reload
    // mirror reads this value.
    #[test]
    fn decode_pr_state_interval_defaults_to_15s_and_takes_an_explicit_value() {
        // Pin the LITERAL, not the constant: asserting `== DEFAULT_PR_STATE_INTERVAL_MS` here would
        // hold for any default the constant is later changed to, which is no test at all. The
        // literal is what the ticket's mutation discipline protects.
        assert_eq!(decode_yaml("", "body").polling.pr_state_interval_ms, 15_000);
        assert_eq!(DEFAULT_PR_STATE_INTERVAL_MS, 15_000);
        assert_eq!(
            decode_yaml("polling:\n  pr_state_interval_ms: 10000\n", "body")
                .polling
                .pr_state_interval_ms,
            10000
        );
    }

    // Mirrors Go `TestDecodeCanceledStates`.
    #[test]
    fn decode_canceled_states() {
        let c = decode_yaml(
            "tracker:\n  project_slug: p\n  canceled_states:\n    - \"Won't Do\"\n    - Obsolete\n",
            "body",
        );
        assert_eq!(c.tracker.canceled_states.len(), 2);
        assert_eq!(c.tracker.canceled_states[0], "Won't Do");
        // Absent/empty falls back to the default (orSlice semantics).
        let none = decode_yaml("tracker:\n  project_slug: p\n", "body");
        assert_eq!(none.tracker.canceled_states.len(), 3);
    }

    // Mirrors Go `TestDecodeMilestone`.
    #[test]
    fn decode_milestone() {
        let c = decode_yaml("tracker:\n  project_slug: p\n  milestone: v2.0\n", "body");
        assert_eq!(c.tracker.milestone, "v2.0");
        let none = decode_yaml("tracker:\n  project_slug: p\n", "body");
        assert_eq!(none.tracker.milestone, "");
    }

    // Mirrors Go `TestDecodeOverridesAndPerStateNormalization`.
    #[test]
    fn decode_overrides_and_per_state_normalization() {
        let front = "polling:\n  interval_ms: 5000\nagent:\n  backend: claude\n  max_concurrent_agents: 3\n  max_concurrent_agents_by_state:\n    In Progress: 2\n    Bad: 0\n    AlsoBad: x\n";
        let c = decode_yaml(front, "");
        assert_eq!(c.polling.interval_ms, 5000);
        assert_eq!(c.agent.max_concurrent_agents, 3);
        assert_eq!(
            c.agent.max_concurrent_agents_by_state.get("in progress"),
            Some(&2)
        );
        assert!(
            !c.agent.max_concurrent_agents_by_state.contains_key("bad"),
            "non-positive per-state entry should be ignored"
        );
        assert!(
            !c.agent
                .max_concurrent_agents_by_state
                .contains_key("alsobad"),
            "non-numeric per-state entry should be ignored"
        );
    }

    // Mirrors Go `TestDecodeClaudeExtraArgs`.
    #[test]
    fn decode_claude_extra_args() {
        let c = decode_yaml(
            "claude:\n  extra_args:\n    - \"--settings\"\n    - '{\"ultracode\": true}'\n",
            "",
        );
        assert_eq!(c.claude.extra_args.len(), 2);
        assert_eq!(c.claude.extra_args[0], "--settings");
        assert_eq!(c.claude.extra_args[1], "{\"ultracode\": true}");
    }

    // Mirrors Go `TestDecodeClaudeNewKnobs`.
    #[test]
    fn decode_claude_new_knobs() {
        let c = decode_yaml(
            "claude:\n  effort: xhigh\n  disallowed_tools: WebFetch,Bash\n  setting_sources: project\n  add_dirs:\n    - /a\n    - /b\n",
            "",
        );
        assert_eq!(c.claude.effort, "xhigh");
        assert_eq!(c.claude.disallowed_tools, "WebFetch,Bash");
        assert_eq!(c.claude.setting_sources, "project");
        assert_eq!(c.claude.add_dirs.len(), 2);
        assert_eq!(c.claude.add_dirs[0], "/a");
        assert_eq!(c.claude.add_dirs[1], "/b");
    }

    // Mirrors Go `TestDecodeClaudeNewKnobsDefaultsEmpty`.
    #[test]
    fn decode_claude_new_knobs_defaults_empty() {
        let c = decode_yaml("", "");
        assert_eq!(c.claude.effort, "");
        assert_eq!(c.claude.disallowed_tools, "");
        assert_eq!(c.claude.setting_sources, "");
        assert!(c.claude.add_dirs.is_empty());
    }

    // Mirrors Go `TestDecodeBillingGuardDefaultsTrue`.
    #[test]
    fn decode_billing_guard_defaults_true() {
        let c = decode_yaml("", "");
        assert_eq!(
            c.claude.billing_guard,
            Some(true),
            "BillingGuard absent should default to Some(true)"
        );
    }

    // Mirrors Go `TestDecodeBillingGuardExplicitFalse`.
    #[test]
    fn decode_billing_guard_explicit_false() {
        let c = decode_yaml("claude:\n  billing_guard: false\n", "");
        assert_eq!(c.claude.billing_guard, Some(false));
    }

    // Mirrors Go `TestDecodeBillingGuardExplicitTrue`.
    #[test]
    fn decode_billing_guard_explicit_true() {
        let c = decode_yaml("claude:\n  billing_guard: true\n", "");
        assert_eq!(c.claude.billing_guard, Some(true));
    }

    // Mirrors Go `TestDecodeUltracodeDefaultsFalse`.
    #[test]
    fn decode_ultracode_defaults_false() {
        let c = decode_yaml("", "");
        assert!(
            !c.claude.ultracode,
            "ultracode absent should default to false"
        );
    }

    // Mirrors Go `TestDecodeUltracodeExplicitTrue`.
    #[test]
    fn decode_ultracode_explicit_true() {
        let c = decode_yaml("claude:\n  ultracode: true\n", "");
        assert!(c.claude.ultracode);
    }

    // Mirrors Go `TestDecodeUltracodeExplicitFalse`.
    #[test]
    fn decode_ultracode_explicit_false() {
        let c = decode_yaml("claude:\n  ultracode: false\n", "");
        assert!(!c.claude.ultracode);
    }

    // Mirrors Go `TestDecodeLoggingDefault`, but asserts Rhapsody's ~/.rhapsody/logs default — the
    // TRA-238 divergence from Go v0.4.0's ~/.symphony/logs.
    #[test]
    fn decode_logging_default() {
        let c = decode_yaml("", "body");
        assert_eq!(c.logging.dir, "~/.rhapsody/logs");
    }

    // Mirrors Go `TestDecodeLoggingOverride`.
    #[test]
    fn decode_logging_override() {
        let c = decode_yaml("logging:\n  dir: /var/log/symphony\n", "");
        assert_eq!(c.logging.dir, "/var/log/symphony");
    }

    // STUDIO-957: per-provider daily budgets. Rhapsody-only, and the unset case is load-bearing —
    // an absent `budgets:` block decodes to an empty map, which every budget gate reads as unlimited.
    #[test]
    fn decode_budgets_default_empty_and_parse() {
        let unset = decode_yaml("tracker:\n  kind: linear\n", "body");
        assert!(
            unset.budgets.is_empty(),
            "no budgets: block ⇒ empty map ⇒ unlimited"
        );

        let c = decode_yaml(
            "budgets:\n  anthropic:\n    daily_tokens: 200000000\n  fireworks-ai:\n    daily_tokens: 0\n",
            "body",
        );
        assert_eq!(c.budgets["anthropic"].daily_tokens, 200_000_000);
        assert_eq!(
            c.budgets["fireworks-ai"].daily_tokens, 0,
            "0 is a configured UNLIMITED, kept distinct from unset only by presence"
        );

        // An entry with no daily_tokens still lands as 0 (unlimited) rather than failing.
        let c = decode_yaml("budgets:\n  openai: {}\n", "body");
        assert_eq!(c.budgets["openai"].daily_tokens, 0);
    }

    // STUDIO-1026: per-TICKET provider caps sit beside the daily cap, and the unset case is
    // load-bearing — absent (or 0) means unlimited, byte-identical to before the key existed.
    #[test]
    fn decode_budgets_per_ticket_defaults_zero_and_parses() {
        let unset = decode_yaml("budgets:\n  anthropic:\n    daily_tokens: 200\n", "body");
        assert_eq!(
            unset.budgets["anthropic"].per_ticket, 0,
            "an entry with no per_ticket is unlimited"
        );

        let c = decode_yaml(
            "budgets:\n  anthropic:\n    daily_tokens: 200000000\n    per_ticket: 30000000\n  fireworks-ai:\n    per_ticket: 0\n",
            "body",
        );
        assert_eq!(c.budgets["anthropic"].per_ticket, 30_000_000);
        assert_eq!(
            c.budgets["fireworks-ai"].per_ticket, 0,
            "0 is a configured UNLIMITED, kept distinct from unset only by presence"
        );
    }

    // STUDIO-1026: the `notify:` channels. Rhapsody-only, and the unset case is load-bearing — an
    // absent block leaves every channel off, byte-identical to a daemon built before the key.
    #[test]
    fn decode_notify_defaults_off_and_parses() {
        let unset = decode_yaml("tracker:\n  kind: linear\n", "body");
        assert_eq!(unset.notify, Notify::default());
        assert!(
            !unset.notify.macos && unset.notify.webhook.is_empty() && unset.notify.ntfy.is_empty()
        );

        let c = decode_yaml(
            "notify:\n  macos: true\n  webhook: https://example.test/hook\n  ntfy: rhapsody-alerts\n",
            "body",
        );
        assert!(c.notify.macos);
        assert_eq!(c.notify.webhook, "https://example.test/hook");
        assert_eq!(c.notify.ntfy, "rhapsody-alerts");
    }

    // STUDIO-1026: an explicit `notify: {}` (or `macos: false`) is off, not a parse error.
    #[test]
    fn decode_notify_explicit_empty_is_off() {
        let c = decode_yaml("notify: {}\n", "body");
        assert_eq!(c.notify, Notify::default());
    }

    // STUDIO-1504: `notify.backend` decodes verbatim, and an absent one leaves the empty inherit
    // state that the legacy keys resolve from.
    #[test]
    fn decode_notify_backend_parses_and_defaults_empty() {
        let unset = decode_yaml("tracker:\n  kind: linear\n", "body");
        assert_eq!(unset.notify.backend, "");

        let c = decode_yaml(
            "notify:\n  backend: ntfy\n  ntfy: rhapsody-alerts\n",
            "body",
        );
        assert_eq!(c.notify.backend, "ntfy");
        assert_eq!(c.notify.ntfy, "rhapsody-alerts");
    }

    // STUDIO-1504: the named backend resolves explicitly, inherits from the legacy keys in a fixed
    // order, and defaults to `none` — the introspection value plus its origin.
    #[test]
    fn notify_backend_resolves_with_origin() {
        use crate::notify::NotifyOrigin;

        let explicit = decode_yaml("notify:\n  backend: macos\n  ntfy: topic\n", "body");
        let r = explicit.notify.resolve_backend();
        assert_eq!(r.backend, "macos");
        assert_eq!(r.origin, NotifyOrigin::Explicit);
        assert!(r.is_implemented() && r.is_recognized());

        let ntfy = decode_yaml("notify:\n  macos: true\n  ntfy: topic\n", "body");
        let r = ntfy.notify.resolve_backend();
        assert_eq!(r.backend, "ntfy", "ntfy is the first inherited key");
        assert_eq!(r.origin, NotifyOrigin::Derived("notify.ntfy"));

        let macos = decode_yaml("notify:\n  macos: true\n", "body");
        assert_eq!(macos.notify.resolve_backend().backend, "macos");

        let webhook = decode_yaml("notify:\n  webhook: https://example.test/hook\n", "body");
        assert_eq!(webhook.notify.resolve_backend().backend, "webhook");

        let none = decode_yaml("notify: {}\n", "body");
        let r = none.notify.resolve_backend();
        assert_eq!(r.backend, "none");
        assert_eq!(r.origin, NotifyOrigin::Default);
    }

    // STUDIO-1503: the `comms:` block decodes verbatim, and an absent one leaves the empty INHERIT
    // default — so a workflow that never writes it decodes byte-identically to before.
    #[test]
    fn decode_comms_defaults_empty_and_parses() {
        let unset = decode_yaml("tracker:\n  kind: linear\n", "body");
        assert!(unset.comms.backends.is_empty());

        let c = decode_yaml("comms:\n  backends:\n    - github\n    - linear\n", "body");
        assert_eq!(c.comms.backends, vec!["github", "linear"]);
    }

    // Blank entries are dropped, so a stray `- ""` cannot resolve to a backend the daemon would
    // then warn about.
    #[test]
    fn decode_comms_drops_blank_entries() {
        let c = decode_yaml(
            "comms:\n  backends:\n    - github\n    - \"  \"\n    - linear\n",
            "body",
        );
        assert_eq!(c.comms.backends, vec!["github", "linear"]);
    }

    // STUDIO-1503: an explicit `comms.backends` wins in order; otherwise the sources the rest of
    // the config implies are inherited (github from `tracker.github_summons`, linear from
    // `tracker.kind`), and neither derives the default `none`.
    #[test]
    fn comms_backends_resolve_with_origin() {
        use crate::comms::CommsOrigin;

        let explicit = decode_yaml(
            "tracker:\n  kind: linear\n  github_summons: true\ncomms:\n  backends:\n    - buzz\n",
            "body",
        );
        let r = explicit.resolve_comms();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].backend, "buzz");
        assert_eq!(r[0].origin, CommsOrigin::Explicit);
        assert!(r[0].is_recognized() && !r[0].is_implemented());

        let both = decode_yaml("tracker:\n  kind: linear\n  github_summons: true\n", "body");
        let r = both.resolve_comms();
        let names: Vec<&str> = r.iter().map(|x| x.backend.as_str()).collect();
        assert_eq!(names, vec!["github", "linear"]);
        assert_eq!(r[0].origin, CommsOrigin::Derived("tracker.github_summons"));
        assert_eq!(r[1].origin, CommsOrigin::Derived("tracker.kind"));

        let linear_only = decode_yaml("tracker:\n  kind: linear\n", "body");
        let r = linear_only.resolve_comms();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].backend, "linear");
        assert_eq!(r[0].origin, CommsOrigin::Derived("tracker.kind"));

        let neither = decode_yaml("tracker:\n  kind: file\n", "body");
        let r = neither.resolve_comms();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].backend, "none");
        assert_eq!(r[0].origin, CommsOrigin::Default);
    }

    // Mirrors Go `TestDecodeOtelDefaults`.
    #[test]
    fn decode_otel_defaults() {
        let c = decode_yaml("", "body");
        assert!(
            c.otel.enabled,
            "otel should default ON with no otel block (INF-442)"
        );
        assert_eq!(c.otel.endpoint, DEFAULT_OTEL_ENDPOINT);
        assert_eq!(c.otel.protocol, "http");
        assert_eq!(c.otel.service_name, "symphony");
        assert_eq!(c.otel.operator, "");
    }

    // Mirrors Go `TestDecodeOtelEnabledOptOut`.
    #[test]
    fn decode_otel_enabled_opt_out() {
        let c = decode_yaml("otel:\n  enabled: false\n", "body");
        assert!(
            !c.otel.enabled,
            "explicit otel.enabled: false must stay false"
        );
        assert_eq!(c.otel.endpoint, DEFAULT_OTEL_ENDPOINT);
    }

    // Mirrors Go `TestDecodeOtelEnabledExplicitTrue`.
    #[test]
    fn decode_otel_enabled_explicit_true() {
        let c = decode_yaml("otel:\n  enabled: true\n", "body");
        assert!(c.otel.enabled);
    }

    // Mirrors Go `TestDecodeOtelEndpointRespected`.
    #[test]
    fn decode_otel_endpoint_respected() {
        let c = decode_yaml("otel:\n  endpoint: https://my-collector:4318\n", "body");
        assert_eq!(c.otel.endpoint, "https://my-collector:4318");
    }

    // Mirrors Go `TestDecodeOtelProtocolGRPCRespected`.
    #[test]
    fn decode_otel_protocol_grpc_respected() {
        let c = decode_yaml("otel:\n  protocol: grpc\n", "body");
        assert_eq!(c.otel.protocol, "grpc");
    }

    // Mirrors Go `TestDecodeOtelOverride`.
    #[test]
    fn decode_otel_override() {
        let c = decode_yaml(
            "otel:\n  enabled: true\n  endpoint: localhost:4317\n  protocol: http\n  service_name: sym2\n  headers:\n    authorization: \"Bearer x\"\n  operator: fleet-1\n",
            "",
        );
        assert!(c.otel.enabled);
        assert_eq!(c.otel.endpoint, "localhost:4317");
        assert_eq!(c.otel.protocol, "http");
        assert_eq!(c.otel.service_name, "sym2");
        assert_eq!(
            c.otel.headers.get("authorization").map(String::as_str),
            Some("Bearer x")
        );
        assert_eq!(c.otel.operator, "fleet-1");
    }

    // Mirrors Go `TestDecodeProjectsFrontMatter`.
    #[test]
    fn decode_projects_front_matter() {
        let front = concat!(
            "repo: \"git@github.com:o/top.git\"\n",
            "projects:\n",
            "  - repo: \"git@github.com:o/r1.git\"\n",
            "    slugs:\n",
            "      - a\n",
            "      - b\n",
            "    claude:\n",
            "      model: sonnet\n",
            "      allowed_tools: OnlyRead\n",
            "      extra_args:\n",
            "        - --x\n",
            "    max_concurrent_agents: 2\n",
            "  - slugs:\n",
            "      - c\n",
            "    active_states:\n",
            "      - Started\n",
            "    terminal_states:\n",
            "      - Shipped\n",
            "    prompt: proj prompt\n",
            "    hooks:\n",
            "      after_create: echo a\n",
        );
        let c = decode_yaml(front, "body");
        assert_eq!(c.repo, "git@github.com:o/top.git");
        assert_eq!(c.projects.len(), 2);

        let p0 = &c.projects[0];
        assert_eq!(p0.repo, "git@github.com:o/r1.git");
        assert_eq!(p0.slugs.len(), 2);
        assert_eq!(p0.slugs[0], "a");
        let p0c = p0.claude.as_ref().expect("p0.claude should be Some");
        // Override pointers preserve None for unset fields (no defaults applied).
        assert_eq!(p0c.model.as_deref(), Some("sonnet"));
        assert_eq!(p0c.allowed_tools.as_deref(), Some("OnlyRead"));
        assert_eq!(p0c.effort, None);
        assert_eq!(p0c.permission_mode, None);
        assert_eq!(p0c.extra_args.len(), 1);
        assert_eq!(p0c.extra_args[0], "--x");
        assert_eq!(p0.max_concurrent_agents, Some(2));

        let p1 = &c.projects[1];
        assert_eq!(p1.slugs.len(), 1);
        assert_eq!(p1.slugs[0], "c");
        assert!(
            p1.claude.is_none(),
            "p1.claude should be None (no claude block)"
        );
        assert_eq!(p1.active_states.len(), 1);
        assert_eq!(p1.active_states[0], "Started");
        assert_eq!(p1.prompt, "proj prompt");
        let p1h = p1.hooks.as_ref().expect("p1.hooks should be Some");
        assert_eq!(p1h.after_create, "echo a");
    }

    // Mirrors Go `TestDecodeNoProjectsLeavesEmpty`.
    #[test]
    fn decode_no_projects_leaves_empty() {
        let c = decode_yaml("", "body");
        assert_eq!(c.repo, "");
        assert!(
            c.projects.is_empty(),
            "projects should be empty when absent"
        );
    }

    // ---- pr_label_test.go / review_test.go / dependency_mode_test.go decode mirrors ----
    // The Encode round-trip halves of these files land in C6; their EffectiveFor/Validate halves
    // live in `projects.rs` / `validate.rs`. These are the pure-Decode cases (the C5 ticket names
    // pr_label_test.go, review_test.go, and the validation half of dependency_mode_test.go).

    // Adapted from Go `TestDecodePRLabelDefault`: Rhapsody deliberately diverges from Go's
    // "symphony" default so the GitHub PR label carries the Rust daemon's product name.
    #[test]
    fn decode_pr_label_default() {
        let c = decode_yaml("", "body");
        assert_eq!(
            c.pr_label, "rhapsody",
            "pr_label default (Rhapsody divergence from AIE-301)"
        );
    }

    // Mirrors Go `TestDecodeReviewSummonDefaults`.
    #[test]
    fn decode_review_summon_defaults() {
        let c = decode_yaml("", "");
        assert!(
            c.tracker.review_states.is_empty(),
            "review_states default empty (feature off)"
        );
        assert_eq!(c.tracker.summon_token, "@symphony");
        assert_eq!(c.tracker.review_promote_state, "In Progress");
    }

    // Mirrors Go `TestDecodeReviewSummonOverrides`.
    #[test]
    fn decode_review_summon_overrides() {
        let c = decode_yaml(
            "tracker:\n  review_states:\n    - In Review\n    - Needs QA\n  summon_token: \"@bot\"\n  review_promote_state: Doing\n",
            "",
        );
        assert_eq!(
            c.tracker.review_states,
            vec!["In Review".to_string(), "Needs QA".to_string()]
        );
        assert_eq!(c.tracker.summon_token, "@bot");
        assert_eq!(c.tracker.review_promote_state, "Doing");
    }

    // Mirrors Go `TestDecodeDependencyMode`: dependency_mode + dep_mode_prompt_file decode verbatim
    // at the global (tracker) level and per-project; an absent value stays "" so the effective layer
    // applies the default.
    #[test]
    fn decode_dependency_mode() {
        let c = decode_yaml(
            concat!(
                "tracker:\n  kind: linear\n  api_key: \"$X\"\n  active_states:\n    - Todo\n  terminal_states:\n    - Done\n",
                "  dependency_mode: dag\n  dep_mode_prompt_file: .symphony/CUSTOM.md\n",
                "repo: \"git@github.com:o/r.git\"\n",
                "projects:\n",
                "  - slugs:\n      - a-1\n    dependency_mode: graphite\n    dep_mode_prompt_file: .symphony/A.md\n",
                "  - slugs:\n      - b-1\n",
            ),
            "body",
        );
        assert_eq!(c.tracker.dependency_mode, "dag");
        assert_eq!(c.tracker.dep_mode_prompt_file, ".symphony/CUSTOM.md");
        assert_eq!(c.projects[0].dependency_mode, "graphite");
        assert_eq!(c.projects[0].dep_mode_prompt_file, ".symphony/A.md");
        assert_eq!(c.projects[1].dependency_mode, "", "project[1] inherits");
        assert_eq!(
            c.projects[1].dep_mode_prompt_file, "",
            "project[1] inherits"
        );
    }

    // STUDIO-948: `promote_from_states` decodes VERBATIM at the tracker and per-project levels (no
    // default applied at decode — empty ⇒ unset ⇒ the effective layer's promote-every-state default).
    #[test]
    fn decode_promote_from_states() {
        let c = decode_yaml(
            concat!(
                "tracker:\n  kind: linear\n  api_key: \"$X\"\n  active_states:\n    - Todo\n  terminal_states:\n    - Done\n",
                "  promote_from_states:\n    - Backlog\n",
                "repo: \"git@github.com:o/r.git\"\n",
                "projects:\n",
                "  - slugs:\n      - a-1\n    promote_from_states:\n      - Staged\n",
                "  - slugs:\n      - b-1\n",
            ),
            "body",
        );
        assert_eq!(c.tracker.promote_from_states, vec!["Backlog".to_string()]);
        assert_eq!(
            c.projects[0].promote_from_states,
            vec!["Staged".to_string()]
        );
        assert!(
            c.projects[1].promote_from_states.is_empty(),
            "project[1] inherits (empty at decode)"
        );
    }

    // ---- config_mcp_test.go mirrors (the Decode-related cases; the Encode round-trip is C6) ----

    /// Minimal front matter Decode needs for the MCP cases (tracker + repo), per Go `baseTrackerMCP`.
    fn base_tracker_mcp() -> String {
        "tracker:\n  kind: linear\n  api_key: \"$X\"\n  active_states:\n    - Todo\n  terminal_states:\n    - Done\nrepo: \"git@github.com:o/r.git\"\n".to_string()
    }

    // Mirrors Go `TestMCPDefaults`.
    #[test]
    fn mcp_defaults() {
        let c = decode_yaml(&base_tracker_mcp(), "body {{ issue.identifier }}");
        assert!(c.mcp.enabled, "mcp.enabled default should be true");
        assert!(
            c.mcp.allow_send_message,
            "mcp.allow_send_message default should be true"
        );
        assert!(!c.mcp.allow_stop, "mcp.allow_stop default should be false");
        assert!(
            !c.mcp.allow_resume,
            "mcp.allow_resume default should be false"
        );
        // TRA-242: allow_handoff is a Rhapsody-only knob (NEW beyond Go v0.4.0), default ON.
        assert!(
            c.mcp.allow_handoff,
            "mcp.allow_handoff default should be true"
        );
    }

    // Mirrors Go `TestMCPExplicitRespected` (+ the Rhapsody-only allow_handoff opt-out, TRA-242).
    #[test]
    fn mcp_explicit_respected() {
        let front = base_tracker_mcp()
            + "mcp:\n  enabled: false\n  allow_send_message: false\n  allow_stop: true\n  allow_resume: true\n  allow_handoff: false\n";
        let c = decode_yaml(&front, "body {{ issue.identifier }}");
        assert!(
            !c.mcp.enabled,
            "explicit mcp.enabled:false was re-defaulted"
        );
        assert!(
            !c.mcp.allow_send_message,
            "explicit allow_send_message:false was re-defaulted"
        );
        assert!(c.mcp.allow_stop, "explicit allow_stop:true not respected");
        assert!(
            c.mcp.allow_resume,
            "explicit allow_resume:true not respected"
        );
        assert!(
            !c.mcp.allow_handoff,
            "explicit allow_handoff:false was re-defaulted"
        );
    }

    // ---- parseOptionalDuration / parse_go_duration helper coverage ----
    // These verify the duration parser that decode wires in (Go `parseOptionalDuration`, called by
    // Decode). The decode-integration mirrors of claim_mode_test.go land with Resolve (C4).

    // An empty/blank duration knob is zero (Go: empty ⇒ 0, default materialized later).
    #[test]
    fn parse_optional_duration_empty_is_zero() {
        assert_eq!(
            parse_optional_duration("", "claim_ttl").unwrap(),
            Duration::nanoseconds(0)
        );
        assert_eq!(
            parse_optional_duration("   ", "claim_settle_delay").unwrap(),
            Duration::nanoseconds(0)
        );
    }

    // Single units, compound forms (the "2m0s" Encode emits), fractions, sign, and "0".
    #[test]
    fn parse_go_duration_matches_go_semantics() {
        assert_eq!(parse_go_duration("90s").unwrap(), Duration::seconds(90));
        assert_eq!(
            parse_go_duration("500ms").unwrap(),
            Duration::milliseconds(500)
        );
        assert_eq!(parse_go_duration("2m").unwrap(), Duration::minutes(2));
        assert_eq!(parse_go_duration("2m0s").unwrap(), Duration::minutes(2));
        assert_eq!(parse_go_duration("1.5h").unwrap(), Duration::minutes(90));
        assert_eq!(parse_go_duration("-1s").unwrap(), Duration::seconds(-1));
        assert_eq!(parse_go_duration("0").unwrap(), Duration::nanoseconds(0));
    }

    // Malformed values are errors, exactly as Go `time.ParseDuration` rejects them.
    #[test]
    fn parse_go_duration_rejects_malformed() {
        for bad in ["not-a-duration", "5x", "", "m", "1.2.3s"] {
            assert!(
                parse_go_duration(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    // The wrapped error carries the sentinel token + field name (the observable contract), so a
    // malformed claim_ttl surfaces identically to the Go daemon.
    #[test]
    fn parse_optional_duration_error_has_sentinel_and_field() {
        let err = parse_optional_duration("not-a-duration", "claim_ttl").unwrap_err();
        assert!(
            err.to_string()
                .starts_with("workflow_parse_error: claim_ttl: "),
            "unexpected error string: {err}"
        );
    }
}
