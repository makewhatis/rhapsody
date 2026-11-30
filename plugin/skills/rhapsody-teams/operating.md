# Operating a Rhapsody installation

`SKILL.md` covers filing and routing work *into* Rhapsody. This file covers what the daemon
does with it once it is running: where a review verdict lives, who closes a ticket, the config
traps that cost real hours, how a release is actually cut, and what to check when nothing is
happening.

These are facts about Rhapsody, not a merge policy. How you review, how many gates you want and
who is allowed to merge are your team's decisions, and this skill deliberately does not have
one.

---

## Calling a write endpoint yourself

Every `POST` to the daemon's `/api/v1` (refresh, drain, config, the Teams and review controls, a
run's stop/resume/merge/handoff/message/retain/post) passes an operator-write guard (STUDIO-982).
The guard is there to stop a web page in your browser from driving the daemon. A write must use
`Host` `127.0.0.1:<port>` (not `localhost`), send exactly one `X-Rhapsody-Operator: 1` header and
a JSON body (`{}` when the endpoint takes none), and carry no cookie. Anything else gets a 403
`operator_write_forbidden` and changes nothing:

```sh
curl -sS -X POST http://127.0.0.1:$PORT/api/v1/refresh \
  -H 'X-Rhapsody-Operator: 1' -H 'Content-Type: application/json' -d '{}'
```

Use `127.0.0.1` in the URL, and always pass `Content-Type: application/json`: curl's `-d` otherwise
labels the body as a form, and the guard refuses form posts. Reads (`GET`) need none of this.

### Releasing a stale claim after a token-ceiling stop

`agent.max_run_tokens` stops the run but preserves its workspace and branch. Its ticket stays
claimed to prevent an immediate repeat of the same spend. The next reconciliation sweep reports
`author_token_ceiling_stopped`, including draft-PR and no-PR tickets. PR-backed stalls go to the
review manager when it owns them; a no-PR stall goes to the ticket-oriented lead when enabled,
otherwise it remains on the human feed.

After adjusting the ceiling or splitting the work, post a **new summons on the ticket** or move
it **back to Todo**. Only a summons newer than the stop or an observed transition to Todo releases
the token hold; leaving an already-Todo ticket unchanged does not. The log names the signal as
`token-ceiling hold released by summons` or `token-ceiling hold released by Todo transition`.

For a stale in-memory claim, the operator can release just that ticket without restarting:

```sh
curl -sS -X POST "http://127.0.0.1:$PORT/api/v1/issues/ENG-123/release-claim" \
  -H 'X-Rhapsody-Operator: 1' -H 'Content-Type: application/json' -d '{}'
```

Success is `200 {"identifier":"ENG-123","released":true}`; an already-unclaimed or unknown
ticket returns `released:false`. A live run returns `409 live_run` and changes nothing. A control
or store failure returns `500 release_claim_failed`. The operation clears only the in-memory
claim, never kills an agent or moves the ticket. Normal human-label, linked-PR, capacity and
other dispatch gates still apply on the next poll.

## Where a verdict actually lives

- `gh pr view --json comments` returns **issue comments only** and can mis-render. Use
  `gh api repos/{owner}/{repo}/issues/{n}/comments`.
- `gh pr review --approve` / `--request-changes` **errors** for a Rhapsody agent — `gh`
  authenticates as the pull request's own author, and GitHub refuses a self-review. Agent
  verdicts therefore always land as **comments**, never as GitHub review states.
- Cross-check `GET /api/v1/teams/room` and, under `review.mode: ticketless`, the
  `rhapsody_review_watch` row's `status`.

## Independent merge locks on a pull request

A pull request that is green, approved and open may still not merge, and there are **three independent
reasons**, any of which alone is enough:

- **It is a draft.** Auto-merge refuses a draft outright, however green and however approved —
  `runautomerge` declines it, and nothing in the pipeline ever marks one ready. The daemon instead
  pokes the author (a summons comment, see `SKILL.md`), because un-drafting is the author's own
  declaration that the work is ready.
