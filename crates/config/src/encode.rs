//! `encode` — parity port of Go `internal/config/encode.go`.
//!
//! [`encode`] is the inverse of [`crate::decode::decode`]: it serializes a typed [`Config`] back
//! into a workflow [`Definition`] (front-matter map + prompt body) that re-parses, via `decode`, to
//! an EQUIVALENT `Config`. Equality holds at the RESOLVED level (`resolve_projects`), not always
//! field-for-field: a single trivial agent is canonicalized to the legacy single-slug form (see
//! [`collapsible_to_single`]), so verbose `projects:` input for that case re-decodes to the
//! collapsed shape — same resolved projects, different raw `Config`. The dashboard config editor
//! persists the result with [`crate::workflow::save`] (INF-224).
//!
//! Strategy — a faithful mirror of Go's `Encode`: build the yaml-tagged [`Raw`] mirror from the
//! `Config` ([`raw_from_config`]), serialize it to a generic YAML value, then [`prune_empty`] the
//! tree. Defaulted scalars are emitted verbatim (`decode` re-reads them as no-op defaults);
//! per-project override blocks and the `enabled` flag are emitted only when set, so an unset
//! (inherit) field stays `None`/empty after the round-trip. Go's `raw` struct carries NO
//! `omitempty` tags — every field marshals, and `prune_empty` does ALL the trimming — so this port
//! serializes the whole [`Raw`] and prunes afterward, exactly as `yaml.Marshal` + `pruneEmpty` do.
//!
//! Form selection ([`raw_from_config`]):
//!   - no projects (legacy) OR exactly one "trivial" agent (single slug, no name, no overrides,
//!     enabled) ⇒ the single-project form (`tracker.project_slug` + top-level `repo`, no
//!     `projects:` list);
//!   - otherwise ⇒ the `projects:` list, each entry emitting only its set fields.

use chrono::Duration;
use serde_yaml_ng::{Mapping, Value};

use crate::decode::ConfigError;
use crate::model::{
    Config, Project, Raw, RawBrokerLimits, RawClaudeOverride, RawComms, RawCredentialRef, RawHooks,
    RawNotify, RawProject, RawProviderBudget, RawProviderDefinition,
};
use crate::workflow::Definition;

/// Serializes a typed [`Config`] into a workflow [`Definition`] whose front matter re-decodes to an
/// equivalent config (Go `config.Encode`). Errors only if the raw mirror fails to (re)serialize,
/// surfaced with Go's `workflow_parse_error` sentinel token (the same one `decode` uses).
pub fn encode(c: &Config) -> Result<Definition, ConfigError> {
    let raw = raw_from_config(c);
    // Mirror Go's `yaml.Marshal(raw)` → `yaml.Unmarshal(bytes, &m)`: serialize the typed mirror,
    // then re-read it as a generic value tree so `prune_empty` can walk it uniformly.
    let text = serde_yaml_ng::to_string(&raw).map_err(|e| ConfigError::Parse(e.to_string()))?;
    let value: Value =
        serde_yaml_ng::from_str(&text).map_err(|e| ConfigError::Parse(e.to_string()))?;
    // `pruned` is a map, or empty when everything pruned away (Go's `front, _ := pruned.(map)` +
    // nil-guard). `pr_label` defaults to "rhapsody" (non-empty) so the map is never actually empty.
    let config = match prune_empty(value) {
        Some(Value::Mapping(m)) => m,
        _ => Mapping::new(),
    };
    Ok(Definition {
        config,
        prompt_template: c.prompt_template.clone(),
    })
}