- **Its origin ticket carries `rhapsody:human`.** Auto-merge refuses a held ticket's pull request on
  every tick, logging:

  ```
  auto-merge: the origin ticket is held for a human; not merging
  ```

  It fails **closed**: a daemon that has not yet completed a selection pass treats the hold set as
  unknown and refuses the merge too, so a daemon gated since boot never merges a held ticket's pull
  request either.

  The lock bites only when the pull request traces back to an **origin ticket** — one the daemon's own
  join resolves from `introduced_by` (a `handoff:` or `adopt:` row) — and that ticket was among the
  labels the last selection pass read. A pull request with no origin ticket still has the draft and
  per-PR hold locks.

- **The PR carries `rhapsody:hold`.** This is the **per-PR hold**: auto-merge refuses it even when
  it is ready for review. A held draft is never draft-poked or escalated as an author who will not
  publish. The watcher logs `draft-poke: held by rhapsody:hold; not poking` once per held head,
  and `GET /api/v1/reviews` shows `held: "rhapsody:hold"` on its watch rows. Remove the label to
  release it; draft pokes restart at zero with a full grace window.

Use a draft plus `rhapsody:hold` to hold **one PR**, leaving other work on its ticket dispatchable.
Use `rhapsody:human` on the origin ticket for a **whole-ticket hold** that also refuses every agent
dispatch. The draft is additionally enforced by GitHub and stays in place until the author marks it
ready. A draft alone can still summon its author; the poke reminds the author to honour a ticket or
operator instruction to keep it a draft.

⚠️ **Resuming a held ticket lifts the hold but does not reset the breaker.** The job page's "Human
step done → resume" removes `rhapsody:human`, records the operator's note and requeues the ticket,
but it deliberately leaves the durable breaker-crossing row in place (`resumehold.rs`): the breaker's
counters are not reset, so a ticket held by the runaway breaker that is resumed and then crosses the
same limit again is **re-held**.

## Closing tickets

**`review.done_state` owns closure.** Do not hand-close a merged ticket; the daemon moves it,
and it has been observed doing so in 16–108 seconds. Hand-move only when you have *seen* the
`auto-done` line fail — it logs a `WARN` naming the error.

## The 60-second lie

The lifecycle memo has a **60s TTL**. For up to a minute after any tracker state change, the
console and `GET /api/v1/history/issues` serve the **previous** value. Before diagnosing "stuck
in review", check `auto-done` in the log and the ticket in the tracker — and check the clock.

Note also that a row's **UPDATED** column is its *run's* last activity, not its ticket's. A row
can legitimately read "4h ago" while its state changed seconds ago.

## Releasing a pull request the manager has settled

### A branch that needs its author: conflicts and red CI

A conflicted watched PR routes back to its author once per conflicted head, even after approval
or while publication is parked (STUDIO-961). CI failures use that same route-back:
a summons comment first, then the configured `teams.yaml` `review.changes_state` move if available.
The comment names failed checks/jobs and run links, includes cheap Go `--- FAIL:` and Playwright
`✘` log excerpts, and asks the author to fix the cause, run checks locally and push without
loosening or skipping tests. Approval does not waive CI.

Configure CI routing in **WORKFLOW.md**, not `teams.yaml`; both keys hot-reload:

```yaml
review:
  ci_failure_routing: true           # default on; ticketless review watch set only
  ci_failure_escalation_hours: 2     # positive hours; default 2
```

The routing gate uses **required checks** when any check in the head's inventory is marked required;
optional failures are then ignored. If none is required, it uses **all checks (this repository marks
none required)** for failures, pending checks and unrelated-file evidence. This fallback affects
routing only, not merge policy. The summons comment and routing log name the mode used.
Only concluded failures at the current head act. Queued/pending gate checks wait;
a passed rerun, a live author run or `rhapsody:human` hold causes no summons. New pushes
reset the head-scoped guard. Like conflict routing, the in-memory guard resets on daemon restart.
Unknown/truncated check inventories do not authorize a route-back.

When every failed check has file evidence and none of those files is in a complete PR diff, the
comment says it looks unrelated and suggests a rerun first. For GitHub Actions the daemon requests
one failed-jobs rerun per head before summoning, with a room post and log line. It waits for the
new attempt; if the old answer persists for five minutes (including a refused rerun), it summons
instead of silently waiting forever. Without file evidence it makes no claim about relevance.
Job logs are bounded to four failed jobs and twenty failure lines per job; missing logs still
leave check names and links. Excerpts are cached per failed attempt; conclusions are refreshed.

Routing itself posts to the room and log. If no author run starts after the summons for the
configured hours, the reconciliation sweep emits `ci_failure_no_run` as **needing a human**, in
the log, room and `/api/v1/state` review-divergence feed. Inspect the failed run and author
dispatch/credentials, then rerun CI or re-engage the author as appropriate. The sweep reports;
it neither removes human holds nor loosens checks.

### Clearing a settled review

`POST /api/v1/reviews/clear` with `{"owner":…,"repo":…,"number":…}` forgets a pull request's
review bound — **both** the durable round count and the manager's adjudication. The loop then
resumes from zero and arms a round at the current head.

This is the only way to release a pull request a `ship` or `escalate` decision has stopped, and
the reconciliation sweep's WARN names it. Reach for it when the sweep says *"the manager shipped
the review loop … a human must merge it or clear the adjudication"* and you want the loop to run
again rather than merging by hand.

⚠️ It clears the spent count too, so the pull request gets a fresh budget — deliberate (an
operator clearing a bound is saying "carry on"), but it means a clear on a genuinely churning
pull request buys another full threshold's worth of rounds.

## How fast the daemon notices GitHub

Pull-request state (merged, closed, head moved, mergeability) is read by an off-loop watcher on
its own clock — **not** `polling.interval_ms`, which drives the tracker poll. Until 2026-09-21
that clock was a hard-coded 120s, so a merged pull request could sit on the board reading
*"needs attention"* for two minutes.

`polling.pr_state_interval_ms` in `WORKFLOW.md` now sets it, hot-reloading, defaulting to
**15s** with a 10s floor (STUDIO-974). The polls are cheap rather than merely frequent: PR state
is read over REST with `If-None-Match`, and an unchanged pull request answers `304`, which does
not count against the primary rate limit.

⚠️ Two things that are still true and bound how low it can go. The per-tick call budget
(`MAX_PR_STATE_CALLS_PER_TICK`) and the rotating cursor still apply — a faster interval makes
the rotation matter MORE, not less. And STUDIO-953's pre-dispatch head re-read is deliberately
**unconditional**, so it always costs a request: the change is 2N → N per tick, not free.

Measured on this installation before the change: ~480–520 core requests/hour of 5,000, about
10% of budget. ⚠️ `gh api rate_limit` is a **stale probe** — it reported `5000/5000` while live
response headers on the same token read `used: 27`. Read `x-ratelimit-used` from a real response
instead.

## Stopping a run

`POST /api/v1/runs/{id}/stop` moves the ticket to Backlog and kills the agent's whole process
group. On builds before the fix for that path it moved the ticket and killed nothing while
reporting success, so on an older daemon verify the agent actually stopped rather than trusting
the 200.

## Two GitHub repository settings that are not in any config file

- **Allow update branch.** A `BEHIND` pull request is never merged on its existing approval. With
  this setting on, the daemon updates the branch itself (GitHub does not do it on its own) — which
  moves the head and arms a fresh review round, capped at 8 rounds per pull request, before the
  merge can happen again. With it off, the daemon refuses instead, and a human must update each
  pull request by hand. Reading the setting itself needs an admin token; if that read fails, the
  daemon declines the same as if the setting were off, even when it is actually on.
- **Automatically delete head branches.** The daemon's own `gh pr merge` calls never pass
  `--delete-branch`; cleaning up a merged branch is left entirely to this setting.

Neither is visible in `WORKFLOW.md`, `teams.yaml` or any daemon endpoint — an operator whose loop
half-works will not find either by reading config.

## Restarting or upgrading without losing in-flight work