/// Builds the [`Raw`] mirror from a typed [`Config`] (Go `rawFromConfig`), choosing the single-
/// project vs `projects:` form. The always-emit numeric knobs are wrapped in `Some(..)` (Go's
/// `ptrOf`) so a defaulted value survives as a no-op default on re-decode; the presence-flag knobs
/// (`github_summons`, `ultracode`, `claim_ttl`, `claim_settle_delay`) are set only when active so an
/// absent/false knob is pruned.
fn raw_from_config(c: &Config) -> Raw {
    let mut r = Raw {
        github: c.github.clone(),
        ..Default::default()
    };
    if c.limits != crate::Limits::default() {
        r.limits = Some(c.limits.clone());
    }
    if c.scratch != crate::Scratch::default() {
        r.scratch = Some(c.scratch.clone());
    }
    if c.docker_cleanup != crate::DockerCleanup::default() {
        r.docker_cleanup = Some(c.docker_cleanup.clone());
    }
    if c.review != crate::review_ci::ReviewCi::default() {
        r.review = Some(c.review.clone());
    }

    r.tracker.kind = c.tracker.kind.clone();
    r.tracker.endpoint = c.tracker.endpoint.clone();
    r.tracker.api_key = c.tracker.api_key.clone();
    r.tracker.source = c.tracker.source.clone();
    r.tracker.active_states = c.tracker.active_states.clone();
    r.tracker.terminal_states = c.tracker.terminal_states.clone();
    r.tracker.canceled_states = c.tracker.canceled_states.clone();
    r.tracker.review_states = c.tracker.review_states.clone();
    r.tracker.summon_token = c.tracker.summon_token.clone();
    // github_summons defaults to false; emit only when true so an absent/false knob is pruned.
    if c.tracker.github_summons {
        r.tracker.github_summons = Some(true);
    }
    r.tracker.review_promote_state = c.tracker.review_promote_state.clone();
    r.tracker.milestone = c.tracker.milestone.clone();
    r.tracker.labels = c.tracker.labels.clone();
    r.tracker.capabilities = c.tracker.capabilities.clone();
    r.tracker.dependency_mode = c.tracker.dependency_mode.clone();
    r.tracker.dep_mode_prompt_file = c.tracker.dep_mode_prompt_file.clone();
    // STUDIO-948 (Rhapsody-only): emit verbatim; an unset (empty) list prunes away, preserving the
    // pre-948 default on the round-trip.
    r.tracker.promote_from_states = c.tracker.promote_from_states.clone();
    r.tracker.claim_mode = c.tracker.claim_mode.clone();
    // claim_ttl / claim_settle_delay: emit the Go-duration string form only for a non-zero value,
    // so an unset knob (the assignee-mode common case) is pruned and re-decodes as "use the default".
    if c.tracker.claim_ttl > Duration::nanoseconds(0) {
        r.tracker.claim_ttl = go_duration_string(c.tracker.claim_ttl);
    }
    if c.tracker.claim_settle_delay > Duration::nanoseconds(0) {
        r.tracker.claim_settle_delay = go_duration_string(c.tracker.claim_settle_delay);
    }

    r.polling.interval_ms = Some(c.polling.interval_ms);
    // STUDIO-974 (Rhapsody-only): emit only when it differs from the 120s default, so an
    // installation that never sets the key round-trips byte-identically to before it existed.
    if c.polling.pr_state_interval_ms != crate::model::DEFAULT_PR_STATE_INTERVAL_MS {
        r.polling.pr_state_interval_ms = Some(c.polling.pr_state_interval_ms);
    }

    r.workspace.root = c.workspace.root.clone();

    r.hooks.after_create = c.hooks.after_create.clone();
    r.hooks.before_run = c.hooks.before_run.clone();
    r.hooks.after_run = c.hooks.after_run.clone();
    r.hooks.before_remove = c.hooks.before_remove.clone();
    r.hooks.timeout_ms = Some(c.hooks.timeout_ms);

    r.agent.backend = c.agent.backend.clone();
    r.agent.kubeconfig = c.agent.kubeconfig.clone();
    // STUDIO-984 (Rhapsody-only): emit only when set; `prune_empty` drops the empty strings so an
    // install that never writes a normalized provider/model round-trips byte-identically.
    r.agent.provider = c.agent.provider.clone();
    r.agent.model = c.agent.model.clone();
    r.agent.max_concurrent_agents = Some(c.agent.max_concurrent_agents);
    // STUDIO-950: emit only when set; `prune_empty` drops the `None` so an untouched workflow
    // round-trips without the key (and stays byte-identical to the pre-key config).
    r.agent.max_concurrent_reviews = c.agent.max_concurrent_reviews;
    // STUDIO-967: emit only when a ceiling is set, so an install that never writes the key
    // round-trips byte-identically to before it existed (like `max_concurrent_reviews` above).
    if c.agent.max_run_tokens != 0 {
        r.agent.max_run_tokens = Some(c.agent.max_run_tokens);
    }
    if c.agent.stall_cpu_threshold != 0.05 {
        r.agent.stall_cpu_threshold = Some(c.agent.stall_cpu_threshold);
    }
    if c.agent.credential_canary_interval_ms != 1_800_000 {
        r.agent.credential_canary_interval_ms = Some(c.agent.credential_canary_interval_ms);
    }
    r.agent.max_turns = Some(c.agent.max_turns);
    r.agent.max_retry_backoff_ms = Some(c.agent.max_retry_backoff_ms);
    r.agent.handoff_drain_grace_ms = Some(c.agent.handoff_drain_grace_ms);
    if !c.agent.max_concurrent_agents_by_state.is_empty() {
        r.agent.max_concurrent_agents_by_state = c
            .agent
            .max_concurrent_agents_by_state
            .iter()
            .map(|(k, v)| (k.clone(), Value::from(*v)))
            .collect();
    }

    r.codex.command = c.codex.command.clone();
    r.codex.approval_policy = c.codex.approval_policy.clone();
    r.codex.thread_sandbox = c.codex.thread_sandbox.clone();
    r.codex.turn_sandbox_policy = c.codex.turn_sandbox_policy.clone();
    r.codex.turn_timeout_ms = Some(c.codex.turn_timeout_ms);
    r.codex.read_timeout_ms = Some(c.codex.read_timeout_ms);
    r.codex.stall_timeout_ms = Some(c.codex.stall_timeout_ms);

    r.claude.command = c.claude.command.clone();
    r.claude.model = c.claude.model.clone();
    r.claude.effort = c.claude.effort.clone();
    r.claude.permission_mode = c.claude.permission_mode.clone();
    r.claude.allowed_tools = c.claude.allowed_tools.clone();
    r.claude.disallowed_tools = c.claude.disallowed_tools.clone();
    r.claude.mcp_config = c.claude.mcp_config.clone();
    r.claude.setting_sources = c.claude.setting_sources.clone();
    r.claude.add_dirs = c.claude.add_dirs.clone();
    r.claude.turn_timeout_ms = Some(c.claude.turn_timeout_ms);
    if c.claude.result_grace_ms != 30000 {
        r.claude.result_grace_ms = Some(c.claude.result_grace_ms);
    }
    r.claude.read_timeout_ms = Some(c.claude.read_timeout_ms);
    r.claude.stall_timeout_ms = Some(c.claude.stall_timeout_ms);
    r.claude.extra_args = c.claude.extra_args.clone();
    r.claude.billing_guard = c.claude.billing_guard;
    // opencode (STUDIO-902). Encoded unconditionally like every other block; a zero-value
    // `Opencode` round-trips to an `opencode:` section of defaults, exactly as an untouched
    // `codex:` does.
    r.opencode.command = c.opencode.command.clone();
    r.opencode.model = c.opencode.model.clone();
    r.opencode.variant = c.opencode.variant.clone();
    r.opencode.agent = c.opencode.agent.clone();
    r.opencode.auto_approve = c.opencode.auto_approve;
    r.opencode.turn_timeout_ms = Some(c.opencode.turn_timeout_ms);
    r.opencode.stall_timeout_ms = Some(c.opencode.stall_timeout_ms);
    r.opencode.extra_args = c.opencode.extra_args.clone();
    r.opencode.state_root = c.opencode.state_root.clone();
    r.opencode.auth_source = c.opencode.auth_source.clone();
    // ultracode defaults to false; emit only when true so an unset/false knob is pruned.
    if c.claude.ultracode {
        r.claude.ultracode = Some(true);
    }

    r.server.port = c.server.port;
    r.logging.dir = c.logging.dir.clone();
    r.storage.path = c.storage.path.clone();
    r.storage.retention_days = c.storage.retention_days;

    // Otel/MCP presence-pointers: emit the resolved bool as a non-null value so `prune_empty` keeps
    // it and a Settings save always round-trips the explicit enabled/toggle values (INF-442/INF-473).
    r.otel.enabled = Some(c.otel.enabled);
    r.otel.endpoint = c.otel.endpoint.clone();
    r.otel.protocol = c.otel.protocol.clone();
    r.otel.service_name = c.otel.service_name.clone();
    r.otel.headers = c.otel.headers.clone();
    r.otel.insecure = c.otel.insecure;
    r.otel.operator = c.otel.operator.clone(); // must round-trip so a save never drops an explicit operator

    r.mcp.enabled = Some(c.mcp.enabled);
    r.mcp.allow_send_message = Some(c.mcp.allow_send_message);
    r.mcp.allow_stop = Some(c.mcp.allow_stop);
    r.mcp.allow_resume = Some(c.mcp.allow_resume);

    r.repo = c.repo.clone();
    r.prompt_file = c.prompt_file.clone();
    r.git_flow = c.git_flow.clone();
    r.workspace_mode = c.workspace_mode.clone();
    r.pr_label = c.pr_label.clone(); // defaulted "rhapsody" is non-empty, survives pruning (AIE-301)
    // STUDIO-957 (Rhapsody-only): a configured daily budget round-trips; an empty map prunes away,
    // preserving the pre-957 (unlimited) default. STUDIO-1026 adds `per_ticket`, emitted only when
    // positive so an install that never sets it round-trips byte-identically.
    for (provider, b) in &c.budgets {
        r.budgets.insert(
            provider.clone(),
            RawProviderBudget {
                daily_usd: (b.daily_usd != 0.0).then_some(b.daily_usd),
                daily_tokens: Some(b.daily_tokens),
                per_ticket: (b.per_ticket > 0).then_some(b.per_ticket),
            },
        );
    }
    r.prices = c
        .prices
        .iter()
        .map(|(model, price)| (model.clone(), price.clone()))
        .collect();
    // STUDIO-1026 (Rhapsody-only): emit the `notify:` block only when some channel is configured, so
    // a workflow that never writes it round-trips byte-identically (every channel defaults off).
    // STUDIO-1504 adds an explicit `backend:` to that test: a backend named with no legacy key set
    // still has to survive the round-trip.
    if !c.notify.backend.trim().is_empty()
        || c.notify.macos
        || !c.notify.webhook.is_empty()
        || !c.notify.ntfy.is_empty()
    {
        r.notify = Some(RawNotify {
            backend: (!c.notify.backend.trim().is_empty()).then(|| c.notify.backend.clone()),
            macos: c.notify.macos.then_some(true),
            webhook: c.notify.webhook.clone(),
            ntfy: c.notify.ntfy.clone(),
        });
    }
    // STUDIO-1503 (Rhapsody-only): emit the `comms:` block only when a backend is named, so a
    // workflow that never writes it round-trips byte-identically (the empty list inherits).
    let comms_backends: Vec<String> = c
        .comms
        .backends
        .iter()
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty())
        .collect();
    if !comms_backends.is_empty() {
        r.comms = Some(RawComms {
            backends: comms_backends,
        });
    }
    // STUDIO-984 (Rhapsody-only): a configured provider round-trips; an empty map prunes away,
    // preserving the no-providers default. A field equal to its V1 default is omitted, so a defaulted
    // block is never frozen into the file; the capability lifetime is compared as an `Option` so an
    // explicit value equal to today's derived default is preserved verbatim (jimmy round-6, N1).
    let default_limits = crate::providers::BrokerLimits::default();
    for (id, def) in &c.providers {
        r.providers.insert(
            id.clone(),
            raw_provider_from_definition(def, &default_limits),
        );
    }
    r.tracker.project_slug = c.tracker.project_slug.clone();

    if collapsible_to_single(c) {
        // Exactly one trivial agent: emit the clean single-project form.
        let p = &c.projects[0];
        r.tracker.project_slug = p.slugs[0].clone();
        if !p.repo.is_empty() {
            r.repo = p.repo.clone();
        }
    } else if !c.projects.is_empty() {
        r.projects = c
            .projects
            .iter()
            .map(|p| raw_project_from_project(p, &default_limits))
            .collect();
    }

    r
}

/// Reports whether `c` is exactly one agent the single-project form can represent without loss (Go
/// `collapsibleToSingle`): a single slug, no display name, no per-project overrides, NO explicitly-
/// set `enabled` flag, and no repo distinct from the top-level `repo`. A named / paused / multi-slug
/// / overriding project must keep the `projects:` form. The `enabled` guard requires the flag to be
/// UNSET (`None`): an explicit `enabled: true` is a set field, so collapsing it (which emits no
/// enabled key) would drop it and break the Decode→Encode→Decode equality.
fn collapsible_to_single(c: &Config) -> bool {
    if c.projects.len() != 1 {
        return false;
    }
    let p = &c.projects[0];
    p.slugs.len() == 1
        && p.name.is_empty()
        && (p.repo.is_empty() || p.repo == c.repo)
        && p.active_states.is_empty()
        && p.terminal_states.is_empty()
        && p.canceled_states.is_empty()
        && p.review_states.is_empty()
        && p.review == crate::review_ci::ProjectReview::default()
        && p.prompt.is_empty()
        && p.prompt_file.is_empty()
        && p.git_flow.is_empty()
        && p.workspace_mode.is_empty()
        && p.claude.is_none()
        && p.hooks.is_none()
        && p.max_concurrent_agents.is_none()
        && p.milestone.is_empty()
        && p.labels.is_empty()
        && p.capabilities.is_empty()
        && p.dependency_mode.is_empty()
        && p.dep_mode_prompt_file.is_empty()
        && p.promote_from_states.is_empty()
        && p.claim_mode.is_empty()
        && p.providers.is_empty()
        && p.onepassword.is_none()
        && p.enabled.is_none()
        && p.landing.is_none()
}

/// Emits a raw field only when it differs from its derived default, so a defaulted value is never
/// frozen into the file (the `allow_insecure_http` pattern, applied field-by-field to broker limits).
fn raw_limit<T: PartialEq>(value: T, default: T) -> Option<T> {
    if value == default { None } else { Some(value) }
}