**A drain lets a run in flight finish its current turn before a restart, instead of it being
killed and redone from scratch.** `POST /api/v1/drain` arms one; `/api/v1/state` carries a `drain`
key only while one is armed (a healthy daemon has no such key at all), the console shows a banner,
and the tray gets a drain action. While armed: a run in flight finishes its current turn and is not
re-dispatched, a due retry is parked rather than fired, and no new run starts. What is lost is the
agent's conversation thread only — the worktree, branch, commits, claim and retry state all
survive, and the next dispatch resumes as a fresh turn rather than from scratch. End one early with
`POST /api/v1/drain {"active": false}` or the console banner's Cancel drain. Default is **off**: a
daemon nobody drains behaves exactly as before.

## Config traps

- **`teams.yaml` is boot-only.** `WORKFLOW.md` hot-reloads; `teams.yaml` does not. Every
  roster, `max_concurrent` or `review.mode` edit costs a daemon restart.
- **The three provider-selection sources resolve at different times — don't restart for all of
  them.** `teams.yaml` (roster, identity routing fields, manager tuple, review overrides) is
  **boot-loaded**: restart to apply. `WORKFLOW.md`'s `providers:` definitions **hot-reload**. A
  teammate's profile file is **resolved from disk at dispatch**, so a profile edit needs no
  restart. `rhapsodyd teams show <name>` prints the effective harness/provider/model and each
  field's origin tier, plus the manager's tuple.
- ⚠️ **A rejected `teams.yaml` degrades to Teams-disabled** and reports Teams **off** — with
  **exit code 0 either way**. A config typo is indistinguishable from a deliberate Teams-off
  install. Verify with `rhapsodyd teams show <name>`: a resolved roster description means it
  parsed, `profile_unknown` means it did not.
- **Deleting `teams.yaml` destroys no history.** Memory and the room live in the sibling
  `~/.rhapsody/teams/` (`banks/`, `room/`), run history in `rhapsody.db`. But with no
  `teams.yaml` the room **renders empty while the files are intact** — rename rather than
  delete when testing.
- **`quorum.enabled: true` and `review.mode: ticketless` are mutually exclusive**, and
  validation hard-rejects the pair rather than guessing which one you meant.

## Agent cluster access

Set `agent.kubeconfig: ~/.rhapsody/agent-kubeconfig` in WORKFLOW.md to give all Claude/OpenCode
run kinds the dedicated ServiceAccount credentials. The operator provisions that file separately,
with contexts `home-agent` and `studio-prod-agent`: read pods, logs, events and deployments on both
clusters; write only in `agent-scratch` on home. Cluster RBAC enforces those rights.

Every turn replaces inherited `KUBECONFIG` and removes `DIGITALOCEAN_ACCESS_TOKEN`,
`DIGITALOCEAN_TOKEN` and `DO_TOKEN`. Harness rules deny file reads and explicit shell access to the
operator's kube, doctl, gcloud and SSH credential directories. Use the recommended file outside
`~/.kube`: file tools can exempt the agent file there, but shell patterns cannot express a reliable
single-file exception. These are harness guardrails, not an OS sandbox against indirect file reads.
The existing manager tool restrictions still apply.

Check activation with `rhapsodyd teams show <identity|profile>`, the turn-start log's kubeconfig
field, or `/api/v1/state`'s optional `agent_kubeconfig` object. Harness-reported permission denials
are warnings in the daemon log. Empty/unset keeps the previous environment and permissions;
hot reload affects new sessions. See the root README's **Agent cluster credentials** section.

## 1Password service accounts

A run that needs a credential shells out to the 1Password CLI (`op read`, `op run`). The daemon
starts from launchd, not a login shell, so it has no `OP_SERVICE_ACCOUNT_TOKEN`; without one, `op`
falls back to the **1Password desktop-app integration** and raises a Touch ID prompt that, if
authorized, grants the operator's **whole account** to the agent. Rhapsody makes that impossible:

- **Every agent run gets `OP_BIOMETRIC_UNLOCK_ENABLED=false`.** An unbound `op` call therefore
  fails fast with an auth error instead of prompting — a visible failure, never a silent stall.
- **A project binds a read-only service account by ID, never by value.** `WORKFLOW.md` carries
  `onepassword: <id>` on a project entry; the token lives in the system credential store (macOS
  Keychain), managed from the desktop app, and is injected as `OP_SERVICE_ACCOUNT_TOKEN` into that
  project's agent subprocess env only — never the daemon's env, a run's recorded environment, the
  transcript, a log, or any API response. A field that carries a token-shaped value in place of an
  id is refused at config load.
- **The default is no token.** A project with no `onepassword:` binding gets none.

### Minting a read-only service account

Create it with `op` and pipe the token **straight into the desktop app's Connect flow** — never
echo it, never paste it into a file or a chat:

```sh
op service-account create studio-infra-readonly \
  --vault MyVault:read_items \
  --expires-in 90d --raw
```

That prints the token once. Connect it in Rhapsody's desktop app (Settings → Providers / the
credential store) under the id `studio-infra-readonly`; the value goes into the Keychain and the id
is what you bind. Read-only (`read_items`) is the design target; a write-scoped account is out of
scope — if a probe shows write permission, that is a warning, not a supported mode.

### Binding it

```yaml
projects:
  - slugs: [studio-infra]
    repo: git@github.com:acme/studio-infra.git
    onepassword: studio-infra-readonly
```

`rhapsodyd teams show <name>` prints the bound credential **id** for each project (never the
value), so you can confirm a binding without reading the store.

### Health, expiry and holds