/// Maps one typed [`ProviderDefinition`] to a [`RawProviderDefinition`] (STUDIO-984), the inverse of
/// `decode`'s provider mapping. `allow_insecure_http` is emitted only when `true` so an omitted or
/// explicit `false` value round-trips identically; a `broker_limits` field is emitted only when it
/// differs from the V1 default — an absent block decodes to exactly that default, so it is never pinned
/// into the operator's file. The capability lifetime is an `Option` on both sides, so an explicitly-set
/// value equal to today's derived default is emitted (and survives), while an unset one stays unset.
fn raw_provider_from_definition(
    def: &crate::providers::ProviderDefinition,
    default_limits: &crate::providers::BrokerLimits,
) -> RawProviderDefinition {
    let l = &def.broker_limits;
    let d = default_limits;
    // Emit each field only when it differs from the derived default. A block-less provider on any
    // deadline (including a sub-hour one) therefore writes NO `broker_limits:` key, and a partial
    // explicit block writes only its explicitly-set fields; an absent block re-derives identically.
    let block = RawBrokerLimits {
        forwarded_requests_per_turn: raw_limit(
            l.forwarded_requests_per_turn,
            d.forwarded_requests_per_turn,
        ),
        denied_requests_before_revocation: raw_limit(
            l.denied_requests_before_revocation,
            d.denied_requests_before_revocation,
        ),
        concurrent_upstream_requests_per_turn: raw_limit(
            l.concurrent_upstream_requests_per_turn,
            d.concurrent_upstream_requests_per_turn,
        ),
        json_request_bytes: raw_limit(l.json_request_bytes, d.json_request_bytes),
        aggregate_request_bytes_per_turn: raw_limit(
            l.aggregate_request_bytes_per_turn,
            d.aggregate_request_bytes_per_turn,
        ),
        response_bytes_per_request: raw_limit(
            l.response_bytes_per_request,
            d.response_bytes_per_request,
        ),
        aggregate_response_bytes_per_turn: raw_limit(
            l.aggregate_response_bytes_per_turn,
            d.aggregate_response_bytes_per_turn,
        ),
        requested_output_tokens_per_request: raw_limit(
            l.requested_output_tokens_per_request,
            d.requested_output_tokens_per_request,
        ),
        reserved_token_units_per_turn: raw_limit(
            l.reserved_token_units_per_turn,
            d.reserved_token_units_per_turn,
        ),
        reserved_token_units_per_session: raw_limit(
            l.reserved_token_units_per_session,
            d.reserved_token_units_per_session,
        ),
        // The lifetime is already an `Option` on both sides: `Some` means explicitly set (emit it even
        // if it equals today's derived default), `None` means derive at read time (emit nothing).
        capability_lifetime_ms: l.capability_lifetime_ms,
        max_reserved_token_units_per_utc_day: l.max_reserved_token_units_per_utc_day,
    };
    RawProviderDefinition {
        protocol: def.protocol.clone(),
        display_name: def.display_name.clone(),
        base_url: def.base_url.clone(),
        allow_insecure_http: if def.allow_insecure_http {
            Some(true)
        } else {
            None
        },
        credential: Some(RawCredentialRef {
            source: def.credential.source.clone(),
        }),
        // Emit the limits block ONLY when at least one field differs from the derived default. An
        // absent block decodes to exactly these values, so omitting it round-trips. Writing all
        // eleven defaulted values on every Save would pin today's V1 defaults — including the
        // deadline-derived lifetime — forever in an operator's file.
        broker_limits: if block == RawBrokerLimits::default() {
            None
        } else {
            Some(block)
        },
    }
}

/// Maps one typed [`Project`] to a [`RawProject`] (Go `rawProjectFromProject`), the inverse of
/// `decode`'s per-project field copy. Override pointers/slices are copied verbatim (`None`/empty ⇒
/// inherit) so `prune_empty` drops them and the round-trip preserves inherit-vs-set fidelity.
fn raw_project_from_project(
    p: &Project,
    default_limits: &crate::providers::BrokerLimits,
) -> RawProject {
    let mut rp = RawProject {
        review: p.review.clone(),
        landing: p.landing.clone(),
        name: p.name.clone(),
        repo: p.repo.clone(),
        slugs: p.slugs.clone(),
        active_states: p.active_states.clone(),
        terminal_states: p.terminal_states.clone(),
        canceled_states: p.canceled_states.clone(),
        review_states: p.review_states.clone(),
        prompt: p.prompt.clone(),
        prompt_file: p.prompt_file.clone(),
        git_flow: p.git_flow.clone(),
        workspace_mode: p.workspace_mode.clone(),
        dependency_mode: p.dependency_mode.clone(),
        dep_mode_prompt_file: p.dep_mode_prompt_file.clone(),
        claim_mode: p.claim_mode.clone(),
        promote_from_states: p.promote_from_states.clone(),
        claude: None,
        hooks: None,
        max_concurrent_agents: p.max_concurrent_agents,
        milestone: p.milestone.clone(),
        labels: p.labels.clone(),
        capabilities: p.capabilities.clone(),
        enabled: p.enabled,
        providers: p
            .providers
            .iter()
            .map(|(id, def)| {
                (
                    id.clone(),
                    raw_provider_from_definition(def, default_limits),
                )
            })
            .collect(),
        // STUDIO-1584: an id, copied verbatim; `None` prunes to absent so a project that binds
        // nothing round-trips identically.
        onepassword: p.onepassword.clone(),
    };
    if let Some(ov) = &p.claude {
        rp.claude = Some(RawClaudeOverride {
            command: ov.command.clone(),
            model: ov.model.clone(),
            effort: ov.effort.clone(),
            permission_mode: ov.permission_mode.clone(),
            allowed_tools: ov.allowed_tools.clone(),
            disallowed_tools: ov.disallowed_tools.clone(),
            mcp_config: ov.mcp_config.clone(),
            setting_sources: ov.setting_sources.clone(),
            add_dirs: ov.add_dirs.clone(),
            turn_timeout_ms: ov.turn_timeout_ms,
            read_timeout_ms: ov.read_timeout_ms,
            stall_timeout_ms: ov.stall_timeout_ms,
            extra_args: ov.extra_args.clone(),
            billing_guard: ov.billing_guard,
            ultracode: ov.ultracode,
        });
    }
    if let Some(h) = &p.hooks {
        rp.hooks = Some(RawHooks {
            after_create: h.after_create.clone(),
            before_run: h.before_run.clone(),
            after_run: h.after_run.clone(),
            before_remove: h.before_remove.clone(),
            timeout_ms: Some(h.timeout_ms),
        });
    }
    rp
}

/// Serializes ONE provider definition to its pruned YAML value (STUDIO-1048), reusing exactly the
/// same emit-only-when-non-default rules [`raw_provider_from_definition`] and [`prune_empty`] apply
/// during a full `encode`. This lets the Settings provider editor write a canonical `providers.<id>`
/// block without re-serializing (and thus destroying comments in) the rest of WORKFLOW.md.
pub(crate) fn provider_definition_value(
    def: &crate::providers::ProviderDefinition,
) -> Result<Value, String> {
    let default_limits = crate::providers::BrokerLimits::default();
    let raw = raw_provider_from_definition(def, &default_limits);
    let value = serde_yaml_ng::to_value(raw).map_err(|e| e.to_string())?;
    Ok(prune_empty(value).unwrap_or(Value::Null))
}

/// Recursively drops `null`, empty-string, empty-sequence and empty-map values from a decoded YAML
/// value, returning `Some(pruned)` or `None` when the whole value is empty (Go `pruneEmpty`).
/// Numbers (including `0`) and booleans (including `false`) are ALWAYS kept, so an explicit zero/
/// false survives the round-trip; only genuinely absent/empty values are removed, so `decode` reads
/// them as unset and applies its defaults (or preserves `None` for inherit-vs-set overrides).
fn prune_empty(v: Value) -> Option<Value> {
    match v {
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        Value::Mapping(m) => {
            let mut out = Mapping::new();
            for (k, vv) in m {
                if let Some(pv) = prune_empty(vv) {
                    out.insert(k, pv);
                }
            }
            if out.is_empty() {
                None
            } else {
                Some(Value::Mapping(out))
            }
        }
        Value::Sequence(seq) => {
            let mut out = Vec::with_capacity(seq.len());
            for vv in seq {
                if let Some(pv) = prune_empty(vv) {
                    out.push(pv);
                }
            }
            if out.is_empty() {
                None
            } else {
                Some(Value::Sequence(out))
            }
        }
        // Numbers (incl 0), booleans (incl false), non-empty strings, and tagged values are kept.
        other => Some(other),
    }
}

/// Port of Go `time.Duration.String()`: renders a duration the way Go does (2 minutes ⇒ `"2m0s"`,
/// 1 second ⇒ `"1s"`, 1500 ms ⇒ `"1.5s"`, 500 ms ⇒ `"500ms"`, 0 ⇒ `"0s"`). The exact inverse of
/// [`crate::decode`]'s `parse_go_duration`, so a `claim_ttl` / `claim_settle_delay` knob round-trips
/// through Encode → Decode. Nanosecond-exact; builds the text from the right into a fixed buffer,
/// mirroring Go's `[32]byte` + descending write index.
///
/// Public so the `rhapsodyd` startup banner can render `polling.interval_ms` exactly as Go's
/// `run.go` does — `(time.Duration(cfg.Polling.IntervalMS) * time.Millisecond).String()`.
pub fn go_duration_string(d: Duration) -> String {
    const NS_PER_US: u64 = 1_000;
    const NS_PER_MS: u64 = 1_000_000;
    const NS_PER_S: u64 = 1_000_000_000;

    // A config duration always fits i64 ns; fall back to 0 defensively (never hit in practice).
    let total = d.num_nanoseconds().unwrap_or(0);
    let neg = total < 0;
    let mut u: u64 = total.unsigned_abs();

    let mut buf = [0u8; 32];
    let mut w = buf.len();

    if u < NS_PER_S {
        // Sub-second: pick the ns / µs / ms unit and precision.
        let prec: usize;
        w -= 1;
        buf[w] = b's';
        w -= 1;
        if u == 0 {
            return "0s".to_string();
        } else if u < NS_PER_US {
            prec = 0;
            buf[w] = b'n';
        } else if u < NS_PER_MS {
            prec = 3;
            // "µs": the micro sign is two UTF-8 bytes (0xC2 0xB5); make room for the extra byte.
            w -= 1;
            buf[w..w + 3].copy_from_slice("µs".as_bytes());
        } else {
            prec = 6;
            buf[w] = b'm';
        }
        let (nw, nu) = fmt_frac(&mut buf, w, u, prec);
        w = nw;
        u = nu;
        w = fmt_int(&mut buf, w, u);
    } else {
        w -= 1;
        buf[w] = b's';
        let (nw, nu) = fmt_frac(&mut buf, w, u, 9);
        w = nw;
        u = nu;
        // u is now whole seconds.
        w = fmt_int(&mut buf, w, u % 60);
        u /= 60;
        if u > 0 {
            w -= 1;
            buf[w] = b'm';
            w = fmt_int(&mut buf, w, u % 60);
            u /= 60;
            if u > 0 {
                w -= 1;
                buf[w] = b'h';
                w = fmt_int(&mut buf, w, u);
            }
        }
    }

    if neg {
        w -= 1;
        buf[w] = b'-';
    }
    // buf[w..] is the ASCII/UTF-8 we wrote; lossy conversion never alters it (kept panic-free).
    String::from_utf8_lossy(&buf[w..]).into_owned()
}

/// Go `fmtFrac`: writes the fraction of `v` (up to `prec` digits, trailing zeros and a bare decimal
/// point omitted) into `buf` ending at index `w`, returning the new write index and `v / 10^prec`.
fn fmt_frac(buf: &mut [u8], mut w: usize, mut v: u64, prec: usize) -> (usize, u64) {
    let mut print = false;
    for _ in 0..prec {
        let digit = v % 10;
        print = print || digit != 0;
        if print {
            w -= 1;
            buf[w] = (digit as u8) + b'0';
        }
        v /= 10;
    }
    if print {
        w -= 1;
        buf[w] = b'.';
    }
    (w, v)
}

/// Go `fmtInt`: writes the decimal digits of `v` (a bare `0` when zero) into `buf` ending at index
/// `w`, returning the new write index.
fn fmt_int(buf: &mut [u8], mut w: usize, mut v: u64) -> usize {
    if v == 0 {
        w -= 1;
        buf[w] = b'0';
    } else {
        while v > 0 {
            w -= 1;
            buf[w] = (v % 10) as u8 + b'0';
            v /= 10;
        }
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::decode;
    use crate::projects::{effective_for, resolve_projects};
    use crate::workflow::YamlMap;

    /// Decode a YAML front-matter string + prompt body into a [`Config`] (Go `decodeMap`, which
    /// passes an equivalent `map[string]any`). Empty front matter decodes an empty map.
    fn decode_map(front: &str, body: &str) -> Config {
        let config: YamlMap = if front.trim().is_empty() {
            YamlMap::new()
        } else {
            serde_yaml_ng::from_str(front).expect("front matter must parse")
        };
        let def = Definition {
            config,
            prompt_template: body.to_string(),
        };
        decode(&def).expect("decode should succeed")
    }

    /// Run `c` through Encode then Decode, asserting the serializer is the faithful inverse of
    /// Decode (Go `reEncodeDecode`).
    fn re_encode_decode(c: &Config) -> Config {
        let def = encode(c).expect("encode");
        decode(&def).expect("re-decode")
    }

    // ⚠️ A DATA-LOSS class, not a formatting one (STUDIO-902). The console's config editor knows
    // nothing about `opencode:`, and its write path (`httpapi::config_view::apply_typed_config`)
    // starts from the on-disk `Config` and overwrites only what the request carries. So the block
    // survives a save ONLY if Encode writes back what Decode read. If it did not, an operator who
    // pressed Save in Settings would silently lose their whole opencode configuration.
    #[test]
    fn an_opencode_block_survives_an_encode_decode_round_trip() {
        let c1 = decode_map(
            "tracker:\n  kind: linear\n  api_key: tok\n  project_slug: proj\n  active_states: [Todo]\n\
             opencode:\n  command: /opt/homebrew/Cellar/opencode/1.18.30/bin/opencode\n  \
             model: fireworks-ai/accounts/fireworks/models/deepseek-v4p1-flash\n  variant: high\n  \
             agent: build\n  auto_approve: false\n  turn_timeout_ms: 900000\n  \
             stall_timeout_ms: 60000\n  extra_args: [--log-level, DEBUG]\n  \
             state_root: /var/opencode\n  auth_source: /home/op/auth.json\n",
            "body",
        );
        let c2 = re_encode_decode(&c1);
        assert_eq!(
            c2.opencode, c1.opencode,
            "the opencode block must round-trip intact"
        );
        // Spot-check the fields most easily lost: an explicit `false` pointer, and the two paths.
        assert_eq!(
            c2.opencode.auto_approve,
            Some(false),
            "an explicit false must survive"
        );
        assert_eq!(c2.opencode.variant, "high");
        assert_eq!(c2.opencode.state_root, "/var/opencode");
        assert_eq!(c2.opencode.auth_source, "/home/op/auth.json");
        assert_eq!(c2.opencode.extra_args, vec!["--log-level", "DEBUG"]);
        assert_eq!(c2.opencode.stall_timeout_ms, 60000);
    }

    /// A workflow with NO `opencode:` key decodes to defaults and re-encodes to the same defaults —
    /// so a round trip is stable rather than accumulating. Encode DOES materialize the block (a
    /// non-empty default `command` survives `prune_empty`), which is exactly what the `codex:` block
    /// has always done; it is the established shape, not a new one.
    #[test]
    fn an_absent_opencode_block_round_trips_to_stable_defaults() {
        let c1 = decode_map(
            "tracker:\n  kind: linear\n  api_key: tok\n  project_slug: proj\n  active_states: [Todo]\n",
            "body",
        );
        let c2 = re_encode_decode(&c1);
        assert_eq!(c2.opencode, c1.opencode);
        assert_eq!(c2.opencode.command, "opencode");
        assert_eq!(c2.opencode.auto_approve, Some(true), "absent ⇒ enabled");
        // Stable under a second trip: Encode/Decode must be a fixed point here.
        assert_eq!(re_encode_decode(&c2).opencode, c2.opencode);
    }

    // STUDIO-1504: an explicit `notify.backend` survives an encode/decode round trip even with no
    // legacy channel key set — otherwise the console's config editor would silently drop it.
    #[test]
    fn an_explicit_notify_backend_survives_a_round_trip() {
        let c1 = decode_map(
            "tracker:\n  kind: linear\nnotify:\n  backend: ntfy\n  ntfy: rhapsody-alerts\n",
            "body",
        );
        let c2 = re_encode_decode(&c1);
        assert_eq!(c2.notify, c1.notify, "the notify block must round-trip");
        assert_eq!(c2.notify.backend, "ntfy");

        // A backend named with no legacy key still round-trips (the block is emitted for it).
        let c3 = decode_map(
            "tracker:\n  kind: linear\nnotify:\n  backend: none\n",
            "body",
        );
        let c4 = re_encode_decode(&c3);
        assert_eq!(c4.notify, c3.notify);
        assert_eq!(c4.notify.backend, "none");
    }

    // STUDIO-1503: an explicit `comms:` block survives an encode/decode round trip, and an absent
    // one stays absent (the empty list is the inherit default, so it must not be frozen into the
    // file).
    #[test]
    fn an_explicit_comms_block_survives_a_round_trip() {
        let c1 = decode_map(
            "tracker:\n  kind: linear\ncomms:\n  backends:\n    - github\n    - linear\n",
            "body",
        );
        let c2 = re_encode_decode(&c1);
        assert_eq!(c2.comms, c1.comms, "the comms block must round-trip");
        assert_eq!(c2.comms.backends, vec!["github", "linear"]);

        let unset = decode_map("tracker:\n  kind: linear\n", "body");
        let def = encode(&unset).expect("encode");
        let raw = serde_yaml_ng::to_string(&def.config).expect("serialize");
        assert!(
            !raw.contains("comms"),
            "an unconfigured comms block must not be emitted: {raw}"
        );
        assert!(re_encode_decode(&unset).comms.backends.is_empty());
    }

    // STUDIO-974 review (jimmy): the console's Save path (`httpapi::config_view::apply_typed_config`)
    // starts from the on-disk `Config` and writes `encode`, so a non-default
    // `polling.pr_state_interval_ms` must survive the round trip — otherwise saving an unrelated
    // setting silently resets the operator's watcher cadence to the default. Encode emits the key
    // only when non-default, so an unset knob stays absent from the front matter.
    #[test]
    fn a_pr_state_interval_survives_an_encode_decode_round_trip() {
        let explicit = decode_map(
            "tracker:\n  kind: linear\n  api_key: tok\n  project_slug: proj\n  active_states: [Todo]\n\
             polling:\n  interval_ms: 1234\n  pr_state_interval_ms: 45000\n",
            "body",
        );
        assert_eq!(explicit.polling.pr_state_interval_ms, 45_000);
        let def = encode(&explicit).expect("encode");
        assert_eq!(
            nested(&def.config, "polling", "pr_state_interval_ms"),
            Some(&Value::Number(45_000.into())),
            "encode must emit a non-default cadence so a console Save keeps it"
        );
        assert_eq!(
            re_encode_decode(&explicit).polling.pr_state_interval_ms,
            45_000,
            "and the value must survive the full round trip"
        );

        let default = decode_map(
            "tracker:\n  kind: linear\n  api_key: tok\n  project_slug: proj\n  active_states: [Todo]\n",
            "body",
        );
        let def = encode(&default).expect("encode");
        assert_eq!(
            nested(&def.config, "polling", "pr_state_interval_ms"),
            None,
            "an unset cadence must not be materialized into the front matter"
        );
    }

    // ⚠️ A DATA-LOSS class, not a formatting one (STUDIO-950). `agent.max_concurrent_reviews` is
    // Rhapsody-only and deliberately kept out of `effective_json` (so the Go config goldens stay
    // byte-identical), which makes the console's typed Save the ONLY path that can carry it back to
    // disk. That write path starts from the on-disk `Config` and overwrites only what the request
    // carries, so the key survives a Save only if Encode writes back what Decode read. Without this
    // test the assignment in `raw_from_config` can vanish and every other test stays green.
    #[test]
    fn max_concurrent_reviews_survives_an_encode_decode_round_trip() {
        let c1 = decode_map(
            "tracker:\n  kind: linear\n  api_key: tok\n  project_slug: proj\n\
             agent:\n  max_concurrent_agents: 4\n  max_concurrent_reviews: 2\n",
            "body",
        );
        assert_eq!(c1.agent.max_concurrent_reviews, Some(2));
        let def = encode(&c1).expect("encode");
        assert_eq!(
            nested(&def.config, "agent", "max_concurrent_reviews"),
            Some(&Value::from(2i64)),
            "the key must be emitted so a Settings save does not drop it"
        );
        assert_eq!(re_encode_decode(&c1).agent.max_concurrent_reviews, Some(2));

        // An untouched workflow (never wrote the key) materializes nothing — the shared budget.
        let absent = decode_map(
            "tracker:\n  kind: linear\n  api_key: tok\n  project_slug: proj\n",
            "body",
        );
        let def = encode(&absent).expect("encode");
        assert_eq!(
            nested(&def.config, "agent", "max_concurrent_reviews"),
            None,
            "an unset key must not be materialized"
        );
        assert_eq!(re_encode_decode(&absent).agent.max_concurrent_reviews, None);
    }

    // STUDIO-967: `agent.max_run_tokens` is Rhapsody-only and unset ⇒ 0 (unlimited), deliberately
    // kept out of `effective_json` for the Go golden. The console's typed Save is the only path that
    // can carry a set ceiling back to disk, so Encode must write back what Decode read — and an
    // untouched workflow must materialize nothing.
    #[test]
    fn max_run_tokens_survives_an_encode_decode_round_trip() {
        let c1 = decode_map(
            "tracker:\n  kind: linear\n  api_key: tok\n  project_slug: proj\n\
             agent:\n  max_concurrent_agents: 4\n  max_run_tokens: 2500000\n",
            "body",
        );
        assert_eq!(c1.agent.max_run_tokens, 2_500_000);
        let def = encode(&c1).expect("encode");
        assert_eq!(
            nested(&def.config, "agent", "max_run_tokens"),
            Some(&Value::from(2_500_000i64)),
            "a set ceiling must be emitted so a Settings save does not drop it"
        );
        assert_eq!(re_encode_decode(&c1).agent.max_run_tokens, 2_500_000);

        // An untouched workflow (never wrote the key) materializes nothing — unlimited.
        let absent = decode_map(
            "tracker:\n  kind: linear\n  api_key: tok\n  project_slug: proj\n",
            "body",
        );
        let def = encode(&absent).expect("encode");
        assert_eq!(
            nested(&def.config, "agent", "max_run_tokens"),
            None,
            "an unset key must not be materialized"
        );
        assert_eq!(re_encode_decode(&absent).agent.max_run_tokens, 0);
    }

    #[test]
    fn agent_kubeconfig_round_trips_only_when_set() {
        let configured = decode_map(
            "agent:\n  kubeconfig: ~/.rhapsody/agent-kubeconfig\n",
            "body",
        );
        assert_eq!(
            re_encode_decode(&configured).agent.kubeconfig,
            "~/.rhapsody/agent-kubeconfig"
        );
        let absent = decode_map("", "body");
        assert!(absent.agent.kubeconfig.is_empty());
        assert_eq!(
            nested(&encode(&absent).unwrap().config, "agent", "kubeconfig"),
            None
        );
    }

    #[test]
    fn credential_canary_interval_round_trips_without_materializing_the_default() {
        let configured = decode_map("agent:\n  credential_canary_interval_ms: 60000\n", "body");
        assert_eq!(
            re_encode_decode(&configured)
                .agent
                .credential_canary_interval_ms,
            60_000
        );
        let default = decode_map("", "body");
        assert_eq!(
            nested(
                &encode(&default).unwrap().config,
                "agent",
                "credential_canary_interval_ms"
            ),
            None
        );
        assert_eq!(
            re_encode_decode(&default)
                .agent
                .credential_canary_interval_ms,
            1_800_000
        );
    }

    #[test]
    fn stall_cpu_threshold_round_trips_without_materializing_the_default() {
        let configured = decode_map("agent:\n  stall_cpu_threshold: 0.2\n", "body");
        assert_eq!(re_encode_decode(&configured).agent.stall_cpu_threshold, 0.2);
        let default = decode_map("", "body");
        assert_eq!(
            nested(
                &encode(&default).unwrap().config,
                "agent",
                "stall_cpu_threshold"
            ),
            None
        );
        assert_eq!(re_encode_decode(&default).agent.stall_cpu_threshold, 0.05);
    }

    #[test]
    fn claude_result_grace_round_trips_without_materializing_the_default() {
        let configured = decode_map("claude:\n  result_grace_ms: 200\n", "body");
        assert_eq!(re_encode_decode(&configured).claude.result_grace_ms, 200);
        let default = decode_map("", "body");
        assert_eq!(
            nested(
                &encode(&default).unwrap().config,
                "claude",
                "result_grace_ms"
            ),
            None
        );
        assert_eq!(re_encode_decode(&default).claude.result_grace_ms, 30000);
    }

    /// Look up a nested `config[outer][inner]` value in an encoded front-matter map.
    fn nested<'a>(cfg: &'a YamlMap, outer: &str, inner: &str) -> Option<&'a Value> {
        cfg.get(outer)
            .and_then(Value::as_mapping)
            .and_then(|m| m.get(inner))
    }

    // Mirrors Go `TestEncodeFileTrackerSourceRoundTrip`.
    #[test]
    fn file_tracker_source_round_trip() {
        let c1 = decode_map(
            "tracker:\n  kind: file\n  source: /tmp/smoke-issues.json\n",
            "do {{ issue.identifier }}",
        );
        assert_eq!(c1.tracker.source, "/tmp/smoke-issues.json");
        let c2 = re_encode_decode(&c1);
        assert_eq!(c2.tracker.kind, "file");
        assert_eq!(c2.tracker.source, "/tmp/smoke-issues.json");
    }

    // Mirrors Go `TestEncodeMultiProjectRoundTripStable`.
    #[test]
    fn multi_project_round_trip_stable() {
        let front = concat!(
            "tracker:\n",
            "  kind: linear\n",
            "  api_key: \"$LINEAR_API_KEY\"\n",
            "  active_states: [Todo, In Progress]\n",
            "  terminal_states: [Done, Canceled]\n",
            "  review_states: [In Review]\n",
            "  review_promote_state: In Progress\n",
            "  summon_token: \"@symphony\"\n",
            "repo: git@github.com:o/default.git\n",
            "agent:\n  max_concurrent_agents: 5\n  max_turns: 30\n",
            "claude:\n  model: claude-opus-4-8\n  permission_mode: bypassPermissions\n",
            "projects:\n",
            "  - name: Infra\n",
            "    slugs: [infra-1, infra-2]\n",
            "    repo: git@github.com:o/infra.git\n",
            "    milestone: \"David's Tasks\"\n",
            "    claude:\n      model: claude-sonnet-4-6\n",
            "    active_states: [Todo, Started]\n",
            "  - name: Web\n    slugs: [web-1]\n    enabled: false\n    max_concurrent_agents: 2\n",
            "  - slugs: [api-1]\n",
        );
        let c1 = decode_map(front, "global body {{ issue.identifier }}");
        let c2 = re_encode_decode(&c1);
        assert_eq!(c1, c2, "3-agent config not stable through Encode->Decode");
    }

    // Mirrors Go `TestEncodeUltracodeRoundTrip`.
    #[test]
    fn ultracode_round_trip() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "repo: git@github.com:o/r.git\n",
            "claude:\n  model: opus\n  ultracode: true\n",
            "projects:\n",
            "  - slugs: [a-1]\n    claude:\n      ultracode: false\n",
            "  - slugs: [b-1]\n",
        );
        let c1 = decode_map(front, "body");
        assert!(c1.claude.ultracode, "global ultracode should decode true");
        let def = encode(&c1).expect("encode");
        // The global true must be emitted so it survives a future re-decode.
        assert_eq!(
            nested(&def.config, "claude", "ultracode"),
            Some(&Value::Bool(true)),
            "global ultracode true must be emitted"
        );
        let c2 = re_encode_decode(&c1);
        assert_eq!(c1, c2, "ultracode config not stable");
        // Project 0 pinned ultracode=false (a non-None override); project 1 inherits (None).
        let p0 = c2.projects[0].claude.as_ref().expect("p0 claude");
        assert_eq!(
            p0.ultracode,
            Some(false),
            "project[0] override (false) lost"
        );
        if let Some(p1) = &c2.projects[1].claude {
            assert_eq!(p1.ultracode, None, "project[1] ultracode must stay None");
        }
        // Effective: the inheriting project sees the global true; the overriding one sees false.
        assert!(
            effective_for(&c1, Some(&c1.projects[1])).claude.ultracode,
            "inheriting project should resolve ultracode=true"
        );
        assert!(
            !effective_for(&c1, Some(&c1.projects[0])).claude.ultracode,
            "overriding project should resolve ultracode=false"
        );
    }

    // Mirrors Go `TestEncodeOtelOperatorRoundTrip`.
    #[test]
    fn otel_operator_round_trip() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "repo: git@github.com:o/r.git\n",
            "otel:\n  enabled: true\n  operator: fleet-1\n",
        );
        let c1 = decode_map(front, "body");
        assert_eq!(c1.otel.operator, "fleet-1");
        let def = encode(&c1).expect("encode");
        assert_eq!(
            nested(&def.config, "otel", "operator"),
            Some(&Value::String("fleet-1".to_string())),
            "encoded otel.operator must be fleet-1"
        );
        assert_eq!(re_encode_decode(&c1).otel.operator, "fleet-1");
    }

    // Mirrors Go `TestEncodeOtelEnabledRoundTrip`.
    #[test]
    fn otel_enabled_round_trip() {
        for enabled in [true, false] {
            let front = format!(
                concat!(
                    "tracker:\n  kind: linear\n  api_key: \"$X\"\n  active_states: [Todo]\n  terminal_states: [Done]\n",
                    "repo: git@github.com:o/r.git\n",
                    "otel:\n  enabled: {}\n",
                ),
                enabled
            );
            let c1 = decode_map(&front, "body");
            assert_eq!(c1.otel.enabled, enabled);
            let def = encode(&c1).expect("encode");
            assert_eq!(
                nested(&def.config, "otel", "enabled"),
                Some(&Value::Bool(enabled)),
                "prune_empty must keep the explicit otel.enabled"
            );
            assert_eq!(re_encode_decode(&c1).otel.enabled, enabled);
        }
    }

    // Mirrors Go `TestEncodePromptFileRoundTrip`.
    #[test]
    fn prompt_file_round_trip() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "repo: git@github.com:o/r.git\n",
            "prompt_file: prompts/global.md\n",
            "projects:\n",
            "  - slugs: [a-1]\n    prompt_file: prompts/a.md\n",
            "  - slugs: [b-1]\n",
        );
        let c1 = decode_map(front, "inline body {{ issue.identifier }}");
        assert_eq!(c1.prompt_file, "prompts/global.md");
        let def = encode(&c1).expect("encode");
        assert_eq!(
            def.config.get("prompt_file"),
            Some(&Value::String("prompts/global.md".to_string())),
            "global prompt_file must be emitted"
        );
        let c2 = re_encode_decode(&c1);
        assert_eq!(c1, c2, "prompt_file config not stable");
        assert_eq!(c2.projects[0].prompt_file, "prompts/a.md");
        assert_eq!(
            c2.projects[1].prompt_file, "",
            "project[1] must stay inherit"
        );
        // Effective resolution: inheriting project sees the global path; overriding one its own.
        assert_eq!(
            effective_for(&c1, Some(&c1.projects[1])).prompt_file,
            "prompts/global.md"
        );
        assert_eq!(
            effective_for(&c1, Some(&c1.projects[0])).prompt_file,
            "prompts/a.md"
        );
    }

    // Mirrors Go `TestEncodePromptFileProjectDoesNotCollapse`.
    #[test]
    fn prompt_file_project_does_not_collapse() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "repo: git@github.com:o/r.git\n",
            "projects:\n  - slugs: [solo]\n    prompt_file: prompts/solo.md\n",
        );
        let c1 = decode_map(front, "body");
        let def = encode(&c1).expect("encode");
        assert!(
            def.config.contains_key("projects"),
            "a project carrying a prompt_file override must stay in projects: form"
        );
        assert_eq!(re_encode_decode(&c1), c1, "prompt_file project not stable");
    }

    // Mirrors Go `TestEncodePreservesInheritVsOverride`.
    #[test]
    fn preserves_inherit_vs_override() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "repo: git@github.com:o/r.git\n",
            "claude:\n  model: opus\n  effort: high\n",
            "projects:\n  - slugs: [solo]\n    claude:\n      model: sonnet\n",
        );
        let c1 = decode_map(front, "body");
        let def = encode(&c1).expect("encode");
        assert!(
            def.config.contains_key("projects"),
            "a project carrying an override must serialize in projects: form"
        );
        let c2 = re_encode_decode(&c1);
        assert_eq!(c1, c2, "override config not stable");
        let p0 = c2.projects[0].claude.as_ref().expect("p0 claude");
        assert_eq!(p0.model.as_deref(), Some("sonnet"), "overridden model lost");
        assert_eq!(p0.effort, None, "unset override must stay None (inherit)");
    }

    // Mirrors Go `TestEncodeLegacySingleProjectRoundTrip`.
    #[test]
    fn legacy_single_project_round_trip() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  project_slug: my-proj\n",
            "  active_states: [Todo]\n  terminal_states: [Done]\n",
        );
        let c1 = decode_map(front, "do the work");
        let def = encode(&c1).expect("encode");
        assert!(
            !def.config.contains_key("projects"),
            "a legacy single-project config must not emit a projects: list"
        );
        assert_eq!(
            nested(&def.config, "tracker", "project_slug"),
            Some(&Value::String("my-proj".to_string()))
        );
        assert_eq!(re_encode_decode(&c1), c1, "legacy config not stable");
    }

    // Mirrors Go `TestEncodeCollapsesSingleTrivialProject`.
    #[test]
    fn collapses_single_trivial_project() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "repo: git@github.com:o/r.git\n",
            "projects:\n  - slugs: [solo]\n",
        );
        let c1 = decode_map(front, "body");
        let def = encode(&c1).expect("encode");
        assert!(
            !def.config.contains_key("projects"),
            "a single trivial agent should collapse (no projects:)"
        );
        assert_eq!(
            nested(&def.config, "tracker", "project_slug"),
            Some(&Value::String("solo".to_string()))
        );
        assert_eq!(
            def.config.get("repo"),
            Some(&Value::String("git@github.com:o/r.git".to_string())),
            "top-level repo must be the project's repo"
        );
        // The collapsed form resolves to the same single routed project.
        let c2 = decode_map(
            &serde_yaml_ng::to_string(&def.config).unwrap(),
            &def.prompt_template,
        );
        assert_eq!(
            resolve_projects(&c1),
            resolve_projects(&c2),
            "resolved projects differ after collapse"
        );
    }

    // Mirrors Go `TestDecodeEmptyClaudeBlockIsNil` (the Encode canonicalization half).
    #[test]
    fn empty_claude_block_collapses_and_is_stable() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "repo: git@github.com:o/r.git\n",
            "projects:\n  - slugs: [solo]\n    claude: {}\n",
        );
        let c = decode_map(front, "body");
        assert_eq!(c.projects.len(), 1);
        assert!(
            c.projects[0].claude.is_none(),
            "all-empty claude: {{}} must decode to None"
        );
        let def1 = encode(&c).expect("encode");
        assert!(
            !def1.config.contains_key("projects"),
            "empty claude override must not block collapse on the first Encode"
        );
        // The on-disk shape must be stable across a second Encode->Decode->Encode pass.
        let c2 = decode_map(
            &serde_yaml_ng::to_string(&def1.config).unwrap(),
            &def1.prompt_template,
        );
        let def2 = encode(&c2).expect("re-encode");
        assert_eq!(
            def1.config, def2.config,
            "on-disk shape oscillated across saves"
        );
    }

    // Mirrors Go `TestEncodeDoesNotCollapseNamedOrPausedProject`.
    #[test]
    fn does_not_collapse_named_or_paused_project() {
        let cases = [
            ("named", "name: Bot\n    slugs: [solo]\n"),
            ("paused", "slugs: [solo]\n    enabled: false\n"),
            (
                "explicit-enabled-true",
                "slugs: [solo]\n    enabled: true\n",
            ),
            ("multi-slug", "slugs: [a, b]\n"),
            (
                "distinct-repo",
                "slugs: [solo]\n    repo: git@github.com:o/other.git\n",
            ),
        ];
        for (desc, proj) in cases {
            let front = format!(
                concat!(
                    "tracker:\n  kind: linear\n  api_key: \"$X\"\n  active_states: [Todo]\n  terminal_states: [Done]\n",
                    "repo: git@github.com:o/r.git\n",
                    "projects:\n  - {}",
                ),
                proj
            );
            let c1 = decode_map(&front, "body");
            let def = encode(&c1).expect("encode");
            assert!(
                def.config.contains_key("projects"),
                "{desc} project must stay in projects: form"
            );
            assert_eq!(re_encode_decode(&c1), c1, "{desc} project not stable");
        }
    }

    // Mirrors Go `TestEncodeLabelsRoundTrip` + `TestEffectiveLabelsOverride`.
    #[test]
    fn labels_round_trip_and_effective_override() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "  labels: [global-label, other]\n",
            "repo: git@github.com:o/r.git\n",
            "projects:\n  - slugs: [a]\n    labels: [proj-label]\n  - slugs: [b]\n",
        );
        let c1 = decode_map(front, "body");
        assert_eq!(c1.tracker.labels, vec!["global-label", "other"]);
        assert_eq!(c1.projects[0].labels, vec!["proj-label"]);
        assert!(c1.projects[1].labels.is_empty(), "project[1] inherits");
        // Effective override vs inherit.
        assert_eq!(
            effective_for(&c1, Some(&c1.projects[0])).labels,
            vec!["proj-label"]
        );
        assert_eq!(
            effective_for(&c1, Some(&c1.projects[1])).labels,
            vec!["global-label", "other"]
        );
        // Round-trip preserves both.
        let c2 = re_encode_decode(&c1);
        assert_eq!(c1, c2, "labels config not stable");
        assert_eq!(c2.projects[0].labels, vec!["proj-label"]);
        assert!(c2.projects[1].labels.is_empty());
    }

    // Mirrors Go `TestEncodeLabelsProjectDoesNotCollapse`.
    #[test]
    fn labels_project_does_not_collapse() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "repo: git@github.com:o/r.git\n",
            "projects:\n  - slugs: [solo]\n    labels: [must-survive]\n",
        );
        let c1 = decode_map(front, "body");
        let def = encode(&c1).expect("encode");
        assert!(
            def.config.contains_key("projects"),
            "a project carrying a labels override must stay in projects: form"
        );
        assert_eq!(re_encode_decode(&c1), c1, "labels-only project not stable");
    }

    // Mirrors Go `TestGitHubSummonsDefaultAndRoundTrip`.
    #[test]
    fn github_summons_default_and_round_trip() {
        // Default false when absent.
        let c = decode_map(
            "repo: git@github.com:o/r.git\ntracker:\n  kind: linear\n  summon_token: \"@symphony\"\n",
            "",
        );
        assert!(!c.tracker.github_summons, "default false when key absent");
        // Explicit true survives encode->decode.
        let c2 = decode_map(
            "repo: git@github.com:o/r.git\ntracker:\n  kind: linear\n  github_summons: true\n",
            "",
        );
        assert!(c2.tracker.github_summons);
        assert!(
            re_encode_decode(&c2).tracker.github_summons,
            "github_summons=true must survive round-trip"
        );
    }

    // Locks the Go-duration formatter (inverse of decode's parse_go_duration) so a claim_ttl /
    // claim_settle_delay knob round-trips. Exact strings + a parse round-trip on each.
    #[test]
    fn go_duration_string_matches_go() {
        let cases = [
            (Duration::minutes(2), "2m0s"),
            (Duration::seconds(1), "1s"),
            (Duration::seconds(90), "1m30s"),
            (Duration::milliseconds(500), "500ms"),
            (Duration::milliseconds(1500), "1.5s"),
            (Duration::hours(1), "1h0m0s"),
            (Duration::seconds(-1), "-1s"),
        ];
        for (d, want) in cases {
            assert_eq!(go_duration_string(d), want, "go_duration_string({d:?})");
        }
        assert_eq!(go_duration_string(Duration::nanoseconds(0)), "0s");
        // The full Encode->Decode round-trip through the real parser is covered by
        // `claim_durations_round_trip`.
    }

    // A non-zero claim_ttl / claim_settle_delay survives an Encode->Decode round-trip.
    #[test]
    fn claim_durations_round_trip() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  project_slug: p\n",
            "  active_states: [Todo]\n  terminal_states: [Done]\n",
            "  claim_mode: pool\n  claim_ttl: 2m\n  claim_settle_delay: 1s\n",
        );
        let c1 = decode_map(front, "body");
        assert_eq!(c1.tracker.claim_ttl, Duration::minutes(2));
        assert_eq!(c1.tracker.claim_settle_delay, Duration::seconds(1));
        let c2 = re_encode_decode(&c1);
        assert_eq!(c2.tracker.claim_ttl, Duration::minutes(2));
        assert_eq!(c2.tracker.claim_settle_delay, Duration::seconds(1));
    }

    // STUDIO-948 (Rhapsody-only): a set `promote_from_states` survives an Encode->Decode round-trip at
    // both the top level and per project; an UNSET one prunes away and re-decodes as empty (the
    // pre-948 default), so an existing config never gains the key on a settings save.
    #[test]
    fn promote_from_states_round_trip() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  project_slug: p\n",
            "  active_states: [Todo]\n  terminal_states: [Done]\n  dependency_mode: dag\n",
            "  promote_from_states:\n    - Backlog\n",
            "repo: \"git@github.com:o/r.git\"\n",
            "projects:\n",
            "  - slugs:\n      - a-1\n    promote_from_states:\n      - Staged\n",
        );
        let c1 = decode_map(front, "body");
        let c2 = re_encode_decode(&c1);
        assert_eq!(c2.tracker.promote_from_states, vec!["Backlog".to_string()]);
        assert_eq!(
            c2.projects[0].promote_from_states,
            vec!["Staged".to_string()]
        );

        // Unset stays unset through a round-trip.
        let bare = "tracker:\n  kind: linear\n  api_key: \"$X\"\n  project_slug: p\n  active_states: [Todo]\n  terminal_states: [Done]\n";
        let c3 = re_encode_decode(&decode_map(bare, "body"));
        assert!(c3.tracker.promote_from_states.is_empty());
    }

    // STUDIO-1584 (Rhapsody-only, DATA-LOSS class): a per-project `onepassword` binding MUST survive
    // an Encode->Decode round-trip, or a Settings save would silently drop an operator's credential
    // binding. A project that binds nothing must materialize no key.
    #[test]
    fn onepassword_binding_round_trips_and_absent_materializes_nothing() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  project_slug: p\n",
            "  active_states: [Todo]\n  terminal_states: [Done]\n",
            "repo: \"git@github.com:o/r.git\"\n",
            "projects:\n",
            "  - slugs:\n      - a-1\n    onepassword: studio-infra-readonly\n",
        );
        let c1 = decode_map(front, "body");
        let c2 = re_encode_decode(&c1);
        assert_eq!(
            c2.projects[0].onepassword.as_deref(),
            Some("studio-infra-readonly")
        );

        let bare = "tracker:\n  kind: linear\n  api_key: \"$X\"\n  project_slug: p\n  active_states: [Todo]\n  terminal_states: [Done]\n";
        let c3 = re_encode_decode(&decode_map(bare, "body"));
        assert!(c3.projects.iter().all(|p| p.onepassword.is_none()));
    }

    // STUDIO-984 (Rhapsody-only, DATA-LOSS class): a provider definition and the normalized
    // provider/model selection MUST survive an Encode->Decode round-trip, or a Settings save would
    // silently drop an operator's whole provider configuration. An untouched workflow must
    // materialize nothing, so the golden/legacy shape is unchanged.
    #[test]
    fn providers_round_trip_and_an_absent_block_materializes_nothing() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  project_slug: p\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "agent:\n  backend: opencode\n  provider: fireworks\n  model: accounts/fireworks/models/deepseek-v4p1-flash\n",
            "providers:\n",
            "  fireworks:\n    protocol: openai-compatible\n    display_name: Fireworks\n",
            "    base_url: https://api.fireworks.ai/inference/v1\n",
            "    allow_insecure_http: false\n",
            "    credential:\n      source: keychain\n",
            "    broker_limits:\n      reserved_token_units_per_session: 5000000\n",
            "      max_reserved_token_units_per_utc_day: 2000000\n",
        );
        let c1 = decode_map(front, "body");
        assert_eq!(c1.agent.provider, "fireworks");
        assert_eq!(
            c1.agent.model,
            "accounts/fireworks/models/deepseek-v4p1-flash"
        );
        let def = &c1.providers["fireworks"];
        assert_eq!(def.credential.source, "keychain");
        assert_eq!(
            def.broker_limits.max_reserved_token_units_per_utc_day,
            Some(2_000_000)
        );

        let c2 = re_encode_decode(&c1);
        assert_eq!(
            c2, c1,
            "provider config must be stable through Encode->Decode"
        );

        // An untouched workflow materializes no providers block and no selection.
        let absent = decode_map(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  project_slug: p\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "body",
        );
        let def = encode(&absent).expect("encode");
        assert!(!def.config.contains_key("providers"));
        assert_eq!(nested(&def.config, "agent", "provider"), None);
        assert_eq!(nested(&def.config, "agent", "model"), None);
        assert!(re_encode_decode(&absent).providers.is_empty());
    }

    // A provider with no `broker_limits:` block must emit NO broker_limits key on encode — the
    // defaulted V1 column is not pinned into the operator's file — yet still decode back identically.
    #[test]
    fn encoded_provider_omits_the_default_broker_limits_block() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  project_slug: p\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "agent:\n  backend: opencode\n",
            "providers:\n  fireworks:\n    protocol: openai-compatible\n    base_url: https://api.example/v1\n    credential:\n      source: keychain\n",
        );
        let c = decode_map(front, "body");
        let def = encode(&c).expect("encode");
        let entry = def
            .config
            .get("providers")
            .and_then(Value::as_mapping)
            .and_then(|m| m.get("fireworks"))
            .and_then(Value::as_mapping)
            .expect("provider entry present");
        assert!(
            !entry.contains_key("broker_limits"),
            "a defaulted broker_limits block must not be written into the file: {entry:?}"
        );
        assert_eq!(
            re_encode_decode(&c).providers,
            c.providers,
            "omitting the defaulted block must still round-trip"
        );
    }

    // MUTATION GUARD (secret hygiene / serialization shape): the serialized provider entry carries
    // EXACTLY the non-secret keys the design allows. Adding a secret-bearing field that reaches the
    // front matter changes this key set and reds the test.
    #[test]
    fn encoded_provider_entry_has_no_secret_bearing_keys() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  project_slug: p\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "providers:\n  fireworks:\n    protocol: openai-compatible\n    display_name: Fireworks\n",
            "    base_url: https://api.fireworks.ai/inference/v1\n",
            "    credential:\n      source: keychain\n",
        );
        let c = decode_map(front, "body");
        let def = encode(&c).expect("encode");
        let entry = def
            .config
            .get("providers")
            .and_then(Value::as_mapping)
            .and_then(|m| m.get("fireworks"))
            .and_then(Value::as_mapping)
            .expect("provider entry present");
        let mut keys: Vec<String> = entry
            .keys()
            .map(|k| k.as_str().unwrap_or_default().to_string())
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec!["base_url", "credential", "display_name", "protocol"],
            "the serialized provider entry must carry no secret-bearing key; the defaulted \
             broker_limits block is omitted rather than pinned into the file"
        );
        let credential = entry
            .get("credential")
            .and_then(Value::as_mapping)
            .expect("credential mapping");
        let ckeys: Vec<&str> = credential
            .keys()
            .map(|k| k.as_str().unwrap_or_default())
            .collect();
        assert_eq!(
            ckeys,
            vec!["source"],
            "credential carries only a source kind"
        );
    }

    /// The encoded `providers.<id>` mapping, or `None` when the entry/key is absent.
    fn encoded_provider_entry(c: &Config, id: &str) -> Option<Value> {
        let def = encode(c).expect("encode");
        def.config
            .get("providers")
            .and_then(Value::as_mapping)
            .and_then(|m| m.get(id))
            .and_then(Value::as_mapping)
            .cloned()
            .map(Value::Mapping)
    }

    /// Re-decode an encoded [`Definition`] after rewriting `opencode.turn_timeout_ms`, modelling an
    /// operator editing the deadline between two console Saves.
    fn re_decode_with_turn_timeout(def: &Definition, ms: i64) -> Config {
        let mut d = def.clone();
        let key = Value::String("opencode".to_string());
        match d.config.get_mut(&key) {
            Some(Value::Mapping(m)) => {
                m.insert(
                    Value::String("turn_timeout_ms".to_string()),
                    Value::Number(ms.into()),
                );
            }
            _ => {
                let mut m = Mapping::new();
                m.insert(
                    Value::String("turn_timeout_ms".to_string()),
                    Value::Number(ms.into()),
                );
                d.config.insert(key, Value::Mapping(m));
            }
        }
        decode(&d).expect("decode")
    }

    // MUTATION GUARD (STUDIO-984 review, DATA-LOSS class): on a SUB-HOUR OpenCode install, a console
    // Save must not bake the DERIVED `capability_lifetime_ms` into WORKFLOW.md. If encode compared the
    // block against the fixed compile-time default instead of this config's deadline-derived default,
    // a block-less provider would write all eleven limits with the pinned 1800000 lifetime; a later
    // `opencode.turn_timeout_ms` edit would then silently freeze it, or invalidate the config when
    // lowered. This test decodes at 1800000 and proves the encoded file tracks a later edit.
    #[test]
    fn encoded_provider_does_not_pin_a_sub_hour_derived_lifetime() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  project_slug: p\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "agent:\n  backend: opencode\n",
            "opencode:\n  turn_timeout_ms: 1800000\n",
            "providers:\n  fireworks:\n    protocol: openai-compatible\n    base_url: https://api.example/v1\n    credential:\n      source: keychain\n",
        );
        let c = decode_map(front, "body");
        assert_eq!(
            c.providers["fireworks"]
                .broker_limits
                .capability_lifetime_ms,
            None,
            "an omitted lifetime stays `None` (derived at read time), not baked into the typed value"
        );
        let deadline = crate::providers::provider_turn_deadline_ms(c.opencode.turn_timeout_ms);
        assert_eq!(
            c.providers["fireworks"]
                .broker_limits
                .effective_capability_lifetime_ms(deadline),
            1_800_000,
            "the DERIVED lifetime must be min(1h, deadline)"
        );

        let def = encode(&c).expect("encode");
        let entry = encoded_provider_entry(&c, "fireworks").expect("provider entry present");
        assert!(
            entry.get("broker_limits").is_none(),
            "a defaulted block must not be pinned into the file on a sub-hour install: {entry:?}"
        );
        // Editing the deadline later must move the derived lifetime — nothing was pinned.
        let lowered = re_decode_with_turn_timeout(&def, 900_000);
        assert_eq!(
            lowered.providers["fireworks"]
                .broker_limits
                .effective_capability_lifetime_ms(crate::providers::provider_turn_deadline_ms(
                    lowered.opencode.turn_timeout_ms
                )),
            900_000
        );
        let raised = re_decode_with_turn_timeout(&def, 3_600_000);
        assert_eq!(
            raised.providers["fireworks"]
                .broker_limits
                .effective_capability_lifetime_ms(crate::providers::provider_turn_deadline_ms(
                    raised.opencode.turn_timeout_ms
                )),
            3_600_000
        );
    }

    // MUTATION GUARD (STUDIO-984, jimmy round-6 N1): an explicitly-set lifetime EQUAL to today's
    // derived default must survive a Save. If encode cannot tell "explicit" from "equals the derived
    // default", it drops the value, and a later deadline raise silently WIDENS the operator's narrowed
    // capability. The explicit `1800000` on a 30-minute install must still be 30 minutes after the
    // deadline is raised to two hours.
    #[test]
    fn an_explicit_lifetime_equal_to_the_derived_default_survives_a_deadline_raise() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  project_slug: p\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "agent:\n  backend: opencode\n",
            "opencode:\n  turn_timeout_ms: 1800000\n",
            "providers:\n  fireworks:\n    protocol: openai-compatible\n    base_url: https://api.example/v1\n    credential:\n      source: keychain\n",
            "    broker_limits:\n      capability_lifetime_ms: 1800000\n",
        );
        let c = decode_map(front, "body");
        assert_eq!(
            c.providers["fireworks"]
                .broker_limits
                .capability_lifetime_ms,
            Some(1_800_000)
        );
        let def = encode(&c).expect("encode");
        let entry = encoded_provider_entry(&c, "fireworks").expect("provider entry present");
        assert_eq!(
            entry
                .get("broker_limits")
                .and_then(Value::as_mapping)
                .and_then(|m| m.get(Value::String("capability_lifetime_ms".to_string()))),
            Some(&Value::Number(1_800_000.into())),
            "an explicit lifetime equal to the derived default must still be written: {entry:?}"
        );
        // Raising the deadline must NOT widen the operator's explicit 30 minutes.
        let raised = re_decode_with_turn_timeout(&def, 7_200_000);
        assert_eq!(
            raised.providers["fireworks"]
                .broker_limits
                .capability_lifetime_ms,
            Some(1_800_000),
            "the explicit 30-minute lifetime must survive a deadline raise"
        );
        assert_eq!(
            raised.providers["fireworks"]
                .broker_limits
                .effective_capability_lifetime_ms(crate::providers::provider_turn_deadline_ms(
                    raised.opencode.turn_timeout_ms
                )),
            1_800_000
        );
    }

    // A PARTIAL explicit block must keep only its set fields, so the defaulted lifetime is not dragged
    // into the file next to it. Decoding re-materializes the rest from the same deadline.
    #[test]
    fn a_partial_broker_limits_block_encodes_only_its_set_fields() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  project_slug: p\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "agent:\n  backend: opencode\n",
            "opencode:\n  turn_timeout_ms: 1800000\n",
            "providers:\n  fireworks:\n    protocol: openai-compatible\n    base_url: https://api.example/v1\n    credential:\n      source: keychain\n",
            "    broker_limits:\n      forwarded_requests_per_turn: 10\n",
        );
        let c = decode_map(front, "body");
        let entry = encoded_provider_entry(&c, "fireworks").expect("provider entry present");
        let block = entry
            .get("broker_limits")
            .and_then(Value::as_mapping)
            .expect("the explicitly-set field keeps the block present");
        let keys: Vec<&str> = block
            .keys()
            .map(|k| k.as_str().unwrap_or_default())
            .collect();
        assert_eq!(
            keys,
            vec!["forwarded_requests_per_turn"],
            "only the explicitly-set field may be written: {entry:?}"
        );
        assert_eq!(
            block.get(Value::String("forwarded_requests_per_turn".to_string())),
            Some(&Value::Number(10.into()))
        );
        assert_eq!(
            re_encode_decode(&c).providers,
            c.providers,
            "a partial block must still round-trip"
        );
    }

    // MUTATION GUARD (STUDIO-984 review): the `&& p.providers.is_empty()` guard in
    // `collapsible_to_single` stops a single TRIVIAL project that has providers from collapsing to the
    // legacy `project_slug` form, which would drop its providers. Removing that guard reds this test.
    #[test]
    fn a_single_trivial_project_with_providers_is_not_collapsed() {
        let front = concat!(
            "tracker:\n  kind: linear\n  api_key: \"$X\"\n  active_states: [Todo]\n  terminal_states: [Done]\n",
            "agent:\n  backend: opencode\n",
            "projects:\n- slugs: [p]\n  providers:\n    projp:\n      protocol: openai-compatible\n      base_url: https://project.example/v1\n      credential:\n        source: keychain\n",
        );
        let c = decode_map(front, "body");
        assert_eq!(c.projects.len(), 1);
        assert_eq!(c.projects[0].providers.len(), 1);
        let c2 = re_encode_decode(&c);
        assert_eq!(c2.projects.len(), 1, "the project must survive encode");
        assert!(
            c2.projects[0].providers.contains_key("projp"),
            "a single trivial project's providers must survive encode: {:?}",
            c2.projects
        );
    }
}