Service-account tokens expire (`--expires-in 90d` above). Rhapsody probes every **bound** credential
(project- and profile-bound alike) with `op whoami` under a hard timeout — the probes run
concurrently, bounded by that timeout, so a stalled CLI never strands the daemon — and records the
account type, vaults and an expiry when the CLI reports one. The result is shown per credential in
Settings → Providers (the Keychain-presence status beside the daemon's own probe sentence), so
"stored" and "works" are never confused. A run whose bound credential is **rejected or absent is held
with a clear reason** (`1Password: token rejected for project …` / `no service account bound for
project …`) rather than failing and retrying forever; the hold is re-probed on a later tick and
**clears automatically once a probe authenticates**, so re-minting or re-Connecting the credential
releases the run without a restart. A probe **timeout is an infrastructure fault**, not a credential
failure, and never holds a run. A probe that authenticates with a non-service-account (potentially
writable) credential is logged as a warning, and one expiring within 14 days is named in the lead
morning digest. An `op` auth failure **during** a run (the unbound-project case, which no dispatch
hold can catch) is surfaced in the reconciliation sweep rather than left as an unexplained failure.
Mint a replacement a couple of weeks before expiry.

## When the board looks idle

Check, in order:

1. **A pull request the daemon has already flagged as stuck.** `GET /api/v1/state`'s
   `review_divergence` key (and the per-project advisory on `/api/v1/projects`) names a watched
   pull request where nobody has made the move it's waiting on for 90+ minutes. This is a report,
   never an action — it never re-dispatches, arms or merges anything — so treat it as the first
   thing to check rather than something that will resolve itself.
2. **A request-changes verdict parked in the review state.** With `review.changes_state` unset
   this is the commonest cause — the agents are done and waiting on a human.
3. **Triage failing.** A `teams triage cycle outcome="tracker_failure"` line with
   `candidates_seen=0` means no candidate set was fetched, so nothing can dispatch. Usually the
   tracker.
4. **The daemon's own quota.** A failing lookup that retries without backoff can exhaust the
   tracker's hourly limit and starve dispatch — the failure then looks like idleness.
5. **The claim lock.** Under `claim_mode: assignee` a ticket that is not assigned to the account
   the daemon authenticates as is never a candidate, however it is labelled.

## Releasing Rhapsody itself

Only relevant if you are cutting Rhapsody releases; skip it if you are just running the daemon.

**A tag push triggers nothing.** `release.yml` fires on `push: branches: [main]` and on
`workflow_dispatch` — there is no `push: tags:` trigger.

**Release candidates** are manual, two steps. The **version** comes from release-please's open
release pull request title — `chore(main): release 0.3.6` names the base `0.3.6` — and the **RC
ordinal** from the tags already cut for that base:

```
git fetch --tags && git tag -l --sort=v:refname "v0.3.6*"
```

Empty output means `-rc.1`; a list whose last line is `v0.3.6-rc.1` means the next is `-rc.2`.
`gh release create` cuts the tag on the **remote**, so a local list is stale until you fetch — read
it straight from the remote instead with `git ls-remote --tags origin "v0.3.6*"` if you prefer — and
`--sort=v:refname` is what makes "the last line is the highest" true past `-rc.9`. Thirty seconds
that stops you colliding with or skipping an ordinal.

```
gh release create v0.3.6-rc.2 --prerelease --target <FULL 40-char sha> --title … --notes …
gh workflow run release.yml -f tag=v0.3.6-rc.2
```

`--target` needs the **full** sha; a short one is rejected as an invalid `target_commitish`.
Verify CI is green on that commit *before* tagging.

⚠️ **A notarize failure after Apple accepts is a retry, not a signing problem.** Apple's
`notarytool 1.1.2` intermittently stack-overflows — a SIGBUS inside CoreFoundation string
formatting — in `submit --wait`, hitting roughly 2 of 8 builds on 2026-09-19. The submission itself
has already succeeded: Apple has accepted the upload by the time the wait crashes. So a red build
job does **not** mean notarization failed, and the remedy is to re-run, never to hunt through
certificates and entitlements for a signing chain that is not broken.

Retry the **same way the run started**, or you can silently skip a cask bump:

- **An RC (dispatched)** — re-dispatch: `gh workflow run release.yml -f tag=v0.3.6-rc.2`. That is
  how the build ran in the first place, and `homebrew-bump-rc` fires on `workflow_dispatch`.
- **A stable promotion (the release-please merge on `main`)** — re-run the failed jobs of the
  original run: `gh run rerun <run-id> --failed`. Do **not** dispatch: `homebrew-bump` is gated on
  `release_created`, which is `false` on `workflow_dispatch`, so a dispatched run goes green and
  leaves the stable cask on the old version — the `brew upgrade` "no updates" failure, reached a
  new way.

**`releases/latest` is the in-app updater's channel, and it is stable-only.** The updater polls
`releases/latest/download/latest.json`, and GitHub never points `latest` at a release flagged
`prerelease` — so `gh release create --prerelease` is what keeps every installed stable app from
being offered an RC. Check it after cutting one:

```
gh release view --repo makewhatis/rhapsody --json tagName,isPrerelease
```

It must still name the last **stable** tag. On 2026-09-19, immediately after `v0.3.6-rc.1` was
published, it read `v0.3.5` — the correct outcome.

**There are two Homebrew casks.** `rhapsody` tracks stable releases and `rhapsody@rc` tracks
prereleases, so a tester installs an RC through `rhapsody@rc`. The release workflow bumps them
independently — `homebrew-bump` on a real release, `homebrew-bump-rc` on a dispatch of a prerelease
tag — so a run that skips the `@rc` bump is *not* a failure when the build was a stable release, and
a run that skips the stable bump is not a failure for an RC. Both install the same
`/Applications/Rhapsody.app`, so at most one is installed at a time.

**Promotion** is merging release-please's pull request: one run then cuts the tag, the GitHub
Release, the CHANGELOG, the signed + notarized dmg and the Homebrew cask bump.

⚠️ **Every release pull request arrives blocked.** Its workflow runs sit at `action_required`
because a bot opened it, so the required checks never start and the pull request reads
`BLOCKED` with *no checks listed at all*. Approve the runs first:

```
gh api -X POST repos/{owner}/{repo}/actions/runs/{run_id}/approve
```

## A design record is not current fact

A design document's body describes what was true when it was written — and so, for that matter,
does a skill. Before quoting one as live behaviour, check whether its slices shipped; a ticket's
own body will often name them. Re-fixing something already fixed is the failure this rule exists
to prevent, and it is easy. Read the code, or check the slice ticket's state.
