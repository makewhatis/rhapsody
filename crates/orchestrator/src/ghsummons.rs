//! ghsummons — orchestrator-internal port of Go `internal/ghsummons`.
//!
//! Go's package has no dedicated Rust crate, so it lives here. O1 ported [`parse_repo`] (used by the
//! effective builder to derive `owner`/`repo` from a project's git remote for the GitHub-summons
//! feature's routing labels). O6 added the [`SummonSource`] abstraction + its [`SummonHit`] result —
//! the summons-enrichment source the poll path queries per repo ([`crate::ghenrich`]).
//!
//! P6-T1 completes the port by adding the concrete `gh`-exec [`GH`] (Go `ghsummons.GH` / `NewGH` /
//! `SummonsSince` — two `gh api` calls per repo per tick) that O6 deferred, implementing O6's async
//! [`SummonSource`] trait. It mirrors the `SummonsSince` tests. The daemon-wiring phase (F1)
//! constructs `GH::new(token, None)` as `o.gh_source`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use regex::Regex;
use rhapsody_core::compile_summon_matcher;

/// Matches an ssh or https GitHub remote URL, capturing `owner` (group 1) and `repo` (group 2).
/// Mirrors Go `ghsummons.repoRe` (`github\.com[:/]([^/]+)/(.+?)(?:\.git)?/?$`) exactly — the host
/// boundary is NOT expressed here, because it needs two characters of context and this crate's
/// regex engine has no lookbehind; [`github_host_begins_at`] applies it to the match position
/// instead. Compiled once;
/// `None` if the static pattern ever fails to compile (it cannot) — the no-panic idiom the sibling
/// crates use for static patterns (`rhapsody_tracker`'s `PR_PARSE_RE`).
static REPO_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"github\.com[:/]([^/]+)/(.+?)(?:\.git)?/?$").ok());

/// Matches an issue/PR number in a GitHub API `issue_url` / `pull_request_url`, capturing the digits
/// (group 1). Mirrors Go `ghsummons.numRe` (`/(?:issues|pulls)/(\d+)`); `\d` is spelled `[0-9]` so
/// it stays ASCII-only like Go's RE2 (Rust's `\d` is Unicode by default). `None` if the static
/// pattern ever fails to compile (it cannot) — the no-panic static-pattern idiom.
static NUM_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"/(?:issues|pulls)/([0-9]+)").ok());

/// Extracts `(owner, repo)` from an ssh or https GitHub remote URL, or `None` when it does not
/// match. Mirrors Go `ghsummons.ParseRepo` (which returns `(owner, repo, ok)`; the caller reads the
/// pair and treats `!ok` as empty owner/repo). Supported forms:
///
///   - `git@github.com:owner/repo.git`
///   - `https://github.com/owner/repo.git`
///   - `https://github.com/owner/repo`
///
/// **Host boundary (STUDIO-721, a documented divergence — see the README).** Go's pattern matches
/// `github.com` as a bare SUBSTRING, so `https://evilgithub.com/attacker/evil` parses as
/// `(attacker, evil)`, and so does `https://evil.test/github.com/attacker/evil`, where the daemon's
/// own host does not appear at all. [`github_host_begins_at`] requires the match to BEGIN the
/// authority — the start of the string, the `//` of a scheme, or the `@` of userinfo — so neither a
/// look-alike host (including a `sub.github.com` subdomain) nor a path segment spelling
/// `github.com` parses. It matters because this pair is compared against a pull request's
/// owner/repo to decide whether the ticketless review subsystem may check that pull request out and
/// run an agent over it, and a config naming either form would otherwise vouch for a repository on
/// the real `github.com`.
pub fn parse_repo(repo_url: &str) -> Option<(String, String)> {
    let re = REPO_RE.as_ref()?;
    let caps = re.captures(repo_url)?;
    // Fail closed on the leftmost match rather than hunting for a later one that would pass: a URL
    // spelling `github.com` twice is not a remote anybody meant to configure.
    if !github_host_begins_at(repo_url, caps.get(0)?.start()) {
        return None;
    }
    Some((caps[1].to_string(), caps[2].to_string()))
}

/// Whether the `github.com` at byte offset `at` in `url` BEGINS the URL's authority — the host
/// itself, rather than a look-alike host that merely ENDS with it (`evilgithub.com`) or some other
/// URL component that merely spells it (`https://evil.test/github.com/…`, `?redirect=github.com/…`).
/// STUDIO-721; the components half is STUDIO-727.
///
/// Looking at the character before the match is not enough, which is the whole subtlety. It rejects
/// what CONTINUES a hostname and so leaves `/` allowed — and `/` is exactly what precedes
/// `github.com/` when it is a PATH segment, handing back the attacker's own coordinate on the real
/// host. Nor is `//` enough: `https://evil.test//github.com/…` is still a path.
///
/// So the rule is positional rather than characterwise. Take the whitespace-delimited token the
/// match sits in (a URL contains no space, so nothing earlier is part of it), strip the Markdown
/// and prose punctuation a pasted URL is wrapped in, and locate where its authority begins — after
/// `://`, after a leading `//`, or at the very start for a bare `github.com/o/r`. The match begins
/// the host exactly when nothing but userinfo stands between that point and it: no `/`, `?` or `#`,
/// because each of those ENDS the authority and starts a component this daemon must not read a host
/// out of.
pub(crate) fn github_host_begins_at(url: &str, at: usize) -> bool {
    // `get`, not `&url[..at]`: every caller derives `at` from a match on this same string, so a bad
    // index cannot happen — and a guard that returns "not a host" is still cheaper than a panic on
    // the path that reads attacker-controlled text.
    let Some(before) = url.get(..at) else {
        return false;
    };
    // A URL cannot contain a space, so anything before the last one is surrounding prose. Split
    // rather than slice past a `rfind`: whitespace is not always one byte (U+3000 is three), and
    // `&before[i + 1..]` would land inside the character and panic — on room text an attacker
    // writes.
    let token = before.rsplit(char::is_whitespace).next().unwrap_or(before);
    // What wraps a pasted URL in a room post — Markdown emphasis, a bracket, a quote. Deliberately
    // excludes `-`, `.` and `_`, which CONTINUE a hostname and must keep rejecting.
    let token = token.trim_start_matches(['(', '<', '[', '{', '"', '\'', '`', '*']);
    let authority = match token.find("://") {
        Some(i) => &token[i + 3..],
        None => token.strip_prefix("//").unwrap_or(token),
    };
    // Empty ⇒ the match sits exactly at the authority's first byte. Otherwise only userinfo may
    // stand in front of it, and userinfo is by definition free of the delimiters that end an
    // authority — which is what rejects `https://evil.test/x@github.com/…`.
    authority.is_empty() || (authority.ends_with('@') && !authority.contains(['/', '?', '#']))
}

/// The newest summons on a PR: the comment time and its body. The body rides along so a mid-run
/// summons can be delivered to the live run's operator mailbox with the actual instruction, not just
/// a timestamp (INF-448). Mirrors Go `ghsummons.SummonHit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummonHit {
    pub at: DateTime<Utc>,
    pub body: String,
}

/// The fallible result of a [`SummonSource`] query. The error is opaque (boxed) because the only
/// caller ([`crate::ghenrich::fetch_github_summons`]) distinguishes ok-vs-error only — it logs the
/// error and treats a failed fetch as "nothing to apply this tick" — mirroring Go's plain `error`
/// return.
pub type SummonResult = Result<HashMap<i64, SummonHit>, Box<dyn std::error::Error + Send + Sync>>;

/// Returns, per PR number, the newest summons (time + body) whose comment contains the summon token
/// at/after `since`, across BOTH issue-comments and PR review comments for the repo. Mirrors Go
/// `ghsummons.SummonSource` (`SummonsSince`). Object-safe (held as `dyn SummonSource` by the poll
/// path's enrichment source), so it is declared via `async_trait`. The map key is the PR number
/// (Go's `int` → the port's `i64`, matching [`rhapsody_core::LinkedPRRef::number`]).
#[async_trait]
pub trait SummonSource: Send + Sync {
    async fn summons_since(&self, owner: &str, repo: &str, since: DateTime<Utc>) -> SummonResult;
}

/// Result of a single `gh` invocation: stdout bytes, or any error (Go's open `error`). Injectable so
/// tests can return a fixed body or a sentinel error, exactly as Go's `RunFunc` returns `([]byte,
/// error)`.
pub type RunResult = Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>>;

/// Executes `gh` with args and returns stdout. Injectable for tests. Mirrors Go `ghsummons.RunFunc`;
/// the Rust port drops the explicit `context` — the poll path already bounds the whole query with a
/// `tokio::time::timeout` ([`crate::ghenrich`]).
pub type RunFn = Box<dyn Fn(&[&str]) -> RunResult + Send + Sync>;

/// The shared, `'static` form of [`RunFn`] a [`GH`] holds. Shared rather than owned so
/// [`GH::run_off_task`] can move a handle to the runner onto tokio's blocking pool without
/// borrowing `&self` across the `.await` (STUDIO-811).
type SharedRun = Arc<dyn Fn(&[&str]) -> RunResult + Send + Sync>;

/// How long ONE `gh` invocation may take before the caller stops waiting for it (STUDIO-829).
///
/// A backstop against a `gh` that never answers, not a latency budget. It is deliberately far above
/// every operation-level bound in this crate — [`crate::ghenrich::GH_SUMMONS_TIMEOUT`] and
/// `quorum`'s open-PR lookup are 15s each — so it never preempts one of those and never fires on a
/// slow-but-working call: the longest exec here is `summons_since`'s `--paginate --slurp` over a
/// busy repository's comments, which is many round trips inside one process.
///
/// It bounds the CALLER and not the process. When it fires the join handle is dropped, so `gh` runs
/// to completion on a blocking-pool thread and its output is discarded — the only cancellation a
/// spawned OS process has. That distinction matters most for the one seam that WRITES
/// ([`MergeSource::merge_pr`]): a timeout there means *"unknown"*, not *"not merged"*. The console
/// reports it as a failure to answer rather than as a refusal, and the merge-detection path
/// (STUDIO-712) closes the loop from GitHub's side if the merge did in fact land.
pub const GH_EXEC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// A GitHub-backed [`SummonSource`]. Mirrors Go `ghsummons.GH`.
pub struct GH {
    re: Option<Regex>,
    run: SharedRun,
    /// Per-exec bound, [`GH_EXEC_TIMEOUT`] for every `GH` the daemon builds. A field rather than the
    /// constant read directly so tests can assert the bound FIRES without waiting a real minute for
    /// it; nothing outside `#[cfg(test)]` can set it to anything else.
    exec_timeout: std::time::Duration,
}

impl GH {
    /// Production construction: all calls resolve the current owner policy off the control loop.
    pub fn scoped(
        credentials: Arc<rhapsody_workspace::github::Credentials>,
        token: &str,
        run: Option<RunFn>,
    ) -> GH {
        Self::new(
            token,
            Some(Box::new(move |args| {
                let auth = credentials.for_gh(args)?;
                if let Some(run) = &run {
                    return run(args);
                }
                default_run_with_auth(args, auth.as_deref())
            })),
        )
    }
    /// Landing alone needs the merged commit, not the PR's (possibly squash-merged) head.
    pub(crate) async fn landing_merge_sha(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
    ) -> Result<String, String> {
        let coord = format!("{owner}/{repo}");
        let body = self
            .run_off_task(vec![
                "pr".into(),
                "view".into(),
                number.to_string(),
                "--repo".into(),
                coord,
                "--json".into(),
                "state,mergeCommit".into(),
            ])
            .await
            .map_err(|e| e.to_string())?;
        let value: serde_json::Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
        let sha = value["mergeCommit"]["oid"].as_str().unwrap_or("");
        if value["state"] != "MERGED"
            || !(7..=64).contains(&sha.len())
            || !sha.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return Err("landing: GitHub did not report a merged commit".into());
        }
        Ok(sha.into())
    }
    /// Creates a `GH` summon source for `token` (e.g. `"@symphony"`). Pass `None` for `run` to shell
    /// out to the real `gh` binary. Mirrors Go `ghsummons.NewGH` (nil run → `defaultRun`). The token
    /// matcher reuses [`compile_summon_matcher`] so the GitHub path matches identically to the
    /// Linear comment path — including accepting either brand spelling (STUDIO-603); a token that
    /// (impossibly) fails to compile degrades to matching nothing.
    pub fn new(token: &str, run: Option<RunFn>) -> GH {
        GH {
            re: compile_summon_matcher(token).ok(),
            run: run.map_or_else(|| Arc::new(default_run) as SharedRun, SharedRun::from),
            exec_timeout: GH_EXEC_TIMEOUT,
        }
    }

    /// Shortens the per-exec bound so a test can observe it firing in milliseconds rather than in
    /// [`GH_EXEC_TIMEOUT`]. Test-only by construction — production has one bound, the constant.
    #[cfg(test)]
    fn with_exec_timeout(mut self, bound: std::time::Duration) -> GH {
        self.exec_timeout = bound;
        self
    }

    /// Runs `gh` with `args` on tokio's BLOCKING pool and awaits the result (STUDIO-811,
    /// STUDIO-829). **Every `gh` exec in this module goes through here** — there is no other way to
    /// reach the runner, and `every_gh_exec_goes_through_the_blocking_pool` is what keeps it so.
    ///
    /// [`RunFn`] is synchronous — the real one shells out with [`std::process::Command`] — so calling
    /// it inline made the calling method a future that never yields, and a future that never yields
    /// cannot be cancelled: a surrounding [`tokio::time::timeout`] has no poll at which to fire, and
    /// the task driving it stalls for however long `gh` takes. Worse, a future that never yields
    /// holds the tokio WORKER THREAD rather than merely its own task, and the control loop and the
    /// HTTP server share that pool — so enough concurrent stalls stop dispatch while the daemon
    /// still looks healthy. Handing the call to `spawn_blocking` and awaiting the join turns each
    /// `gh` invocation into a real yield point, which is what makes a timeout — `ghenrich`'s
    /// [`crate::ghenrich::GH_SUMMONS_TIMEOUT`], `quorum`'s open-PR bound, and [`GH_EXEC_TIMEOUT`]
    /// below — enforceable rather than advisory.
    ///
    /// STUDIO-811 did this for [`SummonSource::summons_since`] alone; the other seven seams
    /// (the console merge path, review comment posting, the quorum's and the review watcher's
    /// lookups) were still inline until STUDIO-829 routed them here too.
    ///
    /// The move is also where the bound is applied: every exec is capped at [`GH_EXEC_TIMEOUT`], so
    /// a seam added later is bounded by existing here rather than by its author remembering to wrap
    /// it. Callers that want a tighter or operation-wide bound still add their own on top — this is
    /// the floor, not the policy.
    ///
    /// A cancelled await abandons the join handle, not the thread: the `gh` process still runs to
    /// completion on the blocking pool and its output is dropped. That is the only cancellation a
    /// spawned OS process can have, and it is confined to the pool instead of the control task —
    /// but it is a cost, not a free lunch: a `gh` that never returns holds a blocking-pool thread
    /// per deferred fetch. It degrades visibly rather than silently (a saturated pool queues, the
    /// per-tick enrichment budget expires, the deferred advisory fires) and never worse than the
    /// inline call it replaced, which held the control task itself for the same duration. The
    /// timeout does not change that: it releases the CALLER, and says so in its message rather than
    /// claiming the operation did not happen.
    pub(crate) async fn run_off_task(&self, args: Vec<String>) -> RunResult {
        let run = Arc::clone(&self.run);
        let exec = tokio::task::spawn_blocking(move || {
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            run(&refs)
        });
        match tokio::time::timeout(self.exec_timeout, exec).await {
            Ok(joined) => {
                joined.map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?
            }
            // Never phrased as a not-found: `is_gone_message` reads this text, and a bound that
            // looked like GitHub's 404 would retire every watched pull request during an outage.
            Err(_) => Err(format!("timed out after {:?}", self.exec_timeout).into()),
        }
    }
}

#[async_trait]
impl crate::landingrevert::RevertGithub for GH {
    async fn stop(
        &self,
        row: &rhapsody_store::LandingRow,
        pr: i64,
    ) -> Result<(), crate::landingrevert::RevertError> {
        let value = self.landing_pr_json(row, pr, "state,comments").await?;
        if value["state"] == "MERGED" {
            return Err(crate::landingrevert::RevertError::Merged);
        }
        let marker = format!("<!-- rhapsody:landing-stop:{} -->", row.id);
        let comment = format!(
            "{marker}\nRevert stopped by operator for landing {}.",
            row.id
        );
        let coord = format!("{}/{}", row.owner, row.repo);
        let args = if value["state"] == "OPEN" {
            vec![
                "pr".into(),
                "close".into(),
                pr.to_string(),
                "--repo".into(),
                coord,
                "--comment".into(),
                comment,
            ]
        } else if value["state"] == "CLOSED" {
            if value["comments"].as_array().is_some_and(|comments| {
                comments
                    .iter()
                    .any(|c| c["body"].as_str().is_some_and(|b| b.contains(&marker)))
            }) {
                return Ok(());
            }
            vec![
                "pr".into(),
                "comment".into(),
                pr.to_string(),
                "--repo".into(),
                coord,
                "--body".into(),
                comment,
            ]
        } else {
            return Err(crate::landingrevert::RevertError::Other(
                "unknown revert PR state".into(),
            ));
        };
        self.run_off_task(args)
            .await
            .map_err(|e| crate::landingrevert::RevertError::Other(e.to_string()))?;
        Ok(())
    }
    async fn original(
        &self,
        row: &rhapsody_store::LandingRow,
    ) -> Result<(String, String), crate::landingrevert::RevertError> {
        let value = self
            .landing_pr_json(row, row.pr, "title,baseRefName")
            .await?;
        let title = value["title"].as_str().ok_or_else(|| {
            crate::landingrevert::RevertError::Other("original PR has no title".into())
        })?;
        let base = value["baseRefName"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                crate::landingrevert::RevertError::Other("original PR has no base".into())
            })?;
        Ok((title.into(), base.into()))
    }
    async fn find(
        &self,
        row: &rhapsody_store::LandingRow,
        branch: &str,
    ) -> Result<Option<i64>, crate::landingrevert::RevertError> {
        let body = self
            .run_off_task(vec![
                "pr".into(),
                "list".into(),
                "--repo".into(),
                format!("{}/{}", row.owner, row.repo),
                "--state".into(),
                "all".into(),
                "--head".into(),
                branch.into(),
                "--json".into(),
                "number,body,headRepositoryOwner,headRepository".into(),
            ])
            .await
            .map_err(|e| crate::landingrevert::RevertError::Other(e.to_string()))?;
        let values: Vec<serde_json::Value> = serde_json::from_slice(&body)
            .map_err(|e| crate::landingrevert::RevertError::Other(e.to_string()))?;
        for value in values {
            if value["headRepositoryOwner"]["login"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(&row.owner))
                && value["headRepository"]["name"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&row.repo))
            {
                if !value["body"]
                    .as_str()
                    .is_some_and(|s| s.contains(&row.merge_sha))
                {
                    return Err(crate::landingrevert::RevertError::Other(
                        "existing recovery PR has different provenance".into(),
                    ));
                }
                return value["number"]
                    .as_i64()
                    .filter(|n| *n > 0)
                    .map(Some)
                    .ok_or_else(|| {
                        crate::landingrevert::RevertError::Other(
                            "invalid recovery PR number".into(),
                        )
                    });
            }
        }
        Ok(None)
    }
    async fn open(
        &self,
        row: &rhapsody_store::LandingRow,
        branch: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<i64, crate::landingrevert::RevertError> {
        let coord = format!("{}/{}", row.owner, row.repo);
        let labels = self
            .run_off_task(vec![
                "label".into(),
                "list".into(),
                "--repo".into(),
                coord.clone(),
                "--search".into(),
                "rhapsody:revert".into(),
                "--json".into(),
                "name".into(),
            ])
            .await
            .map_err(|e| crate::landingrevert::RevertError::Other(e.to_string()))?;
        let labels: Vec<serde_json::Value> = serde_json::from_slice(&labels)
            .map_err(|e| crate::landingrevert::RevertError::Other(e.to_string()))?;
        if !labels.iter().any(|v| v["name"] == "rhapsody:revert") {
            self.run_off_task(vec![
                "label".into(),
                "create".into(),
                "rhapsody:revert".into(),
                "--repo".into(),
                coord.clone(),
                "--color".into(),
                "d73a4a".into(),
                "--description".into(),
                "Automatic landing recovery".into(),
            ])
            .await
            .map_err(|e| crate::landingrevert::RevertError::Other(e.to_string()))?;
        }
        let result = self
            .run_off_task(vec![
                "pr".into(),
                "create".into(),
                "--repo".into(),
                coord,
                "--head".into(),
                branch.into(),
                "--base".into(),
                base.into(),
                "--title".into(),
                title.into(),
                "--body".into(),
                body.into(),
                "--label".into(),
                "rhapsody:revert".into(),
            ])
            .await
            .map_err(|e| crate::landingrevert::RevertError::Other(e.to_string()))?;
        String::from_utf8_lossy(&result)
            .trim()
            .rsplit('/')
            .next()
            .and_then(|s| s.parse::<i64>().ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                crate::landingrevert::RevertError::Other(
                    "GitHub did not return a recovery PR number".into(),
                )
            })
    }
    async fn snapshot(
        &self,
        row: &rhapsody_store::LandingRow,
        pr: i64,
    ) -> Result<crate::landingrevert::RevertSnapshot, crate::landingrevert::RevertError> {
        let value = self
            .landing_pr_json(row, pr, "state,headRefOid,mergeCommit,labels,createdAt")
            .await?;
        let status = match value["state"].as_str() {
            Some("OPEN") => PrStatus::Open,
            Some("MERGED") => PrStatus::Merged,
            Some("CLOSED") => PrStatus::Closed,
            _ => {
                return Err(crate::landingrevert::RevertError::Other(
                    "unknown recovery PR state".into(),
                ));
            }
        };
        Ok(crate::landingrevert::RevertSnapshot {
            status,
            opened_at_s: value["createdAt"]
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|at| at.timestamp())
                .ok_or_else(|| {
                    crate::landingrevert::RevertError::Other(
                        "recovery PR has no valid creation time".into(),
                    )
                })?,
            head: value["headRefOid"].as_str().unwrap_or("").into(),
            merge_sha: value["mergeCommit"]["oid"].as_str().unwrap_or("").into(),
            labelled: value["labels"]
                .as_array()
                .is_some_and(|labels| labels.iter().any(|l| l["name"] == "rhapsody:revert")),
        })
    }
}
impl GH {
    async fn landing_pr_json(
        &self,
        row: &rhapsody_store::LandingRow,
        pr: i64,
        fields: &str,
    ) -> Result<serde_json::Value, crate::landingrevert::RevertError> {
        let body = self
            .run_off_task(vec![
                "pr".into(),
                "view".into(),
                pr.to_string(),
                "--repo".into(),
                format!("{}/{}", row.owner, row.repo),
                "--json".into(),
                fields.into(),
            ])
            .await
            .map_err(|e| crate::landingrevert::RevertError::Other(e.to_string()))?;
        serde_json::from_slice(&body)
            .map_err(|e| crate::landingrevert::RevertError::Other(e.to_string()))
    }
}

/// The default runner: `gh <args>`, returning stdout. A non-zero exit is an error (Go's
/// `exec.Command(...).Output()` returns an `*ExitError`). Only used in production — every test
/// injects its own runner. The exec is synchronous (Go's is too, run on a goroutine), so it blocks
/// whatever thread runs it for the duration of the `gh` call; [`GH::run_off_task`] is what keeps
/// that thread a blocking-pool one rather than the control task's (STUDIO-811).
fn default_run(args: &[&str]) -> RunResult {
    default_run_with_auth(args, None)
}

fn default_run_with_auth(
    args: &[&str],
    auth: Option<&rhapsody_workspace::github::RunAuth>,
) -> RunResult {
    let mut cmd = std::process::Command::new("gh");
    cmd.args(args);
    if let Some(auth) = auth {
        cmd.env_clear().envs(auth.environment());
    }
    let out = cmd.output()?;
    if !out.status.success() {
        let message = format!(
            "gh {} exited with {}: {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        // Keep GitHub's 404/auth/conflict classifiers usable without exposing the selected secret.
        return Err(match auth {
            Some(auth) => message.replace(auth.token(), "[REDACTED]"),
            None => message,
        }
        .into());
    }
    Ok(out.stdout)
}

/// One open pull request, as [`OpenPrSource`] resolves it: the browser URL to review and the exact
/// commit at its head.
///
/// `head_sha` is why this is a struct rather than the bare URL it used to be (STUDIO-822). The
/// review quorum's "already reviewed" record is a property of a HEAD, not of a ticket — that is
/// what [`crate::reviewwatch::review_round_due`] has always compared on the ticketless path — and
/// neither the Linear GitHub attachment the URL used to come from nor the URL itself carries a
/// commit. `gh pr list` already knows it (`headRefOid`), so it costs one more JSON field rather
/// than a second call.
///
/// **Empty when GitHub answers without one, never an error.** A pull request that cannot be
/// reviewed at all is a worse outcome than a review whose repeat-guard degrades to the
/// per-pull-request granularity it had before, so the caller decides what an unknown head means
/// rather than the lookup refusing on its behalf.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenPr {
    /// The pull request's browser URL — what a reviewer is handed.
    pub url: String,
    /// `headRefOid`: the exact commit at the head of the pull request, or empty when GitHub did not
    /// state one.
    pub head_sha: String,
}

/// The fallible result of an [`OpenPrSource`] query: the open pull request, `None` when the
/// branch has no open pull request, or an error when the lookup itself could not be made. The three
/// cases are kept distinct because they mean different things to the quorum — "nothing to review",
/// "nothing to review", and "we do not know" — and only the third is worth a warning.
pub type OpenPrResult = Result<Option<OpenPr>, Box<dyn std::error::Error + Send + Sync>>;

/// How many of a branch's open pull requests [`OpenPrSource::open_pr_for_branch`] inspects before
/// giving up. Greater than one because the head filter matches on branch NAME across forks, so a
/// fork's PR is ordered by recency among the repository's own and asking for just the newest would
/// let one hide the agent's; small because a branch with twenty open PRs is a repository anomaly,
/// not a case to reconcile here.
const PR_LIST_LIMIT: &str = "20";

/// Resolves the open pull request whose head is a given branch (STUDIO-674).
///
/// **No Go counterpart** — this is Rhapsody Teams' fallback for an installation whose Linear
/// GitHub integration never attaches PRs to issues, in which case the poller's candidate snapshot
/// carries no `linked_prs` and the review quorum has no PR to hand a reviewer. GitHub itself always
/// knows, because the agent pushed the branch; asking it by head branch is the source of truth the
/// attachment was only ever a cache of.
///
/// Object-safe (held as `dyn OpenPrSource` by the off-loop quorum task), so it is declared via
/// `async_trait`. Kept separate from [`SummonSource`] rather than added to it: `SummonSource` is a
/// field-for-field port of a Go interface, and a Rhapsody-only capability does not belong in it.
#[async_trait]
pub trait OpenPrSource: Send + Sync {
    async fn open_pr_for_branch(&self, owner: &str, repo: &str, branch: &str) -> OpenPrResult;

    /// Companion discovery (STUDIO-1691): exact prefix or a `-`, `_`, `.` suffix, with the
    /// same open-state and head-owner guards as the exact lookup. Unsupported sources fail loudly.
    async fn open_prs_for_branch_prefix(
        &self,
        _owner: &str,
        _repo: &str,
        _prefix: &str,
    ) -> Result<Vec<OpenPr>, Box<dyn std::error::Error + Send + Sync>> {
        Err("branch-prefix pull-request discovery is unsupported".into())
    }
}

fn branch_matches_prefix(branch: &str, prefix: &str) -> bool {
    !prefix.is_empty()
        && branch.strip_prefix(prefix).is_some_and(|tail| {
            tail.is_empty() || matches!(tail.as_bytes().first(), Some(b'-' | b'_' | b'.'))
        })
}

#[async_trait]
impl OpenPrSource for GH {
    async fn open_prs_for_branch_prefix(
        &self,
        owner: &str,
        repo: &str,
        prefix: &str,
    ) -> Result<Vec<OpenPr>, Box<dyn std::error::Error + Send + Sync>> {
        if owner.is_empty() || repo.is_empty() || prefix.is_empty() {
            return Ok(Vec::new());
        }
        let slug = format!("{owner}/{repo}");
        // Search narrows the bounded result set; it is NOT the matching/security decision.
        // Only headRefName and headRepositoryOwner below decide membership, never title/body.
        let search = format!("head:{prefix}");
        let args = [
            "pr",
            "list",
            "--repo",
            &slug,
            "--state",
            "open",
            "--search",
            &search,
            "--json",
            "url,headRefName,headRefOid,headRepositoryOwner",
            "--limit",
            PR_LIST_LIMIT,
        ];
        let body = self.run_off_task(args.map(String::from).into()).await?;
        let prs: Vec<serde_json::Value> = serde_json::from_slice(&body).map_err(
            |e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("decode gh pr list --repo {slug} --search {search}: {e}").into()
            },
        )?;
        Ok(prs
            .iter()
            .filter_map(|p| {
                let branch = p.get("headRefName")?.as_str()?;
                let head_owner = p.get("headRepositoryOwner")?.get("login")?.as_str()?;
                if !branch_matches_prefix(branch, prefix) || !head_owner.eq_ignore_ascii_case(owner)
                {
                    return None;
                }
                let url = p.get("url")?.as_str().filter(|u| !u.is_empty())?;
                Some(OpenPr {
                    url: url.to_string(),
                    head_sha: p
                        .get("headRefOid")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                })
            })
            .collect())
    }

    /// One bounded `gh pr list --repo <owner>/<repo> --head <branch> --state open --json
    /// url,headRefOid,headRepositoryOwner --limit <PR_LIST_LIMIT>`, answering the newest matching
    /// PR whose head repository belongs to the account that was queried.
    ///
    /// `headRefOid` is asked for beside the URL (STUDIO-822) and is the ONE field here that may
    /// come back missing without disqualifying a candidate: see [`OpenPr::head_sha`].
    ///
    /// `--state open` is the whole unmerged/unclosed filter, so the caller needs no second check.
    /// An empty owner, repo or branch is not an error and not a query — there is simply nothing to
    /// ask, so it answers `None` without spawning `gh`.
    ///
    /// **A pull request from a fork is rejected.** `--head` filters on the branch's name alone and
    /// matches forks too, so on a public repository anyone may open a PR whose head branch is
    /// called `symphony/<key>`; resolving it would point the quorum's reviewer agents at a
    /// stranger's diff, which the Linear-attachment path could never do. Every candidate's
    /// `headRepositoryOwner.login` is therefore compared against the owner that was asked about
    /// (case-insensitively — GitHub logins are), and a candidate that does not state its head
    /// repository at all (a deleted fork answers `null`) is rejected for the same reason: it cannot
    /// be shown to be ours. Rejected candidates are skipped rather than terminal, which is what
    /// [`PR_LIST_LIMIT`] is for.
    ///
    /// The comparison is on the OWNER and not on the whole `owner/repo` slug, deliberately. A fork
    /// under the same account is inside the same trust boundary — the point of the check is that a
    /// stranger cannot get a URL in here — and matching the slug would additionally break on a
    /// repository RENAME, where `gh` follows GitHub's redirect and answers under the canonical name
    /// while this daemon still asks under the stale one from config.
    async fn open_pr_for_branch(&self, owner: &str, repo: &str, branch: &str) -> OpenPrResult {
        if owner.is_empty() || repo.is_empty() || branch.is_empty() {
            return Ok(None);
        }
        let slug = format!("{owner}/{repo}");
        let args = [
            "pr",
            "list",
            "--repo",
            slug.as_str(),
            "--head",
            branch,
            "--state",
            "open",
            "--json",
            "url,headRefOid,headRepositoryOwner",
            "--limit",
            PR_LIST_LIMIT,
        ];
        let body = self
            .run_off_task(args.map(String::from).into())
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh pr list --repo {slug} --head {branch}: {e}").into()
            })?;
        let prs: Vec<serde_json::Value> = serde_json::from_slice(&body).map_err(
            |e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("decode gh pr list --repo {slug} --head {branch}: {e}").into()
            },
        )?;
        Ok(prs.iter().find_map(|p| {
            let url = p
                .get("url")
                .and_then(serde_json::Value::as_str)
                .filter(|u| !u.is_empty())?;
            let head_owner = p
                .get("headRepositoryOwner")
                .and_then(|o| o.get("login"))
                .and_then(serde_json::Value::as_str)?;
            head_owner.eq_ignore_ascii_case(owner).then(|| OpenPr {
                url: url.to_string(),
                // Absent or null ⇒ empty, deliberately: an unknown head costs the caller its
                // per-head granularity, while rejecting the candidate would cost the review.
                head_sha: p
                    .get("headRefOid")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            })
        }))
    }
}

/// The fallible result of a [`PrBranchSource`] query: the pull request's head branch, `None` when
/// there is no such PR in the queried repository (or its head is a fork's), or an error when the
/// lookup itself could not be made. [`OpenPrResult`]'s three cases and their reason.
pub type PrBranchResult = Result<Option<String>, Box<dyn std::error::Error + Send + Sync>>;

/// Resolves the head branch of a pull request named by number (STUDIO-678, design §0.13).
///
/// **No Go counterpart**, and the exact inverse of [`OpenPrSource`]. STUDIO-674 established that
/// `symphony/<key>` is the link between a ticket and its pull request on installations whose Linear
/// holds no GitHub attachments; the manager's room reader needs that link read the other way, because
/// an operator pastes a PR URL and the ticket it belongs to is what has to be validated against the
/// team's projects. One `gh` call answers it, and the branch is then parsed back to a key by the
/// caller — the SAME frozen `symphony/<key>` contract, not a second convention.
///
/// Kept out of [`OpenPrSource`] rather than added to it: that trait is the quorum's PR gate and its
/// implementors exist to answer one question. A reader that needs both asks both.
#[async_trait]
pub trait PrBranchSource: Send + Sync {
    async fn head_branch_for_pr(&self, owner: &str, repo: &str, number: i64) -> PrBranchResult;
}

#[async_trait]
impl PrBranchSource for GH {
    /// One bounded `gh pr view <number> --repo <owner>/<repo> --json headRefName,headRepositoryOwner`.
    ///
    /// **A pull request whose head is a fork is rejected**, for the reason
    /// [`OpenPrSource::open_pr_for_branch`] rejects one: a stranger may open a PR against a public
    /// repository from a branch called anything at all, and resolving its head would let a pasted URL
    /// name a ticket key that this daemon then acts on. A candidate that does not state its head
    /// repository (a deleted fork answers `null`) is rejected for the same reason — it cannot be shown
    /// to be ours. The comparison is on the OWNER, case-insensitively, exactly as STUDIO-674's is.
    ///
    /// An empty owner or repo, or a non-positive number, is not an error and not a query: there is
    /// nothing to ask, so it answers `None` without spawning `gh`.
    async fn head_branch_for_pr(&self, owner: &str, repo: &str, number: i64) -> PrBranchResult {
        if owner.is_empty() || repo.is_empty() || number <= 0 {
            return Ok(None);
        }
        let slug = format!("{owner}/{repo}");
        let num = number.to_string();
        let args = [
            "pr",
            "view",
            num.as_str(),
            "--repo",
            slug.as_str(),
            "--json",
            "headRefName,headRepositoryOwner",
        ];
        let body = self
            .run_off_task(args.map(String::from).into())
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh pr view {num} --repo {slug}: {e}").into()
            })?;
        let pr: serde_json::Value = serde_json::from_slice(&body).map_err(
            |e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("decode gh pr view {num} --repo {slug}: {e}").into()
            },
        )?;
        let head_owner = pr
            .get("headRepositoryOwner")
            .and_then(|o| o.get("login"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if !head_owner.eq_ignore_ascii_case(owner) {
            return Ok(None);
        }
        Ok(pr
            .get("headRefName")
            .and_then(serde_json::Value::as_str)
            .filter(|b| !b.is_empty())
            .map(str::to_string))
    }
}

/// The fallible result of a [`PrCommentSink`] post: nothing on success, an error when the comment
/// could not be created. There is no third "nothing to do" case, unlike every read in this module:
/// a caller that asked for a comment either got one or did not.
pub type PrCommentResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// Posts one comment on a pull request (STUDIO-723, slice 9).
///
/// **No Go counterpart**, and the first `gh` seam in this module that WRITES. Every other one asks
/// GitHub a question; this one is how the daemon's own review-completion signal reaches the pull
/// request, where the existing summons enrichment ([`SummonSource`] → [`crate::ghenrich`]) can pick
/// it up and re-engage the author. It is a separate trait rather than a method on [`SummonSource`]
/// for [`OpenPrSource`]'s reason — that trait is a field-for-field port of a Go interface — and
/// sharpened by the direction: a read seam handed to a task that only reads cannot post anything,
/// and keeping the capability separate is what makes that checkable.
///
/// The body is composed by the HOST ([`crate::reviewnotify::re_engage_comment`]) and never by an
/// agent, which is the same trust line [`crate::quorum::review_description`] draws.
#[async_trait]
pub trait PrCommentSink: Send + Sync {
    async fn post_pr_comment(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        body: &str,
    ) -> PrCommentResult;
}

#[async_trait]
impl PrCommentSink for GH {
    /// One `gh pr comment <number> --repo <owner>/<repo> --body <body>`.
    ///
    /// Incomplete coordinates are an ERROR here, where the reads in this module answer `None` or
    /// [`PrLookup::Gone`] and spawn nothing. The asymmetry is deliberate: a read at a coordinate
    /// that cannot exist has a true answer ("nothing"), whereas being asked to post a comment
    /// nobody can ever see is a caller bug, and the only place it can be noticed is here. An empty
    /// body is refused for the same reason, and for one more — a comment with no text cannot carry
    /// the summon token, so posting it would look like re-engagement while being the documented
    /// no-op ([`crate::reviewnotify`]).
    async fn post_pr_comment(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        body: &str,
    ) -> PrCommentResult {
        if owner.is_empty() || repo.is_empty() || number <= 0 {
            return Err(
                format!("gh pr comment: incomplete coordinate {owner}/{repo}#{number}").into(),
            );
        }
        if body.is_empty() {
            return Err(format!("gh pr comment {owner}/{repo}#{number}: empty body").into());
        }
        let slug = format!("{owner}/{repo}");
        let num = number.to_string();
        let args = [
            "pr",
            "comment",
            num.as_str(),
            "--repo",
            slug.as_str(),
            "--body",
            body,
        ];
        self.run_off_task(args.map(String::from).into())
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh pr comment {num} --repo {slug}: {e}").into()
            })?;
        Ok(())
    }
}

/// The result of reading a pull request's comment bodies (STUDIO-1016).
pub type PrCommentSearchResult = Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>>;

/// Reads a pull request's existing comment bodies, so the manager applier can reconcile a comment
/// request that timed out or errored by searching for its hidden marker (§7.6). `PrCommentSink`
/// only writes; this is the read half, kept separate for that trait's reason — a capability is a
/// separate trait so a task handed only one of them cannot do the other.
#[async_trait]
pub trait PrCommentSearch: Send + Sync {
    /// Every comment body on `owner/repo#number` (issue comments, oldest first).
    async fn pr_comment_bodies(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
    ) -> PrCommentSearchResult;
}

#[async_trait]
impl PrCommentSearch for GH {
    /// One `gh api --paginate --slurp repos/<owner>/<repo>/issues/<number>/comments`.
    async fn pr_comment_bodies(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
    ) -> PrCommentSearchResult {
        if owner.is_empty() || repo.is_empty() || number <= 0 {
            return Err(
                format!("gh api comments: incomplete coordinate {owner}/{repo}#{number}").into(),
            );
        }
        let ep = format!("repos/{owner}/{repo}/issues/{number}/comments?per_page=100");
        let body = self
            .run_off_task(vec![
                "api".to_string(),
                "--paginate".to_string(),
                "--slurp".to_string(),
                ep.clone(),
            ])
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh api {ep}: {e}").into()
            })?;
        let pages: Vec<Vec<serde_json::Value>> = serde_json::from_slice(&body).map_err(
            |e| -> Box<dyn std::error::Error + Send + Sync> { format!("decode {ep}: {e}").into() },
        )?;
        let mut out = Vec::new();
        for page in pages {
            for c in page {
                if let Some(b) = c.get("body").and_then(|v| v.as_str()) {
                    out.push(b.to_string());
                }
            }
        }
        Ok(out)
    }
}

/// How a pull request is merged — the three strategies `gh pr merge` offers, as a CLOSED enum.
///
/// A closed enum rather than a string is the point. The argv this feeds is assembled from these
/// variants alone, so there is no spelling of a merge method that reaches `gh` from a caller —
/// and in particular no way for a config key, a room post or a request body to grow into
/// `--admin`, the one flag that would let this daemon land a pull request past its required
/// checks (design record `~/.rhapsody/docs/STUDIO-767-console-merge-action.md` §3/G2).
///
/// Only [`MergeMethod::Squash`] is wired today: it is what the sign-off pinned, and it is the
/// repo's own convention — the squash subject is the PR title release-please parses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMethod {
    Squash,
    Merge,
    Rebase,
}

impl MergeMethod {
    /// The `gh pr merge` flag this method is spelled as.
    fn flag(self) -> &'static str {
        match self {
            MergeMethod::Squash => "--squash",
            MergeMethod::Merge => "--merge",
            MergeMethod::Rebase => "--rebase",
        }
    }

    /// The method's name as an operator reads it, for a receipt or an audit line.
    pub fn name(self) -> &'static str {
        match self {
            MergeMethod::Squash => "squash",
            MergeMethod::Merge => "merge",
            MergeMethod::Rebase => "rebase",
        }
    }
}

/// How much of `gh`'s own chatter a merge carries back into the audit record. A merge prints one
/// or two lines; anything past this is not a report, and the record it lands in is a store event
/// an operator reads.
const MAX_MERGE_OUTPUT: usize = 2 << 10;

/// The fallible result of a [`MergeSource`] merge: whatever `gh` said about it on success (bounded,
/// for the audit record), or `gh`'s own complaint on failure.
///
/// There is no "nothing to do" case, unlike every read in this module and for
/// [`PrCommentSink`]'s reason: a caller that asked for a merge either got one or did not. Whether
/// the pull request was in a state worth merging at all is decided BEFORE this is called
/// ([`crate::runmerge`]), because that decision needs the run row and this primitive has only a
/// coordinate.
pub type MergeResult = Result<String, Box<dyn std::error::Error + Send + Sync>>;

/// Merges one pull request (STUDIO-767, slice 1).
///
/// **No Go counterpart**, and the second `gh` seam in this module that writes — but where
/// [`PrCommentSink`] writes a comment, this one moves `main`. Everything about its shape is that
/// difference:
///
/// * It is a separate trait, so a task holding a read seam cannot merge anything and a task
///   holding this one is visibly the merge path. The same argument [`OpenPrSource`] and
///   [`PrCommentSink`] are kept apart by, with more riding on it.
/// * The method is a closed [`MergeMethod`] and never a string, so the argv is not composable
///   from outside this module (see that type).
/// * **`--admin` is never passed.** Not as a parameter, not behind a config key, not behind a
///   flag. `main`'s protection has `enforce_admins: false` and the daemon's `gh` login holds
///   `admin:org`, so `--admin` is precisely the argument that turns an operator's click into a
///   way to land red code past `lint`/`test`/`web`/`desktop`. Its ABSENCE is the load-bearing
///   line of this feature, which is why it is pinned by an argv test rather than by prose
///   (`merge_pr_never_passes_admin`).
/// * `auto` arms GitHub's **own** auto-merge, so the pull request lands only when the required
///   contexts pass and this daemon holds no state, waits for nothing, and cannot merge a red pull
///   request even by mistake. That is the authorization boundary: GitHub's, not Rhapsody's.
///
/// Object-safe (held as `dyn MergeSource` by the off-loop merge path), so it is declared via
/// `async_trait`.
#[async_trait]
pub trait MergeSource: Send + Sync {
    /// `match_head` pins the commit GitHub must still see at the head, or `None` to merge whatever
    /// is there. See the implementation for why the auto-merge path always names one.
    async fn merge_pr(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        method: MergeMethod,
        auto: bool,
        match_head: Option<&str>,
    ) -> MergeResult;
}

#[async_trait]
impl MergeSource for GH {
    /// One `gh pr merge <number> --repo <owner>/<repo> <--squash|--merge|--rebase> [--auto]
    /// [--match-head-commit <sha>]`, and nothing else on the command line.
    ///
    /// `match_head` is GitHub's own optimistic-concurrency guard (STUDIO-874): the merge is
    /// REFUSED, by GitHub, if the head has moved off that commit. The auto-merge path always names
    /// one, because it decides on a head observed a moment earlier and a push in that window would
    /// otherwise land a commit no reviewer ever approved. `None` — the console's confirm handshake,
    /// which pins the head its own way — puts nothing on the command line.
    ///
    /// An incomplete coordinate is an ERROR rather than a quiet nothing, following
    /// [`PrCommentSink::post_pr_comment`]: a read at a coordinate that cannot exist has a true
    /// answer, whereas being asked to merge one is a caller bug, and here it is a caller bug about
    /// an irreversible action.
    ///
    /// Everything GitHub refuses — a conflict, a failing required check with `--auto` unavailable,
    /// a branch behind `main`, a pull request already merged — comes back as an `Err` carrying
    /// `gh`'s own words. The daemon never rebases, never force-pushes and never resolves a
    /// conflict on the operator's behalf; a refusal is reported and the operator acts.
    async fn merge_pr(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        method: MergeMethod,
        auto: bool,
        match_head: Option<&str>,
    ) -> MergeResult {
        if owner.is_empty() || repo.is_empty() || number <= 0 {
            return Err(
                format!("gh pr merge: incomplete coordinate {owner}/{repo}#{number}").into(),
            );
        }
        let slug = format!("{owner}/{repo}");
        let num = number.to_string();
        let mut args = vec![
            "pr",
            "merge",
            num.as_str(),
            "--repo",
            slug.as_str(),
            method.flag(),
        ];
        if auto {
            args.push("--auto");
        }
        // Trimmed, and an all-whitespace value is treated as absent rather than passed on: `gh`
        // would reject it, and the caller meant "no pin".
        let pin = match_head.map(str::trim).filter(|s| !s.is_empty());
        if let Some(sha) = pin {
            args.push("--match-head-commit");
            args.push(sha);
        }
        let out = self
            .run_off_task(args.into_iter().map(String::from).collect())
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh pr merge {num} --repo {slug}: {e}").into()
            })?;
        // Lossy, and bounded by characters rather than bytes so the cap cannot split one: this is
        // `gh`'s console chatter on its way into an audit record, not a value anything parses.
        let said = String::from_utf8_lossy(&out);
        Ok(said.trim().chars().take(MAX_MERGE_OUTPUT).collect())
    }
}

/// Brings a BEHIND pull request's head branch up to date with its base (STUDIO-874).
///
/// The ACTION half of the `BEHIND` question, and deliberately a different seam from
/// [`BranchUpdateSource`], which only READS whether the repository permits it. The read is a
/// repository fact anybody may ask for; this one writes to the head branch, so a caller that holds
/// the read cannot perform the write by mistake — the same split [`ResolveDeps`] makes between
/// judging a merge and performing one.
///
/// [`ResolveDeps`]: crate::runmerge::ResolveDeps
#[async_trait]
pub trait BranchUpdater: Send + Sync {
    async fn update_branch(&self, owner: &str, repo: &str, number: i64) -> MergeResult;
}

#[async_trait]
impl BranchUpdater for GH {
    /// One bounded `gh pr update-branch <number> --repo <owner>/<repo>`.
    ///
    /// No ref is named: `gh` merges the pull request's OWN base into its head, so there is no
    /// branch name here for a caller to supply, and therefore none to supply wrongly.
    ///
    /// Everything GitHub refuses — a conflict with the base, a repository that will not allow the
    /// update, a pull request already up to date — comes back as an `Err` carrying `gh`'s own
    /// words, exactly as [`MergeSource::merge_pr`] does. The daemon never resolves a conflict on
    /// the operator's behalf.
    async fn update_branch(&self, owner: &str, repo: &str, number: i64) -> MergeResult {
        if owner.is_empty() || repo.is_empty() || number <= 0 {
            return Err(format!(
                "gh pr update-branch: incomplete coordinate {owner}/{repo}#{number}"
            )
            .into());
        }
        let slug = format!("{owner}/{repo}");
        let num = number.to_string();
        let args = ["pr", "update-branch", num.as_str(), "--repo", slug.as_str()];
        let out = self
            .run_off_task(args.iter().map(|a| (*a).to_string()).collect())
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh pr update-branch {num} --repo {slug}: {e}").into()
            })?;
        let said = String::from_utf8_lossy(&out);
        Ok(said.trim().chars().take(MAX_MERGE_OUTPUT).collect())
    }
}

/// GitHub's `mergeStateStatus` for a pull request whose head branch is behind its base.
///
/// The one value the merge path acts on, named rather than spelled inline: with `main`'s
/// protection requiring branches to be up to date, `BEHIND` is a state GitHub's own auto-merge
/// cannot clear by itself unless the repository is allowed to update the branch
/// ([`BranchUpdateSource`]) — so arming a merge on it parks the pull request forever (STUDIO-784).
pub const MERGE_STATE_BEHIND: &str = "BEHIND";

/// GitHub's `mergeStateStatus` for a pull request whose head conflicts with its base.
///
/// The settled-conflict value, and the ONLY one the conflict route-back acts on (STUDIO-961): a
/// conflicted pull request is unfinished work rather than work awaiting a decision, so its ticket
/// belongs back with its author. Named rather than spelled inline, and compared exactly, so a
/// transient `UNKNOWN` — GitHub still computing mergeability — moves nothing.
pub const MERGE_STATE_DIRTY: &str = "DIRTY";

/// The fallible result of a [`MergeStateSource`] lookup: GitHub's own `mergeStateStatus`
/// upper-cased, or empty when GitHub states none.
///
/// A STRING and not a closed enum, unlike [`MergeMethod`] and [`PrStatus`], because the direction
/// of the risk is the other way round here. `mergeStateStatus` is GitHub's own open vocabulary
/// (`BEHIND`, `BLOCKED`, `CLEAN`, `DIRTY`, `DRAFT`, `HAS_HOOKS`, `UNKNOWN`, `UNSTABLE` today) and
/// it has grown before; a value this daemon does not recognise must reach the operator's receipt
/// verbatim rather than become an error that refuses a merge nothing is wrong with.
pub type MergeStateResult = Result<String, Box<dyn std::error::Error + Send + Sync>>;

/// Where GitHub thinks a pull request stands with respect to being MERGED — its
/// `mergeStateStatus`, and nothing else (STUDIO-784).
///
/// **Deliberately separate from [`PrStateSource`] as a SEAM.** The console merge action wants one
/// field for one click, and routing it through the watcher's poll would tie a console read to the
/// watcher's cadence for no benefit. Since STUDIO-961 the watcher's own poll ALSO carries
/// `mergeStateStatus` on the payload (see [`PrSnapshot::merge_state`]) — but on the SAME
/// `gh pr view` call, so it costs no extra round trip, and the two readers stay independent.
///
/// What the merge path does with the answer is refuse rather than arm an auto-merge that can never
/// fire: `main` has `strict: true` (a branch must be up to date to merge) with
/// `allow_update_branch: false` (GitHub will not update it either), so `BEHIND` is a refusal only
/// a push can clear — and reporting it as *"queued for merge"* would be a report of something that
/// will never happen.
///
/// Object-safe (held as `dyn MergeStateSource` by the off-loop merge path), so it is declared via
/// `async_trait`.
#[async_trait]
pub trait MergeStateSource: Send + Sync {
    async fn merge_state(&self, owner: &str, repo: &str, number: i64) -> MergeStateResult;
}

#[async_trait]
impl MergeStateSource for GH {
    /// One bounded `gh pr view <number> --repo <owner>/<repo> --json mergeStateStatus`.
    ///
    /// An incomplete coordinate is an ERROR rather than a quiet nothing, following
    /// [`MergeSource::merge_pr`] rather than [`PrStateSource::pr_state`]: this seam exists only on
    /// the merge path, where the coordinate has already been derived and validated, so a missing
    /// half of it is a caller bug about an irreversible action rather than a true "there is
    /// nothing here".
    ///
    /// A missing or non-string `mergeStateStatus` is EMPTY and not an error. GitHub computes
    /// mergeability lazily and answers `UNKNOWN` — or, briefly, nothing — while it does, and the
    /// merge path's rule is to act only on a value it positively recognises.
    async fn merge_state(&self, owner: &str, repo: &str, number: i64) -> MergeStateResult {
        if owner.is_empty() || repo.is_empty() || number <= 0 {
            return Err(
                format!("gh pr view: incomplete coordinate {owner}/{repo}#{number}").into(),
            );
        }
        let slug = format!("{owner}/{repo}");
        let num = number.to_string();
        let args = [
            "pr",
            "view",
            num.as_str(),
            "--repo",
            slug.as_str(),
            "--json",
            "mergeStateStatus",
        ];
        let body = self
            .run_off_task(args.map(String::from).into())
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh pr view {num} --repo {slug}: {e}").into()
            })?;
        let pr: serde_json::Value = serde_json::from_slice(&body).map_err(
            |e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("decode gh pr view {num} --repo {slug}: {e}").into()
            },
        )?;
        Ok(pr
            .get("mergeStateStatus")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_ascii_uppercase())
    }
}

/// The fallible result of a [`BranchUpdateSource`] lookup: whether the repository updates a pull
/// request's branch itself.
pub type BranchUpdateResult = Result<bool, Box<dyn std::error::Error + Send + Sync>>;

/// Whether a REPOSITORY will bring a pull request's branch up to date with its base on its own —
/// the `allow_update_branch` setting (STUDIO-784).
///
/// It is the other half of the `BEHIND` question, and it is a repository fact rather than a pull
/// request one, which is why it is its own seam: with it on, GitHub's auto-merge updates a behind
/// branch and lands the pull request, so refusing would be a false refusal; with it off, nothing
/// but a human push can clear the state.
///
/// The merge path asks this **only** when [`MergeStateSource`] answered [`MERGE_STATE_BEHIND`], so
/// an ordinary merge pays for no extra round trip at all.
///
/// Object-safe (held as `dyn BranchUpdateSource` by the off-loop merge path), so it is declared
/// via `async_trait`.
#[async_trait]
pub trait BranchUpdateSource: Send + Sync {
    async fn allows_branch_update(&self, owner: &str, repo: &str) -> BranchUpdateResult;

    /// Effective strict status-check protection on this PR's base, independently of whether
    /// GitHub permits updating branches. Other consumers do not need this read.
    async fn requires_up_to_date(
        &self,
        _owner: &str,
        _repo: &str,
        _number: i64,
    ) -> BranchUpdateResult {
        Ok(false)
    }
}

#[async_trait]
impl BranchUpdateSource for GH {
    async fn requires_up_to_date(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
    ) -> BranchUpdateResult {
        let query = r#"query($owner:String!,$repo:String!,$number:Int!) {
          repository(owner:$owner,name:$repo) { pullRequest(number:$number) {
            baseRefName baseRef { branchProtectionRule { requiresStatusChecks requiresStrictStatusChecks } }
          } }
        }"#;
        let bytes = self
            .run_off_task(vec![
                "api".into(),
                "graphql".into(),
                "-f".into(),
                format!("query={query}"),
                "-f".into(),
                format!("owner={owner}"),
                "-f".into(),
                format!("repo={repo}"),
                "-F".into(),
                format!("number={number}"),
            ])
            .await?;
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        if value.get("errors").is_some() {
            return Err("branch protection GraphQL read returned errors".into());
        }
        let pr = &value["data"]["repository"]["pullRequest"];
        let branch = pr["baseRefName"]
            .as_str()
            .ok_or("branch protection read has no base ref")?;
        let protection = &pr["baseRef"]["branchProtectionRule"];
        if protection["requiresStatusChecks"].as_bool() == Some(true)
            && protection["requiresStrictStatusChecks"].as_bool() == Some(true)
        {
            return Ok(true);
        }
        // Rulesets can enforce strict checks without a classic branchProtectionRule. The effective
        // branch-rules endpoint includes inherited rules and excludes disabled/evaluate rulesets.
        let encoded: String = branch
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        let bytes = self
            .run_off_task(vec![
                "api".into(),
                format!("repos/{owner}/{repo}/rules/branches/{encoded}"),
            ])
            .await?;
        let rules: Vec<serde_json::Value> = serde_json::from_slice(&bytes)?;
        Ok(rules.iter().any(|r| {
            r["type"] == "required_status_checks"
                && r["parameters"]["strict_required_status_checks_policy"] == true
        }))
    }

    /// One bounded `gh api repos/<owner>/<repo> --jq .allow_update_branch`.
    ///
    /// `--jq` rather than decoding the repository object, because that object is large and this
    /// wants one boolean out of it.
    ///
    /// An answer that is neither `true` nor `false` is an ERROR and never a default. Defaulting
    /// either way would be a guess about branch protection made silently at the seam: `true` would
    /// arm an auto-merge that cannot fire, and `false` would refuse a merge that would have
    /// landed. What to DO about not knowing is the caller's decision, made once, in the open —
    /// [`crate::runmerge::resolve_and_merge`] refuses the merge with the same actionable sentence
    /// a `false` earns, because it only asks this at all once GitHub has already said BEHIND. The
    /// commonest cause is a token without admin permission on the repository, for which
    /// `allow_update_branch` is simply absent from the payload and `--jq` yields `null`.
    async fn allows_branch_update(&self, owner: &str, repo: &str) -> BranchUpdateResult {
        if owner.is_empty() || repo.is_empty() {
            return Err(format!("gh api repos: incomplete coordinate {owner}/{repo}").into());
        }
        let ep = format!("repos/{owner}/{repo}");
        let body = self
            .run_off_task(
                ["api", ep.as_str(), "--jq", ".allow_update_branch"]
                    .map(String::from)
                    .into(),
            )
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh api {ep}: {e}").into()
            })?;
        match String::from_utf8_lossy(&body).trim() {
            "true" => Ok(true),
            "false" => Ok(false),
            other => Err(format!(
                "gh api {ep} --jq .allow_update_branch: unrecognised answer {other:?}"
            )
            .into()),
        }
    }
}

/// How much of a pull request's patch a diff read carries back (STUDIO-749).
///
/// A bound rather than a preference. `gh pr diff` will happily print a hundred megabytes for a
/// vendored-dependency pull request, and every byte of it would be held in this process, encoded
/// into a JSON response, and then parsed and rendered line by line by a browser — so an unbounded
/// read turns one operator opening a tab into a daemon-sized allocation. 512 KiB is far past any
/// diff a person reads and far short of anything that hurts.
///
/// The cut is reported ([`PrDiff::truncated`]) rather than hidden, because a diff that silently
/// stops is a diff an operator would read as complete.
pub const MAX_DIFF_BYTES: usize = 512 << 10;

/// A pull request's unified diff, and whether [`MAX_DIFF_BYTES`] cut it short.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrDiff {
    /// The unified diff exactly as `gh` printed it — `diff --git` headers, `@@` hunks and all.
    pub patch: String,
    /// Whether the patch above is only the head of the real one.
    pub truncated: bool,
}

/// The fallible result of a [`PrDiffSource`] read.
pub type PrDiffResult = Result<PrDiff, Box<dyn std::error::Error + Send + Sync>>;

/// Reads the unified diff of a pull request named by NUMBER (STUDIO-749; design record
/// `~/.rhapsody/docs/console-run-detail-design.md` §5, §9 slice 7).
///
/// **No Go counterpart** — the console's Diff tab is a Rhapsody addition, and this is the one
/// genuinely-new `gh` read the whole Trace plan asked for. It answers the question none of the
/// other seams in this module can: [`OpenPrSource`] gives a URL, [`PrStateSource`] a head SHA and
/// a state, [`MergeStateSource`] a word — none of them the change itself.
///
/// The diff is read from the PULL REQUEST rather than from the run's worktree on purpose. A
/// finished run's worktree is removed (the daemon calls `remove_worktree` when its ticket goes
/// terminal), so a worktree-based read would answer nothing for exactly the runs an operator wants
/// to read; and GitHub's pull-request diff is the three-dot `base...head` diff, which is "what
/// this run produced" in the only sense that survives `main` moving underneath it.
///
/// It is a READ and it writes nothing, so it is a separate trait from [`MergeSource`] for that
/// trait's own reason, read the other way round: a task holding this one is visibly not the merge
/// path.
///
/// Object-safe (held as `dyn PrDiffSource` by the off-loop diff path), so it is declared via
/// `async_trait`.
#[async_trait]
pub trait PrDiffSource: Send + Sync {
    async fn pr_diff(&self, owner: &str, repo: &str, number: i64) -> PrDiffResult;
}

#[async_trait]
impl PrDiffSource for GH {
    /// One bounded `gh pr diff <number> --repo <owner>/<repo> --color never`.
    ///
    /// `--color never` is pinned in the argv rather than left to `gh`'s tty detection. `gh`
    /// colorizes when it thinks it is talking to a terminal, and the daemon's runner is a
    /// [`RunFn`] whose real implementation is whatever the operator's environment makes of it — a
    /// `CLICOLOR_FORCE` in the daemon's env would be enough. ANSI escapes crossing into a JSON
    /// response and then into a browser is not a rendering nuisance, it is the console showing
    /// control characters as content, so the flag is asserted by
    /// `pr_diff_asks_gh_for_an_uncolored_diff`.
    ///
    /// An incomplete coordinate is an ERROR rather than a quiet empty diff, following
    /// [`MergeStateSource::merge_state`]: this seam is reached only once the coordinate has been
    /// derived from the run row and resolved against GitHub, so half a coordinate is a caller bug
    /// and an empty patch would read as "this run changed nothing".
    ///
    /// The patch is cut at [`MAX_DIFF_BYTES`], and the cut lands on a LINE boundary. A unified
    /// diff is parsed line by line by whatever renders it, so ending mid-line would hand the
    /// console half a `@@` header to classify — the one place a bound could turn into a wrong
    /// answer rather than a short one.
    async fn pr_diff(&self, owner: &str, repo: &str, number: i64) -> PrDiffResult {
        if owner.is_empty() || repo.is_empty() || number <= 0 {
            return Err(
                format!("gh pr diff: incomplete coordinate {owner}/{repo}#{number}").into(),
            );
        }
        let slug = format!("{owner}/{repo}");
        let num = number.to_string();
        let args = [
            "pr",
            "diff",
            num.as_str(),
            "--repo",
            slug.as_str(),
            "--color",
            "never",
        ];
        let out = self
            .run_off_task(args.iter().map(|a| (*a).to_string()).collect())
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh pr diff {num} --repo {slug}: {e}").into()
            })?;
        // Lossy rather than strict: a diff carries whatever bytes the touched files carry, and a
        // patch with one invalid sequence in it is still the change an operator wants to read.
        let text = String::from_utf8_lossy(&out);
        if text.len() <= MAX_DIFF_BYTES {
            return Ok(PrDiff {
                patch: text.into_owned(),
                truncated: false,
            });
        }
        // Back off to a char boundary first (the cap is a byte count and `text` is UTF-8), then
        // back off again to the end of the last WHOLE line inside it. A patch with no newline at
        // all in its first half-megabyte is not a diff anybody reads, and it degrades to the char
        // boundary rather than to nothing.
        let mut end = MAX_DIFF_BYTES;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        let cut = text[..end].rfind('\n').map_or(end, |i| i + 1);
        Ok(PrDiff {
            patch: text[..cut].to_string(),
            truncated: true,
        })
    }
}

/// The fallible result of a [`ReviewDiffSource`] read (STUDIO-960). Opaque like [`PrDiffResult`]:
/// every caller treats a failure the same way — the head move is not PROVEN to have carried no new
/// work, so a normal review round is armed — so the cause is only worth a log line.
pub type ReviewDiffResult = Result<String, Box<dyn std::error::Error + Send + Sync>>;

/// How many files a compare may report before its patch set is refused rather than fingerprinted
/// (STUDIO-960).
///
/// GitHub caps a compare's `files` array at 300 entries and drops the rest with no flag saying so,
/// so a fingerprint built from exactly that many entries could match while the real change sits in
/// the 301st — a SKIP on a diff nobody compared. `>= 300` therefore refuses to fingerprint at all,
/// and the caller degrades to a normal round, which is the safe direction for the one comparison
/// whose failure mode is a review that never happens.
pub const MAX_COMPARE_FILES: usize = 300;

/// Complete changed-file evidence for a PR head. Missing evidence requires code review.
#[derive(Debug, Clone, Default)]
pub struct ReviewSurface {
    pub files: Vec<String>,
    pub labels: Vec<String>,
}

fn review_surface_from_json(
    pr: &serde_json::Value,
    diff: &serde_json::Value,
) -> Option<ReviewSurface> {
    let files = diff.get("files")?.as_array()?;
    if files.is_empty()
        || files.len() >= MAX_COMPARE_FILES
        || pr.get("changed_files")?.as_u64()? != files.len() as u64
    {
        return None;
    }
    let mut paths = Vec::new();
    for file in files {
        paths.push(file.get("filename")?.as_str()?.to_string());
        if file.get("status")?.as_str()? == "renamed" {
            paths.push(file.get("previous_filename")?.as_str()?.to_string());
        }
    }
    let labels = pr
        .get("labels")?
        .as_array()?
        .iter()
        .map(|l| l.get("name")?.as_str().map(str::to_string))
        .collect::<Option<Vec<_>>>()?;
    Some(ReviewSurface {
        files: paths,
        labels,
    })
}

/// A strict patch-id: the normalization that lets two patches introducing the SAME change against
/// DIFFERENT bases compare equal (STUDIO-977).
///
/// A head move that folds the base branch into the branch rewrites the `@@ -a,b +c,d @@` ranges of
/// every hunk without changing a single line the branch itself adds or removes. Comparing the raw
/// diff text therefore calls such a move a CHANGE even though the change under review is the same —
/// `makewhatis/rhapsody#213` is the live case: approved at `e2c52c1`, the author merged `main` to
/// `d17d0b7`, and the two GitHub compares are byte-different while `git patch-id --stable` returns
/// the same id for both. (`#209`, the other incident the ticket names, was in fact byte-equal — its
/// approval was killed not here but by the deliberate STUDIO-838 handoff re-arm, which resets a
/// re-introduced row to `requested`; this function changes none of that.)
///
/// The input is [`merge_base_patch`]'s fingerprint: a flat NUL-separated field list,
/// `filename \0 status \0 patch \0` per file. This splits on `\0` only and normalizes ONLY the patch
/// field, so a filename or status can never be mistaken for diff text. Within the patch it drops the
/// two things `git patch-id` drops: an `index <blob>..<blob>` line and the ranges inside a
/// `@@ … @@` header, keeping the heading. `--stable`'s independence from file ORDER is already
/// [`merge_base_patch`]'s sort.
///
/// **Stricter than `git patch-id --stable` in one direction, deliberately:** git also ignores ALL
/// whitespace; this keeps it. Two patches differing only in whitespace therefore compare UNEQUAL
/// here but equal under git. That is the safe direction for an approval carry — a whitespace-only
/// change to a YAML block or a string literal is a real change, and silently carrying a verdict over
/// it is the failure this feature exists to avoid. The PR body records this as a known divergence.
///
/// Deliberately not `git patch-id` itself: the watcher holds no checkout and must not, and shelling
/// `git` per comparison would need a mirror of a repository the daemon may not have and a second
/// process per poll. The comparison here is over data already fetched.
///
/// The return value is a **fixed-size** identifier — the lowercase-hex SHA-256 of the normalized
/// fingerprint — not the normalized text itself (STUDIO-1010, the M2 review's first follow-up). The
/// normalized text is a whole diff; storing it on every watch row and finding row carried ~100KB per
/// row, and `record_review_evidence` re-read it on every sweep tick. The digest is order- and
/// content-identical to the text it replaces for every comparison this crate makes (§5.4's predicate
/// and `same_change` both compare two ids for equality), so only the storage size and the read cost
/// change. [`normalized_patch`] keeps the text form available for tests that need to see what is
/// hashed.
pub fn stable_patch_id(fingerprint: &str) -> String {
    let normalized = normalized_patch(fingerprint);
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    hasher.update(normalized.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// The normalized form of a [`merge_base_patch`] fingerprint, before it is hashed by
/// [`stable_patch_id`] (STUDIO-1010). Exposed so a test can assert what the digest is taken over;
/// production always goes through [`stable_patch_id`].
pub fn normalized_patch(fingerprint: &str) -> String {
    let mut out = String::with_capacity(fingerprint.len());
    // `merge_base_patch` emits exactly three NUL-separated fields per file and a trailing NUL, so
    // the flat list is `[filename, status, patch, filename, status, patch, ""]`. No field may
    // contain a `\0` (a GitHub filename, status and unified diff are all NUL-free) and only the
    // patch may contain a `\n`, so splitting on `\0` alone preserves every boundary — a filename
    // such as `index old`, which git permits, is emitted verbatim rather than read as diff text.
    // Only the third field of each triple is a patch; every other field is emitted verbatim,
    // including any trailing partial field of a malformed input.
    for (i, field) in fingerprint.split('\0').enumerate() {
        if i % 3 == 2 {
            write_normalized_patch(&mut out, field);
        } else {
            out.push_str(field);
        }
        out.push('\0');
    }
    out
}

/// Normalize one file's patch: drop an `index <blob>..<blob>` metadata line and the line ranges of
/// every `@@ … @@` header, keeping the hunk section heading. Appends to `out`; see
/// [`stable_patch_id`]. Only ever called on a patch FIELD, never on a filename or status.
fn write_normalized_patch(out: &mut String, patch: &str) {
    for line in patch.split('\n') {
        if line.starts_with("index ") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("@@") {
            // `@@ -a,b +c,d @@ optional heading`: keep only the heading, which is the part a change
            // to the hunk's meaning would move, and never the ranges a base move rewrites.
            let heading = rest.split_once("@@").map(|(_, t)| t).unwrap_or("");
            out.push_str("@@");
            out.push_str(heading);
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
}

/// Whether two [`merge_base_patch`] fingerprints describe the SAME change under review — a
/// patch-id comparison, never a byte comparison (STUDIO-977). See [`stable_patch_id`] for why the
/// distinction is load-bearing: the raw texts can differ on a base-preserving merge (`#213` does).
pub fn same_change(a: &str, b: &str) -> bool {
    stable_patch_id(a) == stable_patch_id(b)
}

/// Reads a pull request's diff-against-its-base at two different heads, so the watcher can tell a
/// HEAD MOVE THAT CARRIED NO NEW WORK from one that did (STUDIO-960).
///
/// **No Go counterpart** — the ticketless review watcher is a Rhapsody addition end to end.
///
/// The question this answers is deliberately not "did the head move" (the watcher already knows
/// that) and not "was the move a rebase" (a rebase, a squash, an amend and a `gh pr update-branch`
/// all look identical from outside). It is "did the DIFF change": a rebase that carries no new work
/// produces a byte-identical three-dot diff at a brand-new SHA, and only a comparison of the diffs
/// can prove that. A rebase that resolved a conflict produces the same new SHA with a DIFFERENT
/// diff, and is real work.
///
/// Read from the point of view of the repository's own objects rather than the current pull
/// request, because `gh pr diff` only ever reflects the CURRENT head — an arbitrary commit needs
/// the compare endpoint. Both ends of the comparison are read the same way, so the fingerprints are
/// comparable by construction.
///
/// Object-safe (the off-loop watcher holds it as `Option<Arc<dyn ReviewDiffSource>>`), so it is
/// declared via `async_trait`.
#[async_trait]
pub trait ReviewDiffSource: Send + Sync {
    /// Complete changed paths (including rename sources) at a pinned head, or no proof.
    async fn review_surface(
        &self,
        _owner: &str,
        _repo: &str,
        _number: i64,
        _head: &str,
    ) -> Result<Option<ReviewSurface>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(None)
    }
    /// The branch the pull request targets, e.g. `main` — the base half of every compare below.
    ///
    /// An EMPTY string is an error rather than a default: the diff-against-base is meaningless
    /// without a base, and defaulting to the repository's default branch would silently compare
    /// against the wrong one for any pull request that targets another. The caller degrades to a
    /// normal round on the error.
    async fn pr_base_ref(&self, owner: &str, repo: &str, number: i64) -> ReviewDiffResult;

    /// A fingerprint of the three-dot diff `merge-base(base, sha)..sha` — what the pull request
    /// would introduce against `base`, at exactly `sha`.
    ///
    /// Two calls to this method for two commits, with the same `base` and at the same moment, are
    /// comparable through [`same_change`]: a match means the two commits carry the same change,
    /// whatever their parents are — a patch-id comparison that forgives the hunk line numbers and
    /// blob hashes a base-preserving merge rewrites, never a byte comparison (STUDIO-977). An error
    /// means the diff could not be read IN FULL — a missing patch for a
    /// binary or oversized file, or a compare too large to enumerate — and the caller must arm a
    /// normal round rather than treat it as a non-answer.
    async fn merge_base_patch(
        &self,
        owner: &str,
        repo: &str,
        base: &str,
        sha: &str,
    ) -> ReviewDiffResult;
}

#[async_trait]
impl ReviewDiffSource for GH {
    async fn review_surface(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        head: &str,
    ) -> Result<Option<ReviewSurface>, Box<dyn std::error::Error + Send + Sync>> {
        let path = format!("repos/{owner}/{repo}/pulls/{number}");
        let body = self.run_off_task(vec!["api".into(), path]).await?;
        let pr: serde_json::Value = serde_json::from_slice(&body)?;
        if pr["head"]["sha"].as_str() != Some(head) {
            return Ok(None);
        }
        let Some(base) = pr["base"]["sha"].as_str().filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let path = format!("repos/{owner}/{repo}/compare/{base}...{head}");
        let body = self.run_off_task(vec!["api".into(), path]).await?;
        let diff: serde_json::Value = serde_json::from_slice(&body)?;
        Ok(review_surface_from_json(&pr, &diff))
    }
    /// One bounded `gh api repos/<owner>/<repo>/pulls/<number> --jq .base.ref`.
    async fn pr_base_ref(&self, owner: &str, repo: &str, number: i64) -> ReviewDiffResult {
        if owner.is_empty() || repo.is_empty() || number <= 0 {
            return Err(
                format!("gh api pulls: incomplete coordinate {owner}/{repo}#{number}").into(),
            );
        }
        let path = format!("repos/{owner}/{repo}/pulls/{number}");
        let body = self
            .run_off_task(
                ["api", path.as_str(), "--jq", ".base.ref"]
                    .map(String::from)
                    .into(),
            )
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh api {path} --jq .base.ref: {e}").into()
            })?;
        let base = String::from_utf8_lossy(&body).trim().to_string();
        if base.is_empty() {
            return Err(format!("gh api {path}: the pull request named no base branch").into());
        }
        Ok(base)
    }

    /// One bounded `gh api repos/<owner>/<repo>/compare/<base>...<sha>`, reduced to a fingerprint of
    /// its `files` array.
    ///
    /// The fingerprint is every file's `filename`, `status` and `patch`, sorted by filename and
    /// joined with NUL separators. It is deliberately NOT the files' blob SHAs: a `gh pr update-branch`
    /// folds the base into the head, which changes the blob of every file the branch touched even
    /// when the branch's own CHANGE is untouched, while the three-dot `patch` — the delta the pull
    /// request introduces — is exactly what stays the same. Blob SHAs would report "changed" on
    /// every update-branch, defeating the feature it exists for.
    ///
    /// A file with no `patch` is an ERROR, never an empty contribution. GitHub omits `patch` for a
    /// binary file and for a diff it will not render, and a fingerprint that silently skipped such a
    /// file could match across a REAL change to it — the one direction that must never happen.
    async fn merge_base_patch(
        &self,
        owner: &str,
        repo: &str,
        base: &str,
        sha: &str,
    ) -> ReviewDiffResult {
        if owner.is_empty() || repo.is_empty() || base.trim().is_empty() || sha.trim().is_empty() {
            return Err(format!(
                "gh api compare: incomplete coordinate {owner}/{repo} {base}...{sha}"
            )
            .into());
        }
        let path = format!("repos/{owner}/{repo}/compare/{base}...{sha}");
        let body = self
            .run_off_task(vec!["api".into(), path.clone()])
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh api {path}: {e}").into()
            })?;
        let v: serde_json::Value = serde_json::from_slice(&body).map_err(
            |e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("decode gh api {path}: {e}").into()
            },
        )?;
        let files = v
            .get("files")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh api {path}: expected a files array").into()
            })?;
        if files.len() >= MAX_COMPARE_FILES {
            return Err(format!(
                "gh api {path}: {MAX_COMPARE_FILES}+ files; the compare is truncated and cannot be \
                 proven identical"
            )
            .into());
        }
        let mut entries: Vec<String> = Vec::with_capacity(files.len());
        for f in files {
            let filename = f
                .get("filename")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| -> Box<dyn std::error::Error + Send + Sync> {
                    format!("gh api {path}: a file entry has no filename").into()
                })?;
            let status = f
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let patch = f.get("patch").and_then(serde_json::Value::as_str).ok_or_else(
                || -> Box<dyn std::error::Error + Send + Sync> {
                    format!(
                        "gh api {path}: {filename} has no readable patch (binary or too large); the \
                         diff cannot be proven unchanged"
                    )
                    .into()
                },
            )?;
            entries.push(format!("{filename}\u{0}{status}\u{0}{patch}\u{0}"));
        }
        entries.sort();
        Ok(entries.concat())
    }
}

/// The LOCAL-MIRROR half of the no-op-rebase proof (STUDIO-1672).
///
/// [`ReviewDiffSource`] proves a head move carried no work from GitHub's compare API, whose `patch`
/// is omitted for a large or binary file — so a pull request that touches a lockfile can never be
/// proven unchanged there and re-arms a full round on every rebase (carini#22). This seam reads the
/// same proof from the repository's own bare mirror instead: the tree ids, and the `git patch-id
/// --verbatim` of `merge-base(base, sha)..sha`, which GitHub never has to render. (`--verbatim`, not
/// `--stable`, so a whitespace-only edit is seen as new work — review B1.)
///
/// Object-safe (the off-loop watcher holds it as `Option<Arc<dyn ReviewMirrorSource>>`).
#[async_trait]
pub trait ReviewMirrorSource: Send + Sync {
    /// Freshens the mirror from origin. An error means the mirror could not be fetched, and the
    /// caller must fall back to the compare-API path.
    async fn sync(&self, repo_url: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// The tree object id of `sha` in the mirror. An error means `sha` is not in the mirror (or the
    /// read failed); the caller then fails closed for that head rather than guessing.
    async fn tree_id(&self, repo_url: &str, sha: &str) -> ReviewDiffResult;

    /// The `git patch-id --verbatim` of `merge-base(base, sha)..sha` from the mirror — content, not
    /// commit identity, so a rebase that carries the same change keeps it, while a whitespace-only
    /// edit changes it.
    async fn merge_base_patch_id(&self, repo_url: &str, base: &str, sha: &str) -> ReviewDiffResult;
}

/// Boxes any displayable mirror error, matching [`ReviewDiffResult`]'s opaque error.
fn mirror_err(e: impl std::fmt::Display) -> Box<dyn std::error::Error + Send + Sync> {
    format!("{e}").into()
}

/// A [`ReviewMirrorSource`] over an already-built workspace [`Manager`](rhapsody_workspace::Manager).
/// Used by the daemon when a live manager is in hand and by tests that drive the mirror against a
/// real temporary repository.
pub struct WorkspaceMirrorSource {
    manager: Arc<rhapsody_workspace::Manager>,
}

impl WorkspaceMirrorSource {
    pub fn new(manager: Arc<rhapsody_workspace::Manager>) -> WorkspaceMirrorSource {
        WorkspaceMirrorSource { manager }
    }
}

#[async_trait]
impl ReviewMirrorSource for WorkspaceMirrorSource {
    async fn sync(&self, repo_url: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.manager.sync_mirror(repo_url).await.map_err(mirror_err)
    }

    async fn tree_id(&self, repo_url: &str, sha: &str) -> ReviewDiffResult {
        self.manager
            .tree_id(repo_url, sha)
            .await
            .map_err(mirror_err)
    }

    async fn merge_base_patch_id(&self, repo_url: &str, base: &str, sha: &str) -> ReviewDiffResult {
        self.manager
            .merge_base_patch_id(repo_url, base, sha)
            .await
            .map_err(mirror_err)
    }
}

/// The daemon's [`ReviewMirrorSource`]: it resolves the LIVE workspace manager through the control
/// handle — the same round-trip the manager reads and the prune driver use — so the review watcher
/// shares the orchestrator's per-repo lock registry rather than standing up a second one. The
/// manager is resolved once and cached; a reload that swaps it for an equivalent-rooted manager is
/// invisible to mirror reads, which key only on the root.
pub struct LiveMirrorSource {
    control: crate::ControlHandle,
    manager: tokio::sync::OnceCell<Arc<rhapsody_workspace::Manager>>,
}

impl LiveMirrorSource {
    pub fn new(control: crate::ControlHandle) -> LiveMirrorSource {
        LiveMirrorSource {
            control,
            manager: tokio::sync::OnceCell::new(),
        }
    }

    async fn manager(
        &self,
    ) -> Result<&Arc<rhapsody_workspace::Manager>, Box<dyn std::error::Error + Send + Sync>> {
        self.manager
            .get_or_try_init(|| async {
                let plan = self
                    .control
                    .workspace_gc_plan()
                    .await
                    .ok_or_else(|| mirror_err("the control task is gone"))?;
                plan.mgr
                    .ok_or_else(|| mirror_err("the workspace is not available yet"))
            })
            .await
    }
}

#[async_trait]
impl ReviewMirrorSource for LiveMirrorSource {
    async fn sync(&self, repo_url: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.manager()
            .await?
            .sync_mirror(repo_url)
            .await
            .map_err(mirror_err)
    }

    async fn tree_id(&self, repo_url: &str, sha: &str) -> ReviewDiffResult {
        self.manager()
            .await?
            .tree_id(repo_url, sha)
            .await
            .map_err(mirror_err)
    }

    async fn merge_base_patch_id(&self, repo_url: &str, base: &str, sha: &str) -> ReviewDiffResult {
        self.manager()
            .await?
            .merge_base_patch_id(repo_url, base, sha)
            .await
            .map_err(mirror_err)
    }
}

/// One entry of a pull request's status-check rollup: what ran, and how it went.
///
/// Two fields, because two is what an operator reads off a checks row and everything else GitHub
/// carries (started_at, the app that owns it, the run's URL) is a second surface's problem. Both
/// are GitHub's own strings — this daemon classifies neither, for [`MergeStateResult`]'s reason:
/// the vocabulary is GitHub's, it has grown before, and a check state this console has never heard
/// of is exactly the one worth showing.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CheckRun {
    /// The check's name as GitHub reports it — `name` for a check run, `context` for the older
    /// status contexts.
    pub name: String,
    /// The check's verdict, upper-cased: `SUCCESS`, `FAILURE`, `IN_PROGRESS`, `PENDING`, … Empty
    /// when GitHub stated none.
    pub state: String,
}

/// The fallible result of a [`PrChecksSource`] read.
pub type PrChecksResult = Result<Vec<CheckRun>, Box<dyn std::error::Error + Send + Sync>>;

/// Reads a pull request's status-check rollup (STUDIO-749).
///
/// **No Go counterpart.** It exists because the design record's slice 7 asks the diff surface to
/// carry "PR number / checks / mergeability where resolvable", and checks were the one of those
/// three no seam in this module answered. Mergeability is NOT re-derived here: the daemon already
/// serves its verdict on its own route, and a second implementation of the same judgement is the
/// defect [`crate::runmerge`]'s shared `resolve_pull_request` exists to prevent.
///
/// Object-safe, so it is declared via `async_trait`.
#[async_trait]
pub trait PrChecksSource: Send + Sync {
    async fn pr_checks(&self, owner: &str, repo: &str, number: i64) -> PrChecksResult;
}

#[async_trait]
impl PrChecksSource for GH {
    /// One bounded `gh pr view <number> --repo <owner>/<repo> --json statusCheckRollup`.
    ///
    /// The rollup is heterogeneous — modern `CheckRun` entries carry `name` + `status` +
    /// `conclusion`, older `StatusContext` entries carry `context` + `state` — so this reads the
    /// fields it wants wherever they are rather than branching on `__typename`. That is
    /// deliberately tolerant: a third shape GitHub adds later still yields a name and a state if
    /// it spells them the way the first two do, and yields nothing rather than an error if it does
    /// not.
    ///
    /// A check with no name at all is DROPPED, because a nameless row tells an operator nothing
    /// and cannot be looked up. A missing or absent rollup is an EMPTY list and not an error:
    /// GitHub answers `null` for a pull request with no checks configured, which is a true answer.
    ///
    /// An incomplete coordinate is an error, for [`PrDiffSource::pr_diff`]'s reason.
    async fn pr_checks(&self, owner: &str, repo: &str, number: i64) -> PrChecksResult {
        if owner.is_empty() || repo.is_empty() || number <= 0 {
            return Err(
                format!("gh pr view: incomplete coordinate {owner}/{repo}#{number}").into(),
            );
        }
        let slug = format!("{owner}/{repo}");
        let num = number.to_string();
        let args = [
            "pr",
            "view",
            num.as_str(),
            "--repo",
            slug.as_str(),
            "--json",
            "statusCheckRollup",
        ];
        let body = self
            .run_off_task(args.iter().map(|a| (*a).to_string()).collect())
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh pr view {num} --repo {slug}: {e}").into()
            })?;
        let pr: serde_json::Value = serde_json::from_slice(&body).map_err(
            |e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("decode gh pr view {num} --repo {slug}: {e}").into()
            },
        )?;
        Ok(parse_check_rollup(&pr))
    }
}

/// A trimmed non-empty string field of a JSON object, or `None`. Written once because
/// [`PrChecksSource::pr_checks`] reads five differently-spelled fields and an empty string must
/// fall through to the next spelling rather than win.
fn str_field(v: &serde_json::Value, key: &str) -> Option<String> {
    let s = v.get(key).and_then(serde_json::Value::as_str)?.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// The status-check rollup of a `gh pr view --json statusCheckRollup` body, normalized to
/// [`CheckRun`]s. Shared by [`PrChecksSource::pr_checks`] and [`ManagerGhSource::manager_pr`] so
/// the two readings of the same GitHub field cannot drift.
fn parse_check_rollup(pr: &serde_json::Value) -> Vec<CheckRun> {
    let Some(rollup) = pr
        .get("statusCheckRollup")
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    rollup
        .iter()
        .filter_map(|c| {
            let name = str_field(c, "name")
                .or_else(|| str_field(c, "context"))
                .unwrap_or_default();
            if name.is_empty() {
                return None;
            }
            // `conclusion` first: a completed check run carries BOTH, and `status` would say
            // `COMPLETED` for a failure. `state` is the status-context spelling of the same thing.
            let state = str_field(c, "conclusion")
                .or_else(|| str_field(c, "status"))
                .or_else(|| str_field(c, "state"))
                .unwrap_or_default();
            Some(CheckRun {
                name,
                state: state.to_ascii_uppercase(),
            })
        })
        .collect()
}

/// The fallible result of a [`ManagerGhSource`] read.
pub type ManagerGhResult = Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>>;

/// The host's own off-loop `gh` reads for a manager run (STUDIO-1014; design record
/// `manager-agent-design.md` §4.4). **No Go counterpart.**
///
/// This is the ONE place the manager's pull-request reads reach GitHub: a manager run has no `gh`
/// and no network, so the daemon answers instead (§4.2, §4.3). Every call goes through
/// [`GH::run_off_task`], so it is bounded by [`GH_EXEC_TIMEOUT`] and runs on the blocking pool, and
/// every returned list is additionally bounded in COUNT by [`MAX_MANAGER_PR_ITEMS`] and says so
/// when it cuts.
///
/// Object-safe, so it is declared via `async_trait`.
#[async_trait]
pub trait ManagerGhSource: Send + Sync {
    /// The pull request's head, base, state, draft, mergeable and the checks at head.
    async fn manager_pr(&self, owner: &str, repo: &str, number: i64) -> ManagerGhResult;
    /// Comments and reviews created after `since` (an RFC3339 timestamp; empty ⇒ all).
    async fn manager_pr_activity(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        since: &str,
    ) -> ManagerGhResult;
    /// Commits after `since` (a sha; empty ⇒ all), oldest first.
    async fn manager_pr_commits(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        since: &str,
    ) -> ManagerGhResult;
}

/// The most items any one manager pull-request read returns. Beyond it the read is cut and the body
/// carries `"truncated": true`, so the model can tell a short answer from a cut one.
pub const MAX_MANAGER_PR_ITEMS: usize = 200;

/// Rejects an incomplete coordinate the way the module's other reads do — a nameless pull request
/// cannot be looked up.
fn manager_gh_coordinate(
    owner: &str,
    repo: &str,
    number: i64,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if owner.is_empty() || repo.is_empty() || number <= 0 {
        return Err(
            format!("gh manager read: incomplete coordinate {owner}/{repo}#{number}").into(),
        );
    }
    Ok(())
}

/// Keeps only the entries of `items` whose `createdAt` is strictly after `since` (all when `since`
/// is empty), capped at [`MAX_MANAGER_PR_ITEMS`]. Returns the kept slice and whether it was cut.
fn newer_than(items: Option<&serde_json::Value>, since: &str) -> (Vec<serde_json::Value>, bool) {
    let empty = Vec::new();
    let all = items
        .and_then(serde_json::Value::as_array)
        .unwrap_or(&empty);
    let mut kept: Vec<serde_json::Value> = all
        .iter()
        .filter(|it| {
            since.is_empty()
                || str_field(it, "createdAt").is_none_or(|created| created.as_str() > since)
        })
        .cloned()
        .collect();
    let truncated = kept.len() > MAX_MANAGER_PR_ITEMS;
    kept.truncate(MAX_MANAGER_PR_ITEMS);
    (kept, truncated)
}

#[async_trait]
impl ManagerGhSource for GH {
    /// One bounded `gh pr view <number> --repo <owner>/<repo> --json
    /// headRefOid,baseRefName,state,isDraft,mergeable,mergeStateStatus,statusCheckRollup`.
    async fn manager_pr(&self, owner: &str, repo: &str, number: i64) -> ManagerGhResult {
        manager_gh_coordinate(owner, repo, number)?;
        let num = number.to_string();
        let slug = format!("{owner}/{repo}");
        let args = [
            "pr",
            "view",
            num.as_str(),
            "--repo",
            slug.as_str(),
            "--json",
            "headRefOid,baseRefName,state,isDraft,mergeable,mergeStateStatus,statusCheckRollup",
        ];
        let body = self
            .run_off_task(args.iter().map(|a| (*a).to_string()).collect())
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh pr view {num} --repo {slug}: {e}").into()
            })?;
        let pr: serde_json::Value = serde_json::from_slice(&body).map_err(
            |e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("decode gh pr view {num} --repo {slug}: {e}").into()
            },
        )?;
        let checks: Vec<serde_json::Value> = parse_check_rollup(&pr)
            .into_iter()
            .map(|c| serde_json::json!({ "name": c.name, "state": c.state }))
            .collect();
        Ok(serde_json::json!({
            "head": str_field(&pr, "headRefOid").unwrap_or_default(),
            "base": str_field(&pr, "baseRefName").unwrap_or_default(),
            "state": str_field(&pr, "state").unwrap_or_default(),
            "draft": pr.get("isDraft").and_then(serde_json::Value::as_bool).unwrap_or(false),
            "mergeable": str_field(&pr, "mergeable").unwrap_or_default(),
            "merge_state": str_field(&pr, "mergeStateStatus").unwrap_or_default(),
            "checks": checks,
        }))
    }

    /// One bounded `gh pr view <number> --repo <owner>/<repo> --json comments,reviews`, filtered to
    /// entries created after `since`.
    async fn manager_pr_activity(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        since: &str,
    ) -> ManagerGhResult {
        manager_gh_coordinate(owner, repo, number)?;
        let num = number.to_string();
        let slug = format!("{owner}/{repo}");
        let args = [
            "pr",
            "view",
            num.as_str(),
            "--repo",
            slug.as_str(),
            "--json",
            "comments,reviews",
        ];
        let body = self
            .run_off_task(args.iter().map(|a| (*a).to_string()).collect())
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh pr view {num} --repo {slug} --json comments,reviews: {e}").into()
            })?;
        let pr: serde_json::Value = serde_json::from_slice(&body).map_err(
            |e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("decode gh pr view {num} --repo {slug}: {e}").into()
            },
        )?;
        let (comments, cut_comments) = newer_than(pr.get("comments"), since);
        let (reviews, cut_reviews) = newer_than(pr.get("reviews"), since);
        Ok(serde_json::json!({
            "comments": comments,
            "reviews": reviews,
            "since": since,
            "truncated": cut_comments || cut_reviews,
        }))
    }

    /// One bounded `gh pr view <number> --repo <owner>/<repo> --json commits`, taking the commits
    /// after `since` (when `since` names one of them; otherwise all).
    async fn manager_pr_commits(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        since: &str,
    ) -> ManagerGhResult {
        manager_gh_coordinate(owner, repo, number)?;
        let num = number.to_string();
        let slug = format!("{owner}/{repo}");
        let args = [
            "pr",
            "view",
            num.as_str(),
            "--repo",
            slug.as_str(),
            "--json",
            "commits",
        ];
        let body = self
            .run_off_task(args.iter().map(|a| (*a).to_string()).collect())
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh pr view {num} --repo {slug} --json commits: {e}").into()
            })?;
        let pr: serde_json::Value = serde_json::from_slice(&body).map_err(
            |e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("decode gh pr view {num} --repo {slug}: {e}").into()
            },
        )?;
        let empty = Vec::new();
        let all = pr
            .get("commits")
            .and_then(serde_json::Value::as_array)
            .unwrap_or(&empty);
        // `since` is a sha: everything AFTER it in GitHub's oldest-first list. A sha the list does
        // not name (a force-push head, a fork sha) yields ALL commits rather than a false "none".
        let start = if since.is_empty() {
            0
        } else {
            all.iter()
                .position(|c| {
                    str_field(c, "oid").is_some_and(|oid| oid == since || oid.starts_with(since))
                })
                .map_or(0, |i| i + 1)
        };
        let mut kept: Vec<serde_json::Value> = all[start..].to_vec();
        let truncated = kept.len() > MAX_MANAGER_PR_ITEMS;
        kept.truncate(MAX_MANAGER_PR_ITEMS);
        let commits: Vec<serde_json::Value> = kept
            .iter()
            .map(|c| {
                serde_json::json!({
                    "oid": str_field(c, "oid").unwrap_or_default(),
                    "message_headline": str_field(c, "messageHeadline").unwrap_or_default(),
                    "message_body": str_field(c, "messageBody").unwrap_or_default(),
                    "committed_date": str_field(c, "committedDate").unwrap_or_default(),
                    "authors": c.get("authors").cloned().unwrap_or(serde_json::Value::Null),
                })
            })
            .collect();
        Ok(serde_json::json!({
            "commits": commits,
            "since": since,
            "truncated": truncated,
        }))
    }
}

/// Where a pull request stands, as GitHub's GraphQL `PullRequestState` reports it. Three values,
/// not two: the watcher retires a MERGED pull request and a CLOSED one for different reasons and
/// records them differently, and `mergedAt` alone cannot be trusted to tell them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrStatus {
    Open,
    Merged,
    Closed,
}

/// What one number-keyed lookup learned about a pull request the daemon is entitled to look at.
///
/// `head_sha` is the reason this type exists: it is the only thing that distinguishes "the author
/// pushed fixes" from "nothing happened since the last poll", and no other `gh` helper in this
/// module returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSnapshot {
    /// `headRefOid` — the exact commit at the head of the pull request.
    pub head_sha: String,
    pub status: PrStatus,
    /// `isDraft` — whether the pull request is still a draft, and so cannot be merged by anyone.
    /// `None` when GitHub's answer carried no boolean: the field is absent or is not a boolean. A
    /// payload that does not say is deliberately not an error — the lookup also serves the review
    /// watcher's head observation, and one field must not blind it — so an unstated answer is
    /// `None` here and each caller decides what it means.
    ///
    /// Read because `mergeStateStatus` does NOT cover it: a draft with approvals and green checks
    /// reports `CLEAN`, and `gh pr merge` then fails with `GraphQL: Pull Request is still a draft`
    /// (STUDIO-881). It is on this payload rather than a seam of its own so the gate costs no extra
    /// round trip — the auto-merge already re-resolves the pull request here before merging.
    ///
    /// **The readers want opposite things from an unstated answer**, so each reads it through its
    /// own method rather than a shared default:
    /// [`draft_blocks_merge`](Self::draft_blocks_merge) (STUDIO-881) refuses unless GitHub
    /// POSITIVELY said this is not a draft — a merge must never happen on a guess — while
    /// [`draft_observed`](Self::draft_observed) (STUDIO-962) acts only on a POSITIVELY observed
    /// draft, because a summon reopens the author's run and must never do so on a guess either. The
    /// third read, [`draft_published`](Self::draft_published), is the poke's state-clearing gate: it
    /// forgets a ledger only on a POSITIVELY observed publication, never on an unstated answer that
    /// might otherwise restart a cycle already handed to a human. Do not collapse these back into
    /// one `bool` with one default: the safe directions are opposite, and a single default is safe
    /// for exactly one of them.
    pub is_draft: Option<bool>,
    /// `mergedAt`, when GitHub states one it can parse. Informational: [`PrStatus::Merged`] is what
    /// a caller acts on.
    pub merged_at: Option<DateTime<Utc>>,
    /// The head repository as `owner/repo` — the value the trust guard below accepted, kept so a
    /// caller can name it in a log without asking GitHub a second time.
    pub head_repo: String,
    /// Whether this PR carries the per-PR operator hold label `rhapsody:hold`.
    pub held: bool,
    /// `mergeStateStatus` — GitHub's own verdict on whether the pull request can be merged, upper-
    /// cased, or EMPTY when GitHub states none (STUDIO-961).
    ///
    /// Read on this payload rather than through [`MergeStateSource`] for [`PrSnapshot::is_draft`]'s
    /// reason: it rides the SAME `gh pr view` the watcher already makes every poll, so observing a
    /// conflict costs no extra round trip, and the console's merge path keeps its own seam.
    ///
    /// Empty is the direction that acts on NOTHING: the conflict route-back fires only on a
    /// positively-recognised [`MERGE_STATE_DIRTY`], so a missing field or a mid-computation
    /// `UNKNOWN` must not move a ticket. It is a `String` rather than a closed enum for
    /// [`MergeStateResult`]'s reason — GitHub's vocabulary here is open and has grown before.
    pub merge_state: String,
}

impl PrSnapshot {
    /// The auto-merge gate's draft read (STUDIO-881): refuse unless GitHub POSITIVELY said this is
    /// NOT a draft. An unstated answer (`None`) blocks the merge, because a merge must never happen
    /// on a guess and the cost of waiting is a stalled merge rather than a wrong one.
    pub fn draft_blocks_merge(&self) -> bool {
        self.is_draft != Some(false)
    }

    /// The summon's draft read (STUDIO-962): act only on a POSITIVELY observed draft. An unstated
    /// answer (`None`) is not a draft here, because acting means posting a token-bearing comment
    /// that reopens the author's run and tells them to publish a pull request that may already be
    /// ready — up to three times, then a human escalation. The safe direction is the reverse of the
    /// merge gate's, which is why the two are separate methods.
    pub fn draft_observed(&self) -> bool {
        self.is_draft == Some(true)
    }

    /// The poke's state-clearing read (STUDIO-962): forget what is known about a draft only when
    /// GitHub POSITIVELY said this is NOT one. An unstated answer (`None`) is deliberately not a
    /// publication: the draft bookkeeping may already have escalated, and dropping it would restart
    /// the poke cycle at the same head — a fresh "poke 1 of at most 3" on a pull request a human was
    /// just asked to take over. The unstated direction is the same one [`Self::draft_observed`]
    /// refuses, applied to the other decision this feature makes.
    pub fn draft_published(&self) -> bool {
        self.is_draft == Some(false)
    }
}

/// Both GitHub PR payloads expose labels as objects with a `name`.
pub(crate) fn pr_hold_label(pr: &serde_json::Value) -> bool {
    pr.get("labels")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|labels| {
            labels.iter().any(|label| {
                label
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|name| name.eq_ignore_ascii_case("rhapsody:hold"))
            })
        })
}

/// The outcome of a [`PrStateSource`] query, which is three-valued for a reason each case earns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrLookup {
    /// GitHub answered, and the head repository is one this daemon may act on.
    Found(PrSnapshot),
    /// GitHub cannot resolve the pull request or its repository (a 404: deleted, transferred, or
    /// never there), so there is nothing left to observe — distinct from [`PrStatus::Closed`],
    /// which is a pull request that still exists and still has a head.
    Gone,
    /// The pull request exists but its head repository is neither the base nor allowlisted. A
    /// deliberate non-answer: see [`PrStateSource`].
    Untrusted,
}

/// The fallible result of a [`PrStateSource`] query. An `Err` is a lookup that could not be MADE —
/// kept distinct from every [`PrLookup`] variant because those are answers and this is not, and
/// because a caller must not retire a watched pull request on a network blip.
pub type PrStateResult = Result<PrLookup, Box<dyn std::error::Error + Send + Sync>>;

/// The head repositories a pull request may come from besides the base repository itself, as
/// lower-cased `owner/repo` slugs.
///
/// Empty by default and empty is the safe value: with no allowlist the only trusted head is the
/// base repository's own owner, which is [`OpenPrSource`]'s and [`PrBranchSource`]'s existing rule.
/// The set is passed per call rather than held on [`GH`] because the source is one shared object
/// while the trust boundary belongs to the caller's configuration (design record §15-a: a PR
/// coordinate is trusted because of where it came from, never because of what it says about
/// itself).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeadAllowlist {
    slugs: HashSet<String>,
}

impl HeadAllowlist {
    /// The base repository and nothing else — the default trust boundary.
    pub fn none() -> HeadAllowlist {
        HeadAllowlist::default()
    }

    /// An allowlist over `owner/repo` slugs, folded to lower case so the comparison can be too.
    pub fn from_slugs<I, S>(slugs: I) -> HeadAllowlist
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        HeadAllowlist {
            slugs: slugs
                .into_iter()
                .map(|s| s.as_ref().trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
        }
    }

    /// Whether `slug` (an `owner/repo`) is explicitly allowed.
    pub fn allows(&self, slug: &str) -> bool {
        !self.slugs.is_empty() && self.slugs.contains(&slug.trim().to_ascii_lowercase())
    }
}

/// Resolves the head SHA and merge state of a pull request named by NUMBER (STUDIO-710; design
/// record `~/.rhapsody/docs/STUDIO-703-ticketless-pr-review.md`, §14.2 and §14.4 slice 1).
///
/// **No Go counterpart** — Rhapsody Teams' ticketless PR review is a Rhapsody addition end to end,
/// and this is its foundation. The two existing number/branch helpers answer neither question the
/// review watcher asks: [`OpenPrSource::open_pr_for_branch`] returns a URL keyed by BRANCH, and
/// [`PrBranchSource::head_branch_for_pr`] returns a branch NAME keyed by number. `headRefOid`
/// appears nowhere. Re-review is triggered by the head ADVANCING past the SHA that was last
/// reviewed, and a merged or closed pull request must be dropped from the watch set, so the
/// watcher needs exactly `headRefOid` + `state` + `mergedAt`, per PR number, and — since
/// STUDIO-961 — `mergeStateStatus`, so a conflict is observed on the same poll the watcher already
/// makes rather than through a second seam.
///
/// **A head repository that is not the base's, and not allowlisted, is refused** — the security
/// property the whole subsystem rests on (§14.1 F-SEC). What a later slice does with the answer is
/// check out the head SHA and run an agent over its diff, so resolving a stranger's fork here
/// would be arbitrary code execution driven by a pull request anyone can open against a public
/// repository. The guard therefore lives inside the primitive, where it cannot be forgotten by a
/// caller, and it fails closed: a head that cannot be SHOWN to be trusted (a deleted fork's `null`,
/// an absent field) is [`PrLookup::Untrusted`] just like a stranger's.
///
/// The base side of that comparison is the OWNER the caller asked about, for the reason
/// [`OpenPrSource::open_pr_for_branch`] gives at length: an owner match keeps a same-account fork
/// inside the trust boundary and survives a repository rename, which a whole-slug match would not.
/// The allowlist, being explicit operator configuration, is matched on the full slug instead.
///
/// Object-safe (a later slice holds it as `dyn PrStateSource` on its off-loop task), so it is
/// declared via `async_trait`. Kept out of the other two traits for the reason they are kept apart:
/// each answers one question, and a caller that needs two asks twice.
#[async_trait]
pub trait PrStateSource: Send + Sync {
    /// Required CI at an exact head. Sources without check access return no observation.
    async fn review_ci(
        &self,
        _pr: &crate::prstate::PrCoord,
        _head: &str,
        _previous: Option<&crate::reviewci::CiSnapshot>,
    ) -> Result<Option<crate::reviewci::CiSnapshot>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(None)
    }
    async fn rerun_ci(
        &self,
        _pr: &crate::prstate::PrCoord,
        _ci: &crate::reviewci::CiSnapshot,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err("CI rerun is unavailable".into())
    }
    async fn pr_state(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        allow: &HeadAllowlist,
    ) -> PrStateResult;

    /// The same lookup, but REQUIRED to ask GitHub afresh rather than answer from a conditional
    /// cache (STUDIO-974).
    ///
    /// The watcher's per-observation pre-dispatch re-read (STUDIO-953) exists because acting on a
    /// head observed earlier in the tick is the failure it was written for, so it must not be
    /// served from an `If-None-Match` store that says "unchanged" about a head an author may have
    /// just pushed past. A source that does no caching (the `gh`-subprocess [`GH`]) cannot satisfy
    /// this differently from [`pr_state`](Self::pr_state), so the default simply delegates; the
    /// conditional REST source overrides it to send no `If-None-Match`.
    async fn pr_state_unconditional(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        allow: &HeadAllowlist,
    ) -> PrStateResult {
        self.pr_state(owner, repo, number, allow).await
    }
}

/// The `gh` failure messages that mean "this pull request is not there", as opposed to "the lookup
/// failed". `gh pr view` goes through GraphQL, which answers a missing PR and a missing repository
/// with two different `Could not resolve to …` messages; a caller injecting a REST runner sees
/// `HTTP 404` instead.
///
/// Matching on message text is not lovely, and it is what [`RunFn`] permits: the seam returns an
/// opaque error and keeps neither the exit status nor the stderr stream separately. The classifier
/// is therefore deliberately NARROW and fails closed — anything it does not recognise stays an
/// error. [`PrLookup::Gone`] is a caller's instruction to stop watching a pull request forever, so
/// a mis-classified rate limit or expired token would silently retire a live review, while a
/// mis-classified 404 only costs one more poll on the next tick.
///
/// One ambiguity it cannot resolve, named rather than hidden: GitHub answers a repository the
/// caller may not SEE with the same not-found as one that does not exist, so a token that loses
/// access to a repository reads as [`PrLookup::Gone`] for every pull request in it. That is the
/// right default — the alternative is erroring forever over a repository that really was deleted —
/// but it is why a caller should say out loud which pull request it retired and why.
fn is_gone_message(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    e.contains("could not resolve to a pullrequest")
        || e.contains("could not resolve to a repository")
        || e.contains("http 404")
}

#[async_trait]
impl PrStateSource for GH {
    async fn review_ci(
        &self,
        pr: &crate::prstate::PrCoord,
        head: &str,
        previous: Option<&crate::reviewci::CiSnapshot>,
    ) -> Result<Option<crate::reviewci::CiSnapshot>, Box<dyn std::error::Error + Send + Sync>> {
        // Variables keep repository/check text out of GraphQL source. A truncated inventory is
        // unknown, never permission to act on a subset of the routing gate.
        let query = r#"query($owner:String!,$repo:String!,$number:Int!) {
          repository(owner:$owner,name:$repo) { pullRequest(number:$number) {
            headRefOid state commits(last:1) { nodes { commit { oid statusCheckRollup {
              contexts(first:100) { pageInfo { hasNextPage } nodes {
                __typename
                ... on CheckRun {
                  id name status conclusion startedAt detailsUrl isRequired(pullRequestNumber:$number)
                  annotations(first:100) { pageInfo { hasNextPage } nodes { path annotationLevel } }
                  checkSuite { app { slug } workflowRun { workflow { name } } }
                }
                ... on StatusContext {
                  id context state createdAt targetUrl isRequired(pullRequestNumber:$number)
                }
              } }
            } } } }
          } }
        }"#;
        let bytes = self
            .run_off_task(vec![
                "api".into(),
                "graphql".into(),
                "-f".into(),
                format!("query={query}"),
                "-f".into(),
                format!("owner={}", pr.owner),
                "-f".into(),
                format!("repo={}", pr.repo),
                "-F".into(),
                format!("number={}", pr.number),
            ])
            .await?;
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        if value.get("errors").is_some() {
            return Err("CI GraphQL read returned errors".into());
        }
        let Some(mut ci) = crate::reviewci::parse_snapshot(&value, head) else {
            return Ok(None);
        };
        if ci.failed.is_empty() {
            return Ok(Some(ci));
        }
        // The check conclusion is refreshed every tick, but immutable attempt logs/diff evidence
        // cost only once per head + failed-attempt set. A new attempt has new check-run IDs.
        if let Some(old) = previous
            && old.head == ci.head
            && old.all_checks == ci.all_checks
            && old
                .failed
                .iter()
                .map(|c| &c.id)
                .eq(ci.failed.iter().map(|c| &c.id))
        {
            ci.failed = old.failed.clone();
            ci.unrelated = old.unrelated;
        } else {
            // Cheap excerpts only: at most four job logs, twenty failure lines per job. Check names
            // and links still survive an unavailable log or a non-Actions CI provider.
            for failure in ci.failed.iter_mut().take(4) {
                if let Some((_, job)) = crate::reviewci::action_job(&failure.url) {
                    let slug = format!("{}/{}", pr.owner, pr.repo);
                    match self
                        .run_off_task(vec![
                            "run".into(),
                            "view".into(),
                            "--repo".into(),
                            slug,
                            "--job".into(),
                            job.into(),
                            "--log-failed".into(),
                        ])
                        .await
                    {
                        Ok(log) => {
                            failure.tests =
                                crate::reviewci::test_lines(&String::from_utf8_lossy(&log));
                            let paths = crate::reviewci::test_paths(&failure.tests);
                            if paths.len() == failure.tests.len() {
                                failure.paths.extend(paths);
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%pr, %error, check = %failure.name, "CI route-back: job log unavailable")
                        }
                    }
                }
            }
            if ci.failed.iter().all(|c| !c.paths.is_empty()) {
                match self
                    .review_surface(&pr.owner, &pr.repo, pr.number, head)
                    .await
                {
                    Ok(Some(surface)) => {
                        ci.unrelated = ci
                            .failed
                            .iter()
                            .all(|c| c.paths.iter().all(|p| !surface.files.contains(p)))
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(%pr, %error, "CI route-back: diff unavailable; not inferring an unrelated failure")
                    }
                }
            }
        }
        if ci.unrelated {
            let runs: std::collections::BTreeSet<_> = ci
                .failed
                .iter()
                .filter_map(|c| crate::reviewci::action_job(&c.url).map(|(run, _)| run.to_string()))
                .collect();
            for run in runs {
                let bytes = self
                    .run_off_task(vec![
                        "api".into(),
                        format!("repos/{}/{}/actions/runs/{run}", pr.owner, pr.repo),
                    ])
                    .await?;
                let run: serde_json::Value = serde_json::from_slice(&bytes)?;
                if run["head_sha"].as_str() != Some(head) {
                    return Ok(None);
                }
                match run["status"].as_str() {
                    Some("completed") => {}
                    Some("queued" | "in_progress" | "waiting" | "pending" | "requested") => {
                        ci.rerun_pending = true
                    }
                    _ => return Err("CI workflow run has an unknown status".into()),
                }
            }
        }
        Ok(Some(ci))
    }

    async fn rerun_ci(
        &self,
        pr: &crate::prstate::PrCoord,
        ci: &crate::reviewci::CiSnapshot,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // Recheck the head before spending the once-per-head rerun. Never rerun unrelated history.
        let bytes = self
            .run_off_task(vec![
                "pr".into(),
                "view".into(),
                pr.number.to_string(),
                "--repo".into(),
                format!("{}/{}", pr.owner, pr.repo),
                "--json".into(),
                "headRefOid,state".into(),
            ])
            .await?;
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        if value["headRefOid"].as_str() != Some(&ci.head) || value["state"] != "OPEN" {
            return Ok(());
        }
        let mut runs = std::collections::BTreeSet::new();
        for failure in &ci.failed {
            if let Some((run, _)) = crate::reviewci::action_job(&failure.url) {
                runs.insert(run);
            }
        }
        for run in runs {
            self.run_off_task(vec![
                "run".into(),
                "rerun".into(),
                run.into(),
                "--repo".into(),
                format!("{}/{}", pr.owner, pr.repo),
                "--failed".into(),
            ])
            .await?;
        }
        Ok(())
    }
    /// One bounded `gh pr view <number> --repo <owner>/<repo> --json
    /// headRefOid,state,isDraft,mergedAt,headRepository,headRepositoryOwner,mergeStateStatus`.
    ///
    /// An empty owner or repo, or a non-positive number, is not an error and not a query: nothing
    /// can ever be observed at a coordinate like that, so it answers [`PrLookup::Gone`] — the same
    /// "there is nothing here to watch" a deleted pull request gets — without spawning `gh`. An
    /// error would be worse, because a caller retries an error and this cannot improve.
    ///
    /// `headRefOid` and `state` have no safe default and a missing or unrecognised one is an error:
    /// an empty head SHA compares unequal to every SHA, which would make the watcher re-review the
    /// same pull request on every tick forever. `mergedAt` does have a safe default — `state`
    /// already carries the decision — so an unparseable timestamp degrades to `None`. So does
    /// `mergeStateStatus`, which degrades to empty: the conflict route-back acts only on a
    /// positively-recognised value (STUDIO-961).
    async fn pr_state(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        allow: &HeadAllowlist,
    ) -> PrStateResult {
        if owner.is_empty() || repo.is_empty() || number <= 0 {
            return Ok(PrLookup::Gone);
        }
        let slug = format!("{owner}/{repo}");
        let num = number.to_string();
        let args = [
            "pr",
            "view",
            num.as_str(),
            "--repo",
            slug.as_str(),
            "--json",
            "headRefOid,state,isDraft,mergedAt,headRepository,headRepositoryOwner,mergeStateStatus,labels",
        ];
        let body = match self.run_off_task(args.map(String::from).into()).await {
            Ok(b) => b,
            Err(e) => {
                let msg = e.to_string();
                if is_gone_message(&msg) {
                    return Ok(PrLookup::Gone);
                }
                return Err(format!("gh pr view {num} --repo {slug}: {msg}").into());
            }
        };
        let pr: serde_json::Value = serde_json::from_slice(&body).map_err(
            |e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("decode gh pr view {num} --repo {slug}: {e}").into()
            },
        )?;

        // The trust guard first: an untrusted head is a non-answer, so nothing else about the pull
        // request is worth parsing or reporting.
        let head_owner = pr
            .get("headRepositoryOwner")
            .and_then(|o| o.get("login"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let head_name = pr
            .get("headRepository")
            .and_then(|r| r.get("name"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        // `nameWithOwner` is what `gh` returns; the pair is the fallback for a caller that asked
        // for fewer fields, and an empty owner leaves the slug empty rather than a bare `/repo`.
        let head_repo = pr
            .get("headRepository")
            .and_then(|r| r.get("nameWithOwner"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if head_owner.is_empty() || head_name.is_empty() {
                    String::new()
                } else {
                    format!("{head_owner}/{head_name}")
                }
            });
        let trusted = (!head_owner.is_empty() && head_owner.eq_ignore_ascii_case(owner))
            || (!head_repo.is_empty() && allow.allows(&head_repo));
        if !trusted {
            return Ok(PrLookup::Untrusted);
        }

        let head_sha = pr
            .get("headRefOid")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| -> Box<dyn std::error::Error + Send + Sync> {
                format!("gh pr view {num} --repo {slug}: no headRefOid in the answer").into()
            })?
            .to_string();
        let raw_state = pr
            .get("state")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let status = match raw_state.to_ascii_uppercase().as_str() {
            "OPEN" => PrStatus::Open,
            "MERGED" => PrStatus::Merged,
            "CLOSED" => PrStatus::Closed,
            other => {
                return Err(format!(
                    "gh pr view {num} --repo {slug}: unrecognised state {other:?}"
                )
                .into());
            }
        };
        // `None` when the field is absent or is not a boolean: see [`PrSnapshot::is_draft`]. An
        // error here would be worse than an unstated answer, because it would take the watcher's
        // head observation down with it for a field only two gates read, and each of those reads it
        // in its own safe direction.
        let is_draft = pr.get("isDraft").and_then(serde_json::Value::as_bool);
        let merged_at = pr
            .get("mergedAt")
            .and_then(serde_json::Value::as_str)
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc));
        // The conflict observation (STUDIO-961). Upper-cased and trimmed to match
        // [`MergeStateSource::merge_state`]'s spelling; absent or non-string is EMPTY, which is
        // the direction that acts on nothing.
        let merge_state = pr
            .get("mergeStateStatus")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_ascii_uppercase();
        Ok(PrLookup::Found(PrSnapshot {
            head_sha,
            held: pr_hold_label(&pr),
            status,
            is_draft,
            merged_at,
            head_repo,
            merge_state,
        }))
    }
}

/// The fallible result of a [`ReviewDeltaSource`] read. Opaque like [`SummonResult`]: every caller
/// treats a failure the same way — the round degrades to a full review — so the cause is only
/// worth a log line.
pub type DeltaResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// How many findings comments one delta round is handed, and how much the WHOLE list may weigh
/// (STUDIO-959).
///
/// The round is told what was already found so it does not re-derive it; it is NOT handed the whole
/// comment history of a long-lived pull request, which would grow without bound and crowd the
/// change being reviewed out of the prompt.
///
/// The cap is a budget on the LIST, not on each comment (jimmy's round-4 blocker). Bounding each
/// comment to a fixed size silently deleted the TAIL of every long comment, and a review comment
/// puts its verdict and reasoning first and its smaller findings LAST — so a per-comment head-clip
/// systematically dropped exactly the findings the round was told to confirm, on the majority of
/// this repository's real review comments (54–67% of the text at a 2,000-char cap). Instead the
/// newest comments are taken WHOLE, in order, until the total budget is spent; fewer complete
/// comments beats twenty half-comments. At most one comment — the newest, when it alone exceeds the
/// budget — is ever clipped, and [`PriorFindings::clipped`] says so out loud.
pub const MAX_DELTA_FINDINGS: usize = 20;
/// The total characters the findings list may weigh, `MAX_DELTA_FINDINGS * 2,000`: the same ceiling
/// the per-comment cap used to imply, now spent on whole bodies instead of on twenty fragments.
pub const MAX_DELTA_FINDINGS_CHARS: usize = 40_000;

/// The `per_page` a delta round's comment reads ask for, paired with `--paginate --slurp`.
///
/// The endpoint that carries a review thread, `GET /repos/{o}/{r}/issues/{n}/comments`, answers in
/// ASCENDING id order and has NO `sort`/`direction` parameter at all — `direction=desc`,
/// `direction=asc` and no parameter return the identical first page — so asking it for the newest
/// comments by query is silently impossible (STUDIO-959, alice's round-2 blocker). It honours only
/// `per_page`/`page`, which is why the round pages the whole thread and selects the newest in code,
/// the same shape [`SummonSource::summons_since`] uses. The cap the round actually reads stays
/// [`MAX_DELTA_FINDINGS`]; this is only the page size.
pub const DELTA_FINDINGS_PAGE: usize = 100;

/// The two reads a DELTA review round needs from GitHub (STUDIO-959): whether the commit the
/// reviewer last read is an ancestor of the head, and the findings comments already on the pull
/// request.
///
/// Kept out of [`PrStateSource`] deliberately — that trait answers "where does this pull request
/// stand", a question the watcher asks every tick about every watched pull request, while these are
/// asked once per delta round, by the run that is about to be dispatched. Folding them together
/// would spend two extra `gh` calls per pull request per tick on an answer nobody is waiting for.
///
/// Object-safe (the worker holds it as `Option<Arc<dyn ReviewDeltaSource>>`), so it is declared via
/// `async_trait`. A failure on EITHER method is the caller's cue to fall back to a full review: the
/// cost of re-reading a small change is far below the cost of a delta taken across a rebase or of a
/// reviewer asked to confirm findings the host could not retrieve.
#[async_trait]
pub trait ReviewDeltaSource: Send + Sync {
    /// Whether `base` is an ancestor of `head` — `gh api repos/<o>/<r>/compare/<base>...<head>`.
    ///
    /// `false` for a rebase or force-push (the compare is `diverged` or `behind`) and for the
    /// empty-input short-circuit in the `gh` implementation, which never attempts a lookup; an
    /// error is reserved for a lookup that could not be made — including a base commit GitHub no
    /// longer holds, which is a 404 from `gh api` and so ERRORS rather than returning `false`.
    /// Both reach a full review on the caller's side, but with different recorded reasons
    /// ([`crate::reviewprompt::FullReviewReason::Rebase`] vs `Unavailable`) and only the error
    /// warns; the doc must not describe a `false` the code never returns (STUDIO-963).
    async fn is_ancestor(
        &self,
        owner: &str,
        repo: &str,
        base: &str,
        head: &str,
    ) -> DeltaResult<bool>;

    /// The findings comments already on the pull request, oldest first, whole bodies taken until
    /// [`MAX_DELTA_FINDINGS_CHARS`] or [`MAX_DELTA_FINDINGS`] is spent.
    ///
    /// BOTH issue comments and inline review comments are read, because a reviewer may have used
    /// either. No author filter is applied: reviewers post under the daemon's own `gh` identity, so
    /// attributing a comment to a Teams teammate is not possible from GitHub. The delta round is
    /// therefore handed the pull request's findings — a superset of its own, including the daemon's
    /// own completion comments — and told which commit it last read.
    async fn prior_findings(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
    ) -> DeltaResult<PriorFindings>;
}

/// The findings a delta round is handed, and whether the newest had to be cut (STUDIO-959).
///
/// A struct rather than a bare `Vec<String>` because the round has to be told when it is holding a
/// fragment: a comment presented as whole while it is not would have the round confirm a list it
/// only half has — the exact failure the delta path exists to prevent. Only the newest comment can
/// be clipped (it alone may exceed the list budget), so one flag for the list is exact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriorFindings {
    /// The comment bodies, oldest first.
    pub bodies: Vec<String>,
    /// True when the newest comment exceeded [`MAX_DELTA_FINDINGS_CHARS`] on its own and only its
    /// start is in [`Self::bodies`], marked with a trailing `…`.
    pub clipped: bool,
}

impl PriorFindings {
    /// An empty list — no comments on the pull request, or none worth handing over.
    fn none() -> Self {
        PriorFindings {
            bodies: Vec::new(),
            clipped: false,
        }
    }
}

/// The head of `body`, bounded to `budget` characters and marked with an ellipsis, never splitting
/// a UTF-8 character (the `chars()` walk, not a byte slice).
fn clip_finding(body: &str, budget: usize) -> String {
    let head: String = body.chars().take(budget).collect();
    format!("{head}…")
}

#[async_trait]
impl ReviewDeltaSource for GH {
    /// One bounded `gh api repos/<o>/<r>/compare/<base>...<head>`.
    ///
    /// GitHub's `status` answers the ancestor question directly: `ahead` means head is strictly
    /// ahead of base (base is an ancestor), `identical` means the same commit, `behind` means the
    /// reverse, and `diverged` means neither is an ancestor — a force-push or a rebase. Anything
    /// else, including a body with no `status`, is an error rather than a `false`: an ancestor
    /// question that was not answered must not be read as "rebased", because that would send every
    /// round full on a parse regression and nobody would see the delta path disappear.
    async fn is_ancestor(
        &self,
        owner: &str,
        repo: &str,
        base: &str,
        head: &str,
    ) -> DeltaResult<bool> {
        if owner.is_empty() || repo.is_empty() || base.is_empty() || head.is_empty() {
            return Ok(false);
        }
        let path = format!("repos/{owner}/{repo}/compare/{base}...{head}");
        let body = self.run_off_task(vec!["api".into(), path.clone()]).await?;
        let v: serde_json::Value = serde_json::from_slice(&body).map_err(
            |e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("decode gh api {path}: {e}").into()
            },
        )?;
        match v.get("status").and_then(serde_json::Value::as_str) {
            Some("ahead" | "identical") => Ok(true),
            Some("behind" | "diverged") => Ok(false),
            other => Err(format!("gh api {path}: unrecognised compare status {other:?}").into()),
        }
    }

    /// Two `gh api --paginate --slurp` reads (issue comments + inline review comments), merged and
    /// then reduced to the newest comments that fit [`MAX_DELTA_FINDINGS_CHARS`] whole.
    ///
    /// A failure on either endpoint is an error, not a partial list: the caller degrades to a full
    /// review, which is the safe direction. Silently handing a round half its findings would be
    /// exactly the "verify a list you do not have" failure the delta round exists to avoid.
    async fn prior_findings(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
    ) -> DeltaResult<PriorFindings> {
        if owner.is_empty() || repo.is_empty() || number <= 0 {
            return Ok(PriorFindings::none());
        }
        // `(created_at, body)`, merged across the two endpoints rather than concatenated: taking the
        // newest overall must not mean "whichever endpoint was read first wins". `created_at` is
        // RFC3339 (`Z`), so a lexicographic sort is chronological; a comment with no timestamp sorts
        // oldest and is therefore the FIRST thing dropped when the cap binds (every real GitHub
        // comment carries `created_at`, so this is a degenerate-input note, not a live case).
        let mut found: Vec<(String, String)> = Vec::new();
        // Per-PULL-REQUEST paths, not the repository-wide `repos/{o}/{r}/issues/comments` lists
        // (STUDIO-959, alice's round-1 blocker): the repo-wide form returns every pull request's
        // comments, so a delta round would be handed some other review's findings. The number is
        // the path segment here, which is why it is not merely a positivity guard above.
        //
        // `--paginate --slurp`, and NO `sort`/`direction`: the per-issue endpoint does not accept
        // them and answers ascending whatever they say, so the newest comments have to be selected
        // here rather than asked for (alice's round-2 blocker). `--slurp` wraps the pages as
        // `[[page1…],[page2…]]`, even for one page.
        for endpoint in ["issues", "pulls"] {
            let path = format!(
                "repos/{owner}/{repo}/{endpoint}/{number}/comments?per_page={DELTA_FINDINGS_PAGE}"
            );
            let body = self
                .run_off_task(vec![
                    "api".into(),
                    "--paginate".into(),
                    "--slurp".into(),
                    path.clone(),
                ])
                .await?;
            let pages: Vec<Vec<serde_json::Value>> = serde_json::from_slice(&body).map_err(
                |e| -> Box<dyn std::error::Error + Send + Sync> {
                    format!("decode gh api {path}: {e}").into()
                },
            )?;
            for page in &pages {
                for c in page {
                    if let Some(raw) = c.get("body").and_then(serde_json::Value::as_str)
                        && !raw.trim().is_empty()
                    {
                        let at = c
                            .get("created_at")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        found.push((at, raw.trim().to_string()));
                    }
                }
            }
        }
        // Newest first, so the budget below is spent from the most recent comment backwards.
        found.sort_by(|a, b| b.0.cmp(&a.0));
        // Walk newest-first taking WHOLE bodies until the list budget is spent, then stop. Skipping a
        // comment that does not fit to reach an older one that would would leave a gap in the
        // conversation, so the walk ends at the first non-fitting body. The ONE exception is the
        // newest body when it alone exceeds the whole budget: dropping it would hand the round no
        // findings at all, so it is clipped and `clipped` says so.
        let mut bodies: Vec<String> = Vec::new();
        let mut spent = 0usize;
        let mut clipped = false;
        for (_at, body) in &found {
            if bodies.len() >= MAX_DELTA_FINDINGS {
                break;
            }
            let len = body.chars().count();
            if spent + len <= MAX_DELTA_FINDINGS_CHARS {
                bodies.push(body.clone());
                spent += len;
            } else if bodies.is_empty() {
                bodies.push(clip_finding(body, MAX_DELTA_FINDINGS_CHARS));
                clipped = true;
                break;
            } else {
                break;
            }
        }
        // Back to oldest-first: the round should read the conversation as it happened.
        bodies.reverse();
        Ok(PriorFindings { bodies, clipped })
    }
}

#[async_trait]
impl SummonSource for GH {
    /// Makes exactly two `gh api` calls (issues/comments + pulls/comments), matches the summon
    /// token, maps each matching comment to its PR number, and returns the maximum-time comment
    /// (with its body) per PR across both endpoints. Mirrors Go `GH.SummonsSince`.
    ///
    /// `--paginate --slurp` makes `gh` wrap all pages in a single outer array (`[[page1…],[page2…]]`,
    /// even for one page), so the body decodes as `[[comment…]…]` and every page is walked. Each
    /// summons is stamped at `updated_at` — the field the `since` listing filters on — so a token
    /// edited into an existing comment is timed at edit, not original creation; `created_at` is the
    /// fallback when `updated_at` is absent (never-edited comments have both equal).
    async fn summons_since(&self, owner: &str, repo: &str, since: DateTime<Utc>) -> SummonResult {
        let mut out: HashMap<i64, SummonHit> = HashMap::new();
        // An unbuildable token/number pattern (impossible) matches nothing.
        let (Some(re), Some(num_re)) = (self.re.as_ref(), NUM_RE.as_ref()) else {
            return Ok(out);
        };
        let since_str = since.to_rfc3339_opts(SecondsFormat::Secs, true);
        let endpoints = [
            format!("repos/{owner}/{repo}/issues/comments?since={since_str}&per_page=100"),
            format!("repos/{owner}/{repo}/pulls/comments?since={since_str}&per_page=100"),
        ];
        for ep in &endpoints {
            let body = self
                .run_off_task(vec![
                    "api".to_string(),
                    "--paginate".to_string(),
                    "--slurp".to_string(),
                    ep.clone(),
                ])
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                    format!("gh api {ep}: {e}").into()
                })?;
            // `--slurp` wraps all pages into `[[page1…],[page2…]]`, even for a single page.
            let pages: Vec<Vec<serde_json::Value>> = serde_json::from_slice(&body).map_err(
                |e| -> Box<dyn std::error::Error + Send + Sync> {
                    format!("decode {ep}: {e}").into()
                },
            )?;
            for page in &pages {
                for c in page {
                    let str_field =
                        |k: &str| c.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let body_s = str_field("body");
                    if !re.is_match(&body_s) {
                        continue;
                    }
                    // issue-comments carry `issue_url`; review-comments carry `pull_request_url`.
                    let issue_url = str_field("issue_url");
                    let url = if issue_url.is_empty() {
                        str_field("pull_request_url")
                    } else {
                        issue_url
                    };
                    let Some(n) = num_re
                        .captures(&url)
                        .and_then(|caps| caps.get(1))
                        .and_then(|m| m.as_str().parse::<i64>().ok())
                    else {
                        continue;
                    };
                    // Stamp at updated_at (edit time; the `since` filter's field), else created_at.
                    let updated = str_field("updated_at");
                    let ts = if updated.is_empty() {
                        str_field("created_at")
                    } else {
                        updated
                    };
                    let Ok(parsed) = DateTime::parse_from_rfc3339(&ts) else {
                        continue;
                    };
                    let t = parsed.with_timezone(&Utc);
                    // Keep the max-time comment per PR; ties keep the first seen (Go `t.After`).
                    match out.get(&n) {
                        Some(cur) if t <= cur.at => {}
                        _ => {
                            out.insert(
                                n,
                                SummonHit {
                                    at: t,
                                    body: body_s,
                                },
                            );
                        }
                    }
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn strict_github_call_is_refused_before_exec_and_notifies_owner() {
        let orchestrator = crate::Orchestrator::new("WORKFLOW.md");
        let policy = orchestrator.github_credentials.clone();
        policy.update(Some(rhapsody_config::github::Github {
            strict: true,
            ..Default::default()
        }));
        let gh = GH::scoped(
            policy,
            "",
            Some(Box::new(|_| panic!("must not execute gh"))),
        );
        let error = gh
            .run_off_task(vec![
                "pr".into(),
                "view".into(),
                "1".into(),
                "--repo".into(),
                "fake-unconfigured/example".into(),
            ])
            .await
            .unwrap_err();
        assert!(error.to_string().contains("fake-unconfigured"));
        assert!(
            orchestrator
                .notifications
                .pending()
                .iter()
                .any(|notice| notice.body.contains("fake-unconfigured"))
        );
    }
    #[test]
    fn review_surface_requires_a_complete_inventory_and_includes_rename_sources() {
        let pr = serde_json::json!({"changed_files": 1, "labels": [{"name": "design"}]});
        let diff = serde_json::json!({"files": [{"filename": "web/auth.ts", "status": "renamed", "previous_filename": "server/auth.ts"}]});
        let surface = super::review_surface_from_json(&pr, &diff).unwrap();
        assert_eq!(surface.files, ["web/auth.ts", "server/auth.ts"]);
        assert_eq!(surface.labels, ["design"]);
        assert!(
            super::review_surface_from_json(
                &serde_json::json!({"changed_files": 2, "labels": []}),
                &diff
            )
            .is_none()
        );
        assert!(
            super::review_surface_from_json(
                &pr,
                &serde_json::json!({"files": [{"filename": "web/auth.ts", "status": "renamed"}]})
            )
            .is_none()
        );
        let capped = serde_json::json!({"files": vec![serde_json::json!({"filename": "web/x", "status": "modified"}); super::MAX_COMPARE_FILES]});
        assert!(
            super::review_surface_from_json(
                &serde_json::json!({"changed_files": super::MAX_COMPARE_FILES, "labels": []}),
                &capped
            )
            .is_none()
        );
    }
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use chrono::TimeZone;

    use super::*;

    /// `time.Date(y, mo, d, h, mi, s, 0, UTC)` — a UTC instant for assertions.
    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, s).unwrap()
    }

    #[tokio::test]
    async fn review_surface_pins_both_compare_commits_and_refuses_a_moved_head() {
        let src = GH::new(
            "@symphony",
            Some(Box::new(|args| {
                match args[1] {
                "repos/o/r/pulls/12" => Ok(br#"{"head":{"sha":"head-a"},"base":{"sha":"base-a"},"changed_files":1,"labels":[]}"#.to_vec()),
                "repos/o/r/compare/base-a...head-a" => Ok(br#"{"files":[{"filename":"web/view.tsx","status":"modified"}]}"#.to_vec()),
                other => panic!("unexpected endpoint {other}"),
            }
            })),
        );
        assert_eq!(
            src.review_surface("o", "r", 12, "head-a")
                .await
                .unwrap()
                .unwrap()
                .files,
            ["web/view.tsx"]
        );
        assert!(
            src.review_surface("o", "r", 12, "older-head")
                .await
                .unwrap()
                .is_none()
        );
    }

    // Mirrors Go `ghsummons.TestParseRepo`: ssh + https forms parse, a dotted repo name is kept
    // whole (the optional `.git` suffix must not greedily strip `.repo`), and a non-GitHub host or a
    // non-URL yields `None`.
    #[test]
    fn parse_repo_forms() {
        let cases = [
            (
                "git@github.com:example/example-core.git",
                Some(("example", "example-core")),
            ),
            ("https://github.com/o/r.git", Some(("o", "r"))),
            ("https://github.com/o/r", Some(("o", "r"))),
            // A dotted repo name must be accepted whole (Go FIX 4).
            ("https://github.com/o/my.repo", Some(("o", "my.repo"))),
            ("https://gitlab.com/o/r", None),
            ("not a url", None),
            // STUDIO-721: `github.com` must be the HOST, not a substring of one. Each of these
            // parses as `(attacker, evil)` under a bare-substring match.
            ("https://evilgithub.com/attacker/evil", None),
            ("https://evilgithub.com/attacker/evil.git", None),
            ("git@evilgithub.com:attacker/evil.git", None),
            // The PATH-segment forms (STUDIO-727). A remote configured like this vouches for the
            // real `github.com/attacker/evil` if the boundary only rejects what CONTINUES a host.
            ("https://evil.test/github.com/attacker/evil", None),
            ("https://evil.test/github.com/attacker/evil.git", None),
            ("https://evil.test//github.com/attacker/evil", None),
            ("https://evil.test/x/github.com/attacker/evil", None),
            ("https://evil.test/x@github.com/attacker/evil", None),
            // Real userinfo, which the same rule must keep admitting (`ssh://git@…` below too).
            ("https://user@github.com/o/r.git", Some(("o", "r"))),
            ("https://not-github.com/attacker/evil", None),
            ("https://sub.github.com/attacker/evil", None),
            ("ssh://git@github.com/o/r.git", Some(("o", "r"))),
            ("github.com/o/r", Some(("o", "r"))),
        ];
        for (input, want) in cases {
            let want = want.map(|(o, r)| (o.to_string(), r.to_string()));
            assert_eq!(parse_repo(input), want, "parse_repo({input:?})");
        }
    }

    /// A runner that answers by endpoint substring, counting invocations (the Go tests' `run`
    /// closure + `calls` counter). Unknown endpoints get an empty slurp `[[]]`.
    fn run_by_endpoint(
        issues: &'static str,
        pulls: &'static str,
        calls: Arc<AtomicUsize>,
    ) -> RunFn {
        Box::new(move |args| {
            calls.fetch_add(1, Ordering::SeqCst);
            for a in args {
                if a.contains("issues/comments") {
                    return Ok(issues.as_bytes().to_vec());
                }
                if a.contains("pulls/comments") {
                    return Ok(pulls.as_bytes().to_vec());
                }
            }
            Ok(b"[[]]".to_vec())
        })
    }

    // Mirrors Go `TestSummonsSinceMatchesAndPicksMax`: two endpoints (single slurped page each),
    // token-only matching, max-across-endpoints per PR.
    #[tokio::test]
    async fn summons_since_matches_and_picks_max() {
        // With `--slurp`, gh wraps even a single page as `[[…]]`.
        let issues = r#"[[
            {"body":"looks good","created_at":"2026-06-25T16:00:00Z","issue_url":"https://api.github.com/repos/o/r/issues/5335"},
            {"body":"@symphony fix CI","created_at":"2026-06-25T16:55:09Z","issue_url":"https://api.github.com/repos/o/r/issues/5335"},
            {"body":"@symphony do other","created_at":"2026-06-25T17:00:00Z","issue_url":"https://api.github.com/repos/o/r/issues/9999"}
        ]]"#;
        let pulls = r#"[[
            {"body":"@symphony also this line","created_at":"2026-06-25T16:58:00Z","pull_request_url":"https://api.github.com/repos/o/r/pulls/5335"}
        ]]"#;
        let calls = Arc::new(AtomicUsize::new(0));
        let src = GH::new(
            "@symphony",
            Some(run_by_endpoint(issues, pulls, calls.clone())),
        );
        let got = src
            .summons_since("o", "r", utc(2026, 6, 25, 15, 0, 0))
            .await
            .expect("summons_since");

        assert_eq!(calls.load(Ordering::SeqCst), 2, "issues + pulls");
        // max(16:55:09 issue, 16:58 inline)
        assert_eq!(
            got.get(&5335).map(|h| h.at),
            Some(utc(2026, 6, 25, 16, 58, 0))
        );
        assert_eq!(
            got.get(&9999).map(|h| h.at),
            Some(utc(2026, 6, 25, 17, 0, 0))
        );
    }

    // STUDIO-1017 (§7.9): the summons consumer grants NO manager authority from a comment. A
    // comment carrying a `rhapsody-manager` marker is ordinary text: without a summon token it wakes
    // nothing, and with a token it is an ordinary summons under today's rules — no manager
    // instructions, dismissals or authorization are minted, and the marker is carried as plain body
    // text. MUTATION: treat the manager marker itself as a summon and the marker-only assert reds.
    #[tokio::test]
    async fn a_manager_marker_grants_no_summons_of_its_own() {
        let issues = r#"[[
            {"body":"Manager decision: APPROVE.\n<!-- rhapsody-manager:iv-1:explanation -->","created_at":"2026-06-25T16:00:00Z","issue_url":"https://api.github.com/repos/o/r/issues/1"},
            {"body":"@symphony <!-- rhapsody-manager:iv-1:explanation -->","created_at":"2026-06-25T17:00:00Z","issue_url":"https://api.github.com/repos/o/r/issues/2"}
        ]]"#;
        let calls = Arc::new(AtomicUsize::new(0));
        let src = GH::new("@symphony", Some(run_by_endpoint(issues, "[[]]", calls)));
        let got = src
            .summons_since("o", "r", utc(2026, 6, 25, 15, 0, 0))
            .await
            .expect("summons_since");

        assert!(
            !got.contains_key(&1),
            "a manager marker without a summon token wakes nothing"
        );
        let hit = got
            .get(&2)
            .expect("a token-bearing comment is an ordinary summons, marker and all");
        assert!(
            hit.body.contains("rhapsody-manager"),
            "the manager marker is carried as plain body text: {:?}",
            hit.body
        );
        assert!(
            hit.body.contains("@symphony"),
            "the token is the ordinary one: {:?}",
            hit.body
        );
    }

    // STUDIO-603: the GitHub PR-comment path accepts EITHER brand spelling, whichever is
    // configured — proving `GH::new` wires `compile_summon_matcher`, so the two summon paths stay
    // identical (the Linear path has the mirror of this test).
    #[tokio::test]
    async fn summons_since_detects_either_brand_token() {
        let issues = r#"[[
            {"body":"@symphony fix CI","created_at":"2026-06-25T16:00:00Z","issue_url":"https://api.github.com/repos/o/r/issues/1"},
            {"body":"@rhapsody fix CI","created_at":"2026-06-25T17:00:00Z","issue_url":"https://api.github.com/repos/o/r/issues/2"}
        ]]"#;
        for configured in ["@symphony", "@rhapsody"] {
            let calls = Arc::new(AtomicUsize::new(0));
            let src = GH::new(
                configured,
                Some(run_by_endpoint(issues, "[[]]", calls.clone())),
            );
            let got = src
                .summons_since("o", "r", utc(2026, 6, 25, 15, 0, 0))
                .await
                .expect("summons_since");
            assert_eq!(
                got.get(&1).map(|h| h.at),
                Some(utc(2026, 6, 25, 16, 0, 0)),
                "configured {configured:?} must detect the @symphony spelling"
            );
            assert_eq!(
                got.get(&2).map(|h| h.at),
                Some(utc(2026, 6, 25, 17, 0, 0)),
                "configured {configured:?} must detect the @rhapsody spelling"
            );
        }
    }

    // Mirrors Go `TestSummonsSinceUsesUpdatedAt`: stamp at updated_at (edit time), fall back to
    // created_at when absent.
    #[tokio::test]
    async fn summons_since_uses_updated_at() {
        let issues = r#"[[
            {"body":"@symphony fix this","created_at":"2026-06-25T16:00:00Z","updated_at":"2026-06-25T16:59:00Z","issue_url":"https://api.github.com/repos/o/r/issues/10"},
            {"body":"@symphony also","created_at":"2026-06-25T16:30:00Z","issue_url":"https://api.github.com/repos/o/r/issues/11"}
        ]]"#;
        let calls = Arc::new(AtomicUsize::new(0));
        let src = GH::new("@symphony", Some(run_by_endpoint(issues, "[[]]", calls)));
        let got = src
            .summons_since("o", "r", utc(2026, 6, 25, 15, 0, 0))
            .await
            .expect("summons_since");
        assert_eq!(
            got.get(&10).map(|h| h.at),
            Some(utc(2026, 6, 25, 16, 59, 0)),
            "edited-in summon stamped at edit time"
        );
        assert_eq!(
            got.get(&11).map(|h| h.at),
            Some(utc(2026, 6, 25, 16, 30, 0)),
            "fallback to created_at when updated_at absent"
        );
    }

    // Mirrors Go `TestSummonsSinceTwoPageSlurp` (FIX 1): a two-page slurped response
    // (`[[page1],[page2]]`) is fully walked — a tokened comment on page 2 registers.
    #[tokio::test]
    async fn summons_since_two_page_slurp() {
        let issues = r#"[
            [
                {"body":"no token here","created_at":"2026-06-25T10:00:00Z","issue_url":"https://api.github.com/repos/o/r/issues/1"}
            ],
            [
                {"body":"@symphony page two comment","created_at":"2026-06-25T11:00:00Z","issue_url":"https://api.github.com/repos/o/r/issues/2"}
            ]
        ]"#;
        let calls = Arc::new(AtomicUsize::new(0));
        let src = GH::new("@symphony", Some(run_by_endpoint(issues, "[[]]", calls)));
        let got = src
            .summons_since("o", "r", utc(2026, 6, 25, 9, 0, 0))
            .await
            .expect("summons_since");
        assert!(!got.contains_key(&1), "PR 1 has no summon token");
        assert_eq!(
            got.get(&2).map(|h| h.at),
            Some(utc(2026, 6, 25, 11, 0, 0)),
            "page-2 comment must register"
        );
    }

    // Mirrors Go `TestSummonsSinceReturnsBody` (INF-448): each hit carries the newest matching
    // comment's BODY, paired with its time; the newest wins for both fields.
    #[tokio::test]
    async fn summons_since_returns_body() {
        let issues = r#"[[
            {"body":"@symphony old ask","created_at":"2026-06-03T13:00:00Z","issue_url":"https://api.github.com/repos/o/r/issues/42"},
            {"body":"@symphony fix the MTU","created_at":"2026-06-03T14:00:00Z","issue_url":"https://api.github.com/repos/o/r/issues/42"}
        ]]"#;
        let calls = Arc::new(AtomicUsize::new(0));
        let src = GH::new("@symphony", Some(run_by_endpoint(issues, "[[]]", calls)));
        let got = src
            .summons_since("o", "r", utc(1, 1, 1, 0, 0, 0))
            .await
            .expect("summons_since");
        let h = got.get(&42).expect("a hit for PR 42");
        assert_eq!(
            h.at,
            utc(2026, 6, 3, 14, 0, 0),
            "newest tokened comment's time"
        );
        assert_eq!(
            h.body, "@symphony fix the MTU",
            "newest tokened comment's body"
        );
    }

    // Mirrors Go `TestSummonsSinceRunError` (FIX 5): a runner error is propagated (not swallowed),
    // wrapping the underlying cause with the offending endpoint.
    #[tokio::test]
    async fn summons_since_run_error() {
        let run: RunFn = Box::new(|_args| Err("gh: command not found".into()));
        let src = GH::new("@symphony", Some(run));
        let err = src
            .summons_since("o", "r", utc(2026, 6, 25, 15, 0, 0))
            .await
            .expect_err("expected an error");
        let msg = err.to_string();
        assert!(
            msg.contains("issues/comments"),
            "error names the first endpoint: {msg}"
        );
        assert!(
            msg.contains("gh: command not found"),
            "error wraps the underlying cause: {msg}"
        );
    }

    // ── head_branch_for_pr (STUDIO-678, §0.13; no Go counterpart) ──────────────────────────────

    /// The happy path: one bounded `gh pr view`, and the head branch read out of it. The argv is
    /// asserted in full because it IS the contract with GitHub.
    #[tokio::test]
    async fn head_branch_for_pr_returns_the_head_branch() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_recording(
                r#"{"headRefName":"symphony/STUDIO-654","headRepositoryOwner":{"login":"o"}}"#,
                Arc::clone(&seen),
            )),
        );

        let got = src
            .head_branch_for_pr("o", "r", 230)
            .await
            .expect("head_branch_for_pr");

        assert_eq!(got.as_deref(), Some("symphony/STUDIO-654"));
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            vec!["pr view 230 --repo o/r --json headRefName,headRepositoryOwner".to_string()],
        );
    }

    /// A fork's pull request resolves to NOTHING. `gh pr view` will happily describe a stranger's
    /// PR against a public repository, and its head branch could be called `symphony/STUDIO-1` —
    /// which would let a pasted URL name one of this team's tickets. The owner check is what stops
    /// a URL from choosing its own answer.
    #[tokio::test]
    async fn head_branch_for_pr_rejects_a_forks_pull_request() {
        for body in [
            r#"{"headRefName":"symphony/STUDIO-654","headRepositoryOwner":{"login":"stranger"}}"#,
            r#"{"headRefName":"symphony/STUDIO-654","headRepositoryOwner":null}"#,
            r#"{"headRefName":"symphony/STUDIO-654"}"#,
        ] {
            let src = GH::new(
                "@symphony",
                Some(run_recording(body, Arc::new(Mutex::new(Vec::new())))),
            );
            assert_eq!(
                src.head_branch_for_pr("o", "r", 230).await.expect("lookup"),
                None,
                "a head this daemon cannot show is its own must not resolve: {body}"
            );
        }
    }

    /// A login differing only in case is the same account — GitHub logins are case-insensitive, and
    /// config spells the owner however the operator typed it.
    #[tokio::test]
    async fn head_branch_for_pr_matches_the_owner_case_insensitively() {
        let src = GH::new(
            "@symphony",
            Some(run_recording(
                r#"{"headRefName":"symphony/STUDIO-654","headRepositoryOwner":{"login":"O"}}"#,
                Arc::new(Mutex::new(Vec::new())),
            )),
        );
        assert_eq!(
            src.head_branch_for_pr("o", "r", 230).await.expect("lookup"),
            Some("symphony/STUDIO-654".to_string())
        );
    }

    /// Nothing to ask ⇒ no `gh` process. An empty repo or a zero number is a caller that parsed
    /// nothing, not a query.
    #[tokio::test]
    async fn head_branch_for_pr_without_a_target_asks_nothing() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new("@symphony", Some(run_recording("[]", Arc::clone(&seen))));
        for (owner, repo, n) in [("", "r", 1), ("o", "", 1), ("o", "r", 0), ("o", "r", -3)] {
            assert_eq!(
                src.head_branch_for_pr(owner, repo, n)
                    .await
                    .expect("lookup"),
                None
            );
        }
        assert!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "no gh call should have been made"
        );
    }

    /// A lookup that could not be MADE is an error, distinct from "no such PR" — the caller warns
    /// on one and stays quiet on the other.
    #[tokio::test]
    async fn head_branch_for_pr_propagates_a_failed_lookup() {
        let src = GH::new(
            "@symphony",
            Some(Box::new(|_: &[&str]| Err("gh: not logged in".into()))),
        );
        assert!(src.head_branch_for_pr("o", "r", 1).await.is_err());

        let undecodable = GH::new(
            "@symphony",
            Some(run_recording("not json", Arc::new(Mutex::new(Vec::new())))),
        );
        assert!(undecodable.head_branch_for_pr("o", "r", 1).await.is_err());
    }

    // ── open_pr_for_branch (STUDIO-674; no Go counterpart) ──────────────────────────────────────

    #[test]
    fn companion_branch_matching_has_an_anchored_ticket_boundary() {
        for branch in [
            "symphony/STUDIO-1621",
            "symphony/STUDIO-1621-publisher",
            "symphony/STUDIO-1621_publisher",
            "symphony/STUDIO-1621.publisher",
        ] {
            assert!(
                branch_matches_prefix(branch, "symphony/STUDIO-1621"),
                "{branch}"
            );
        }
        for branch in [
            "symphony/STUDIO-16210",
            "symphony/STUDIO-1621x",
            "symphony/STUDIO-1621/publisher",
            "x/symphony/STUDIO-1621",
            "symphony/STUDIO-1621é",
            "STUDIO-1621-publisher",
        ] {
            assert!(
                !branch_matches_prefix(branch, "symphony/STUDIO-1621"),
                "{branch}"
            );
        }
        assert!(!branch_matches_prefix("symphony/STUDIO-1621", ""));
    }

    #[tokio::test]
    async fn companion_lookup_rejects_forks_missing_heads_and_body_only_matches() {
        let src = GH::new(
            "@symphony",
            Some(Box::new(|_| {
                Ok(br#"[
            {"url":"https://github.com/o/r/pull/1", "headRefName":"symphony/MT-1-fork",
             "headRepositoryOwner":{"login":"stranger"}},
            {"url":"https://github.com/o/r/pull/2", "headRefName":"symphony/MT-1-deleted",
             "headRepositoryOwner":null},
            {"url":"https://github.com/o/r/pull/3", "headRefName":"unrelated",
             "headRepositoryOwner":{"login":"o"}, "body":"Fixes MT-1 symphony/MT-1"},
            {"url":"https://github.com/o/r/pull/4", "headRefName":"symphony/MT-1-real",
             "headRepositoryOwner":{"login":"O"}},
            {"url":"https://github.com/o/r/pull/5", "headRefName":"symphony/MT-1.other",
             "headRepositoryOwner":{"login":"o"}}
        ]"#
                .to_vec())
            })),
        );
        let prs = src
            .open_prs_for_branch_prefix("o", "r", "symphony/MT-1")
            .await
            .expect("lookup");
        assert_eq!(
            prs.iter().map(|p| p.url.as_str()).collect::<Vec<_>>(),
            [
                "https://github.com/o/r/pull/4",
                "https://github.com/o/r/pull/5"
            ]
        );
    }

    #[tokio::test]
    async fn companion_lookup_propagates_exec_and_decode_failures() {
        for run in [
            Box::new(|_: &[&str]| Err("unavailable".into())) as RunFn,
            Box::new(|_: &[&str]| Ok(b"not JSON".to_vec())) as RunFn,
        ] {
            let src = GH::new("@symphony", Some(run));
            assert!(
                src.open_prs_for_branch_prefix("o", "r", "symphony/MT-1")
                    .await
                    .is_err()
            );
        }
    }

    /// One open PR on the branch, opened from the queried repository itself.
    const PR_LIST_OWN: &str = r#"[{"url":"https://github.com/o/r/pull/64",
        "headRefOid":"6f1c0d5a","headRepositoryOwner":{"login":"o"}}]"#;

    /// A runner that records the argv it was handed and answers with `body`.
    fn run_recording(body: &'static str, seen: Arc<Mutex<Vec<String>>>) -> RunFn {
        Box::new(move |args| {
            seen.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(args.join(" "));
            Ok(body.as_bytes().to_vec())
        })
    }

    // The happy path: one bounded `gh pr list` scoped to the repo AND the head branch, and the
    // browser URL is read out of it. The argv is asserted in full because it IS the contract with
    // GitHub — a dropped `--state open` would hand a reviewer a merged PR.
    #[tokio::test]
    async fn open_pr_for_branch_returns_the_open_prs_url_and_head() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_recording(PR_LIST_OWN, Arc::clone(&seen))),
        );

        let got = src
            .open_pr_for_branch("o", "r", "symphony/MT-1")
            .await
            .expect("open_pr_for_branch");

        assert_eq!(
            got,
            Some(OpenPr {
                url: "https://github.com/o/r/pull/64".to_string(),
                // STUDIO-822: the head is read out beside the URL, because the quorum's
                // repeat-guard compares heads and nothing else in its request carries one.
                head_sha: "6f1c0d5a".to_string(),
            })
        );
        let calls = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(
            calls,
            vec![
                "pr list --repo o/r --head symphony/MT-1 --state open --json \
                 url,headRefOid,headRepositoryOwner --limit 20"
                    .to_string()
            ],
            "exactly one gh call, scoped to the repo and the head branch"
        );
    }

    // A branch with no open PR is `None`, not an error: the quorum treats it as "nothing to
    // review", which is a normal outcome and not a failure to report.
    #[tokio::test]
    async fn open_pr_for_branch_no_open_pr_is_none() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new("@symphony", Some(run_recording("[]", Arc::clone(&seen))));
        assert_eq!(
            src.open_pr_for_branch("o", "r", "symphony/MT-1")
                .await
                .expect("open_pr_for_branch"),
            None
        );
    }

    // An empty owner/repo/branch asks GitHub nothing at all — a `gh pr list --repo /` would be a
    // guaranteed error, and "we were never told the repo" is not an error worth reporting.
    #[tokio::test]
    async fn open_pr_for_branch_without_a_repo_asks_nothing() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_recording(PR_LIST_OWN, Arc::clone(&seen))),
        );
        for (owner, repo, branch) in [
            ("", "r", "symphony/MT-1"),
            ("o", "", "symphony/MT-1"),
            ("o", "r", ""),
        ] {
            assert_eq!(
                src.open_pr_for_branch(owner, repo, branch)
                    .await
                    .expect("open_pr_for_branch"),
                None,
                "({owner:?}, {repo:?}, {branch:?})"
            );
        }
        assert!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "no gh call is made without a repo and a branch"
        );
    }

    // A runner error is propagated (not swallowed as "no PR"), wrapping the cause and naming the
    // repo/branch — `summons_since`'s contract, for its reason: the caller must be able to tell
    // "GitHub says there is none" from "we could not ask".
    #[tokio::test]
    async fn open_pr_for_branch_run_error_is_propagated() {
        let run: RunFn = Box::new(|_args| Err("gh: command not found".into()));
        let src = GH::new("@symphony", Some(run));
        let msg = src
            .open_pr_for_branch("o", "r", "symphony/MT-1")
            .await
            .expect_err("expected an error")
            .to_string();
        assert!(msg.contains("o/r"), "error names the repo: {msg}");
        assert!(
            msg.contains("symphony/MT-1"),
            "error names the branch: {msg}"
        );
        assert!(
            msg.contains("gh: command not found"),
            "error wraps the underlying cause: {msg}"
        );
    }

    // Unparseable output is an error too, for the same reason: silently reading it as "no PR"
    // would turn a broken `gh` into a permanently quiet quorum.
    #[tokio::test]
    async fn open_pr_for_branch_undecodable_output_is_an_error() {
        let run: RunFn = Box::new(|_args| Ok(b"not json".to_vec()));
        let src = GH::new("@symphony", Some(run));
        let msg = src
            .open_pr_for_branch("o", "r", "symphony/MT-1")
            .await
            .expect_err("expected an error")
            .to_string();
        assert!(msg.contains("decode"), "error says what failed: {msg}");
    }

    // A public repository's branch-name filter also matches FORKS, so a third party can open a PR
    // whose head branch is `symphony/<key>`. Resolving it would aim the quorum's reviewer agents at
    // a stranger's diff — a review and prompt-injection surface the Linear-attachment path never
    // had — so a PR whose head repository is not the queried one is not a match at all.
    #[tokio::test]
    async fn open_pr_for_branch_rejects_a_forks_pull_request() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_recording(
                r#"[{"url":"https://github.com/stranger/r/pull/9",
                    "headRepositoryOwner":{"login":"stranger"}}]"#,
                Arc::clone(&seen),
            )),
        );
        assert_eq!(
            src.open_pr_for_branch("o", "r", "symphony/MT-1")
                .await
                .expect("open_pr_for_branch"),
            None,
            "a fork's PR on the same branch name is not this repo's PR"
        );
    }

    // …and rejecting it must not cost the agent its OWN review: `gh` orders by recency, so a fork's
    // PR opened after the agent's would come first. The scan continues past it.
    #[tokio::test]
    async fn open_pr_for_branch_skips_a_fork_to_reach_the_repos_own() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_recording(
                r#"[{"url":"https://github.com/stranger/r/pull/9",
                     "headRefOid":"deadbeef","headRepositoryOwner":{"login":"stranger"}},
                    {"url":"https://github.com/o/r/pull/64",
                     "headRefOid":"6f1c0d5a","headRepositoryOwner":{"login":"o"}}]"#,
                Arc::clone(&seen),
            )),
        );
        assert_eq!(
            src.open_pr_for_branch("o", "r", "symphony/MT-1")
                .await
                .expect("open_pr_for_branch")
                .map(|p| p.url),
            Some("https://github.com/o/r/pull/64".to_string()),
            "a newer fork PR must not hide the repository's own"
        );
    }

    // A candidate that states no head repository (a deleted fork answers `null`) cannot be shown to
    // be ours, so it is rejected on the same rule rather than accepted by omission.
    #[tokio::test]
    async fn open_pr_for_branch_rejects_a_pr_with_no_head_repository() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_recording(
                r#"[{"url":"https://github.com/o/r/pull/64","headRepositoryOwner":null}]"#,
                Arc::clone(&seen),
            )),
        );
        assert_eq!(
            src.open_pr_for_branch("o", "r", "symphony/MT-1")
                .await
                .expect("open_pr_for_branch"),
            None
        );
    }

    // GitHub logins are case-insensitive, and the owner this daemon asks with comes from a git
    // remote a human typed. Matching case-sensitively would reject the repository's own PR.
    #[tokio::test]
    async fn open_pr_for_branch_matches_the_owner_case_insensitively() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_recording(
                r#"[{"url":"https://github.com/MakeWhatIs/r/pull/64",
                     "headRefOid":"6f1c0d5a","headRepositoryOwner":{"login":"MakeWhatIs"}}]"#,
                Arc::clone(&seen),
            )),
        );
        assert_eq!(
            src.open_pr_for_branch("makewhatis", "r", "symphony/MT-1")
                .await
                .expect("open_pr_for_branch")
                .map(|p| p.url),
            Some("https://github.com/MakeWhatIs/r/pull/64".to_string())
        );
    }

    // A pull request GitHub answers without a `headRefOid` is still returned — the quorum's
    // repeat-guard degrades to the per-pull-request granularity it had before, which is a far
    // cheaper failure than handing back no pull request at all (STUDIO-822).
    #[tokio::test]
    async fn open_pr_for_branch_tolerates_a_missing_head_ref_oid() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_recording(
                r#"[{"url":"https://github.com/o/r/pull/64",
                     "headRepositoryOwner":{"login":"o"}}]"#,
                Arc::clone(&seen),
            )),
        );
        assert_eq!(
            src.open_pr_for_branch("o", "r", "symphony/MT-1")
                .await
                .expect("open_pr_for_branch"),
            Some(OpenPr {
                url: "https://github.com/o/r/pull/64".to_string(),
                head_sha: String::new(),
            })
        );
    }

    // ── pr_state (STUDIO-710, slice 1; design record §14.2, §15; no Go counterpart) ─────────────

    /// The captured payload of a live open pull request (`gh pr view 86 --repo makewhatis/rhapsody
    /// --json headRefOid,state,isDraft,mergedAt,headRepository,headRepositoryOwner,mergeStateStatus`,
    /// 2026-09-02), with the owner renamed to the `o/r` the other tests use. `isDraft` joined the
    /// field list in STUDIO-881 and `mergeStateStatus` in STUDIO-961; the capture above predates
    /// the latter, so it reads as an empty merge state.
    const PR_VIEW_OPEN: &str = r#"{
        "headRefOid":"93db6e8ec3b7c54071eb031ebac3be71eee1008a",
        "headRepository":{"id":"R_kgDOTcp16A","name":"r","nameWithOwner":"o/r"},
        "headRepositoryOwner":{"id":"MDQ6VXNlcjczMDg0OA==","name":"David Johansen","login":"o"},
        "isDraft":false,
        "mergedAt":null,
        "state":"OPEN"
    }"#;

    /// The same capture for a merged pull request (`gh pr view 84`, same run).
    const PR_VIEW_MERGED: &str = r#"{
        "headRefOid":"df574d9a665c6987d7c72d65f052ff5422862bc3",
        "headRepository":{"id":"R_kgDOTcp16A","name":"r","nameWithOwner":"o/r"},
        "headRepositoryOwner":{"id":"MDQ6VXNlcjczMDg0OA==","name":"David Johansen","login":"o"},
        "isDraft":false,
        "mergedAt":"2026-09-02T04:37:59Z",
        "state":"MERGED"
    }"#;

    /// The happy path: one bounded `gh pr view`, and the three fields the watcher needs read out of
    /// it. The argv is asserted in full because it IS the contract with GitHub — a dropped
    /// `headRefOid` would leave the watcher unable to see a head advance at all.
    #[tokio::test]
    async fn pr_state_returns_the_head_sha_state_and_merged_at() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_recording(PR_VIEW_OPEN, Arc::clone(&seen))),
        );

        let got = src
            .pr_state("o", "r", 86, &HeadAllowlist::none())
            .await
            .expect("pr_state");

        assert_eq!(
            got,
            PrLookup::Found(PrSnapshot {
                is_draft: Some(false),
                head_sha: "93db6e8ec3b7c54071eb031ebac3be71eee1008a".to_string(),
                status: PrStatus::Open,
                merged_at: None,
                head_repo: "o/r".to_string(),
                held: false,
                merge_state: String::new(),
            })
        );
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            vec![
                "pr view 86 --repo o/r --json \
                 headRefOid,state,isDraft,mergedAt,headRepository,headRepositoryOwner,mergeStateStatus,labels"
                    .to_string()
            ],
        );
    }

    #[tokio::test]
    async fn landing_resolves_the_merge_commit_and_never_substitutes_the_pr_head() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "",
            Some(run_recording(
                r#"{"state":"MERGED","headRefOid":"bbbbbbb","mergeCommit":{"oid":"aaaaaaa"}}"#,
                seen.clone(),
            )),
        );
        assert_eq!(
            src.landing_merge_sha("o", "r", 86).await.unwrap(),
            "aaaaaaa"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["pr view 86 --repo o/r --json state,mergeCommit"]
        );
        for payload in [
            r#"{"state":"MERGED","headRefOid":"bbbbbbb","mergeCommit":null}"#,
            r#"{"state":"OPEN","mergeCommit":{"oid":"aaaaaaa"}}"#,
            r#"{"state":"MERGED","mergeCommit":{"oid":"--all"}}"#,
        ] {
            let src = GH::new(
                "",
                Some(run_recording(payload, Arc::new(Mutex::new(Vec::new())))),
            );
            assert!(src.landing_merge_sha("o", "r", 86).await.is_err());
        }
    }

    #[tokio::test]
    async fn pr_state_reads_the_pr_hold_label() {
        for (labels, expected) in [
            (serde_json::json!([]), false),
            (serde_json::json!([{"name":"rhapsody:human"}]), false),
            (serde_json::json!([{"name":"Rhapsody:Hold"}]), true),
        ] {
            let mut payload: serde_json::Value = serde_json::from_str(PR_VIEW_OPEN).unwrap();
            payload["labels"] = labels;
            let body = payload.to_string();
            let src = GH::new("", Some(Box::new(move |_| Ok(body.as_bytes().to_vec()))));
            let PrLookup::Found(snap) = src
                .pr_state("o", "r", 86, &HeadAllowlist::none())
                .await
                .unwrap()
            else {
                panic!("expected a trusted PR");
            };
            assert_eq!(snap.held, expected);
        }
    }

    /// Merged and closed are DIFFERENT terminal states and the watcher records them differently, so
    /// the one field that distinguishes them (`state`, which `gh` answers as the GraphQL enum) is
    /// read rather than inferred from `mergedAt` being present.
    #[tokio::test]
    async fn pr_state_distinguishes_merged_from_closed() {
        let merged = GH::new(
            "@symphony",
            Some(run_recording(
                PR_VIEW_MERGED,
                Arc::new(Mutex::new(Vec::new())),
            )),
        );
        let got = merged
            .pr_state("o", "r", 84, &HeadAllowlist::none())
            .await
            .expect("pr_state");
        assert_eq!(
            got,
            PrLookup::Found(PrSnapshot {
                is_draft: Some(false),
                head_sha: "df574d9a665c6987d7c72d65f052ff5422862bc3".to_string(),
                status: PrStatus::Merged,
                merged_at: Some(utc(2026, 9, 2, 4, 37, 59)),
                head_repo: "o/r".to_string(),
                held: false,
                merge_state: String::new(),
            })
        );

        let closed = GH::new(
            "@symphony",
            Some(run_recording(
                r#"{"headRefOid":"abc","isDraft":false,"state":"CLOSED","mergedAt":null,
                     "headRepository":{"nameWithOwner":"o/r"},
                     "headRepositoryOwner":{"login":"o"}}"#,
                Arc::new(Mutex::new(Vec::new())),
            )),
        );
        assert_eq!(
            closed
                .pr_state("o", "r", 12, &HeadAllowlist::none())
                .await
                .expect("pr_state"),
            PrLookup::Found(PrSnapshot {
                is_draft: Some(false),
                head_sha: "abc".to_string(),
                status: PrStatus::Closed,
                merged_at: None,
                head_repo: "o/r".to_string(),
                held: false,
                merge_state: String::new(),
            }),
            "a closed-unmerged PR must not be reported as merged"
        );
    }

    /// STUDIO-881: `isDraft` is read off the same payload, because `mergeStateStatus` does not
    /// cover it — the two live drafts that motivated the ticket both reported `CLEAN`.
    ///
    /// A payload with no `isDraft` at all reads as `None`, and each reader takes it in its OWN safe
    /// direction (STUDIO-962): the merge gate refuses (see `draft_blocks_merge`), the draft poke
    /// does not act (`draft_observed`), and the poke does not forget its ledger
    /// (`draft_published`). An error would be the wrong shape: this call is also the review
    /// watcher's head observation, and one field three gates read must not be able to blind it.
    #[tokio::test]
    async fn pr_state_reads_is_draft_and_leaves_an_unstated_answer_to_each_reader() {
        for (payload, blocks_merge, observed, published, why) in [
            (
                r#"{"headRefOid":"abc","state":"OPEN","isDraft":true,
                     "headRepository":{"nameWithOwner":"o/r"},
                     "headRepositoryOwner":{"login":"o"}}"#,
                true,
                true,
                false,
                "a draft is reported as one",
            ),
            (
                r#"{"headRefOid":"abc","state":"OPEN","isDraft":false,
                     "headRepository":{"nameWithOwner":"o/r"},
                     "headRepositoryOwner":{"login":"o"}}"#,
                false,
                false,
                true,
                "a ready pull request is not a draft",
            ),
            (
                r#"{"headRefOid":"abc","state":"OPEN",
                     "headRepository":{"nameWithOwner":"o/r"},
                     "headRepositoryOwner":{"login":"o"}}"#,
                true,
                false,
                false,
                "an absent isDraft refuses the merge but does not summon or forget",
            ),
            (
                r#"{"headRefOid":"abc","state":"OPEN","isDraft":"no",
                     "headRepository":{"nameWithOwner":"o/r"},
                     "headRepositoryOwner":{"login":"o"}}"#,
                true,
                false,
                false,
                "a non-boolean isDraft refuses the merge too, and neither summons nor forgets",
            ),
        ] {
            let src = GH::new(
                "@symphony",
                Some(run_recording(payload, Arc::new(Mutex::new(Vec::new())))),
            );
            let PrLookup::Found(snap) = src
                .pr_state("o", "r", 247, &HeadAllowlist::none())
                .await
                .expect("pr_state")
            else {
                panic!("expected a found pull request ({why})");
            };
            assert_eq!(snap.draft_blocks_merge(), blocks_merge, "({why})");
            assert_eq!(snap.draft_observed(), observed, "({why})");
            assert_eq!(snap.draft_published(), published, "({why})");
        }
    }

    /// STUDIO-961: `mergeStateStatus` rides the same payload and is read upper-cased, so the
    /// conflict route-back can recognise a settled `DIRTY` without a second `gh` call.
    ///
    /// Absent and non-string read as EMPTY, which is the direction that acts on nothing: a
    /// mid-computation `UNKNOWN` or a field GitHub omits must not move a ticket.
    #[tokio::test]
    async fn pr_state_reads_merge_state_and_treats_an_absent_field_as_none() {
        for (payload, want, why) in [
            (
                r#"{"headRefOid":"abc","state":"OPEN","mergeStateStatus":"DIRTY",
                     "headRepository":{"nameWithOwner":"o/r"},
                     "headRepositoryOwner":{"login":"o"}}"#,
                "DIRTY",
                "a conflict is read as one",
            ),
            (
                r#"{"headRefOid":"abc","state":"OPEN","mergeStateStatus":"clean",
                     "headRepository":{"nameWithOwner":"o/r"},
                     "headRepositoryOwner":{"login":"o"}}"#,
                "CLEAN",
                "the value is upper-cased",
            ),
            (
                r#"{"headRefOid":"abc","state":"OPEN",
                     "headRepository":{"nameWithOwner":"o/r"},
                     "headRepositoryOwner":{"login":"o"}}"#,
                "",
                "an absent mergeStateStatus acts on nothing",
            ),
            (
                r#"{"headRefOid":"abc","state":"OPEN","mergeStateStatus":null,
                     "headRepository":{"nameWithOwner":"o/r"},
                     "headRepositoryOwner":{"login":"o"}}"#,
                "",
                "a null mergeStateStatus acts on nothing",
            ),
        ] {
            let src = GH::new(
                "@symphony",
                Some(run_recording(payload, Arc::new(Mutex::new(Vec::new())))),
            );
            let PrLookup::Found(snap) = src
                .pr_state("o", "r", 247, &HeadAllowlist::none())
                .await
                .expect("pr_state")
            else {
                panic!("expected a found pull request ({why})");
            };
            assert_eq!(snap.merge_state, want, "({why})");
        }
    }

    /// A pull request (or repository) GitHub can no longer resolve is `Gone` — a distinct answer
    /// from `Closed`, because the watcher retires a gone PR without ever learning a terminal state
    /// for it. Both of `gh`'s GraphQL not-found messages count, and so does a REST `HTTP 404` for a
    /// caller that injects one.
    #[tokio::test]
    async fn pr_state_maps_a_missing_pull_request_to_gone() {
        for stderr in [
            "gh pr view 999999 --repo o/r exited with exit status 1: GraphQL: Could not resolve \
             to a PullRequest with the number of 999999. (repository.pullRequest)",
            "GraphQL: Could not resolve to a Repository with the name 'o/r'. (repository)",
            "gh: Not Found (HTTP 404)",
        ] {
            let src = GH::new(
                "@symphony",
                Some(Box::new(move |_: &[&str]| Err(stderr.into()))),
            );
            assert_eq!(
                src.pr_state("o", "r", 999_999, &HeadAllowlist::none())
                    .await
                    .expect("a not-found PR is an answer, not a failure"),
                PrLookup::Gone,
                "{stderr}"
            );
        }
    }

    /// Any OTHER failure stays an error. `Gone` means "stop watching this pull request", so
    /// classifying a network blip or an expired token as gone would silently retire a live PR from
    /// review — the lookup fails closed instead, and the caller retries on its own cadence.
    #[tokio::test]
    async fn pr_state_does_not_mistake_a_failed_lookup_for_gone() {
        for stderr in [
            "gh: not logged in to any GitHub hosts",
            "dial tcp: lookup api.github.com: no such host",
            "gh: API rate limit exceeded (HTTP 403)",
        ] {
            let src = GH::new(
                "@symphony",
                Some(Box::new(move |_: &[&str]| Err(stderr.into()))),
            );
            assert!(
                src.pr_state("o", "r", 86, &HeadAllowlist::none())
                    .await
                    .is_err(),
                "{stderr} must not retire a watched PR"
            );
        }
        let undecodable = GH::new(
            "@symphony",
            Some(run_recording("not json", Arc::new(Mutex::new(Vec::new())))),
        );
        assert!(
            undecodable
                .pr_state("o", "r", 86, &HeadAllowlist::none())
                .await
                .is_err()
        );
    }

    /// A pull request whose head is a fork is `Untrusted` — never `Found`. The head SHA of a
    /// stranger's branch is what a review run would check out and execute, so a head this daemon
    /// cannot show is its own (a different owner, a deleted fork's `null`, or an absent field)
    /// resolves to nothing reviewable.
    #[tokio::test]
    async fn pr_state_rejects_a_fork_or_off_allowlist_head() {
        for body in [
            r#"{"headRefOid":"abc","state":"OPEN","mergedAt":null,
                 "headRepository":{"nameWithOwner":"stranger/r"},
                 "headRepositoryOwner":{"login":"stranger"}}"#,
            r#"{"headRefOid":"abc","state":"OPEN","mergedAt":null,
                 "headRepository":null,"headRepositoryOwner":null}"#,
            r#"{"headRefOid":"abc","state":"OPEN","mergedAt":null}"#,
        ] {
            let src = GH::new(
                "@symphony",
                Some(run_recording(body, Arc::new(Mutex::new(Vec::new())))),
            );
            assert_eq!(
                src.pr_state("o", "r", 7, &HeadAllowlist::none())
                    .await
                    .expect("lookup"),
                PrLookup::Untrusted,
                "{body}"
            );
        }
    }

    /// The base repository is trusted without an allowlist, and an explicitly allowlisted head repo
    /// is trusted too — that is the whole "base / an allowlisted repo" rule. Both comparisons are
    /// case-insensitive, because GitHub logins are and the operator types the allowlist by hand.
    #[tokio::test]
    async fn pr_state_trusts_the_base_owner_and_an_allowlisted_head() {
        let own = GH::new(
            "@symphony",
            Some(run_recording(
                r#"{"headRefOid":"abc","state":"OPEN","mergedAt":null,
                     "headRepository":{"nameWithOwner":"O/R"},
                     "headRepositoryOwner":{"login":"O"}}"#,
                Arc::new(Mutex::new(Vec::new())),
            )),
        );
        assert!(matches!(
            own.pr_state("o", "r", 7, &HeadAllowlist::none())
                .await
                .expect("lookup"),
            PrLookup::Found(_)
        ));

        let allowed = GH::new(
            "@symphony",
            Some(run_recording(
                r#"{"headRefOid":"abc","state":"OPEN","mergedAt":null,
                     "headRepository":{"nameWithOwner":"Partner/Fork"},
                     "headRepositoryOwner":{"login":"Partner"}}"#,
                Arc::new(Mutex::new(Vec::new())),
            )),
        );
        let allow = HeadAllowlist::from_slugs(["partner/fork"]);
        assert!(
            matches!(
                allowed.pr_state("o", "r", 7, &allow).await.expect("lookup"),
                PrLookup::Found(_)
            ),
            "an allowlisted head repo is trusted"
        );
        assert_eq!(
            allowed
                .pr_state("o", "r", 7, &HeadAllowlist::from_slugs(["partner/other"]))
                .await
                .expect("lookup"),
            PrLookup::Untrusted,
            "a DIFFERENT repo under an allowlisted owner is not allowlisted"
        );
    }

    /// A head SHA is the one field with no safe default: without it the watcher cannot tell a head
    /// advance from a re-poll. An answer missing it is a shape this code does not understand, so it
    /// fails rather than reporting an empty SHA that would compare unequal to everything.
    #[tokio::test]
    async fn pr_state_without_a_head_sha_is_an_error() {
        for body in [
            r#"{"state":"OPEN","mergedAt":null,"headRepositoryOwner":{"login":"o"}}"#,
            r#"{"headRefOid":"","state":"OPEN","headRepositoryOwner":{"login":"o"}}"#,
            r#"{"headRefOid":"abc","state":"WAT","headRepositoryOwner":{"login":"o"}}"#,
        ] {
            let src = GH::new(
                "@symphony",
                Some(run_recording(body, Arc::new(Mutex::new(Vec::new())))),
            );
            assert!(
                src.pr_state("o", "r", 7, &HeadAllowlist::none())
                    .await
                    .is_err(),
                "{body}"
            );
        }
    }

    /// An unparseable `mergedAt` is not fatal: `state` already carries the merged/closed decision
    /// the watcher acts on, so the timestamp degrades to absent rather than failing a lookup that
    /// otherwise answered everything asked of it.
    #[tokio::test]
    async fn pr_state_tolerates_an_unparseable_merged_at() {
        let src = GH::new(
            "@symphony",
            Some(run_recording(
                r#"{"headRefOid":"abc","isDraft":false,"state":"MERGED","mergedAt":"yesterday",
                     "headRepositoryOwner":{"login":"o"},
                     "headRepository":{"nameWithOwner":"o/r"}}"#,
                Arc::new(Mutex::new(Vec::new())),
            )),
        );
        assert_eq!(
            src.pr_state("o", "r", 7, &HeadAllowlist::none())
                .await
                .expect("lookup"),
            PrLookup::Found(PrSnapshot {
                is_draft: Some(false),
                head_sha: "abc".to_string(),
                status: PrStatus::Merged,
                merged_at: None,
                head_repo: "o/r".to_string(),
                held: false,
                merge_state: String::new(),
            })
        );
    }

    /// Nothing to ask ⇒ no `gh` process. A coordinate with no owner, no repo or no number can never
    /// be observed at all, so it answers `Gone` — the same "stop watching this" a deleted pull
    /// request gets — rather than an error the caller would retry forever.
    #[tokio::test]
    async fn pr_state_without_a_target_asks_nothing() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new("@symphony", Some(run_recording("{}", Arc::clone(&seen))));
        for (owner, repo, n) in [("", "r", 1), ("o", "", 1), ("o", "r", 0), ("o", "r", -3)] {
            assert_eq!(
                src.pr_state(owner, repo, n, &HeadAllowlist::none())
                    .await
                    .expect("lookup"),
                PrLookup::Gone
            );
        }
        assert!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "no gh call should have been made"
        );
    }
    // --- MergeSource (STUDIO-767, slice 1) --------------------------------------------------

    /// A runner that FAILS every call with `err`, recording the argv it was asked to run. The
    /// merge path's refusals all arrive this way — `gh` exits non-zero and says why.
    fn run_failing(err: &'static str, seen: Arc<Mutex<Vec<String>>>) -> RunFn {
        Box::new(move |args| {
            seen.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(args.join(" "));
            Err(err.into())
        })
    }

    /// **The guardrail this whole feature rests on (design §3/G2).** `--admin` bypasses every
    /// required status check, `main`'s protection has `enforce_admins: false`, and the daemon's
    /// `gh` login holds `admin:org` — so its absence is what stands between an operator's click
    /// and a merge of red code. Asserted on the argv, not on prose, and asserted for every
    /// method/auto combination so no branch can grow one.
    #[tokio::test]
    async fn merge_pr_never_passes_admin() {
        for method in [MergeMethod::Squash, MergeMethod::Merge, MergeMethod::Rebase] {
            for auto in [true, false] {
                let seen = Arc::new(Mutex::new(Vec::new()));
                let src = GH::new("@symphony", Some(run_recording("", Arc::clone(&seen))));
                src.merge_pr("o", "r", 64, method, auto, None)
                    .await
                    .expect("merge");
                let calls = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
                for call in &calls {
                    assert!(
                        !call.contains("--admin"),
                        "{method:?}/auto={auto} put --admin on the gh command line: {call}"
                    );
                }
            }
        }
    }

    /// The happy path, and the argv asserted IN FULL because it IS the contract with GitHub. The
    /// signed-off default is `--squash --auto`: `--auto` arms GitHub's own auto-merge, so the pull
    /// request lands only once `lint`, `test`, `web` and `desktop` pass and this daemon waits for
    /// nothing. Losing `--auto` here would turn the feature into an immediate merge.
    #[tokio::test]
    async fn merge_pr_squash_auto_is_one_bounded_call() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_recording(
                "  ✓ Pull request #64 will be automatically merged when all requirements are met\n",
                Arc::clone(&seen),
            )),
        );

        let said = src
            .merge_pr("o", "r", 64, MergeMethod::Squash, true, None)
            .await
            .expect("merge");

        assert_eq!(
            said, "✓ Pull request #64 will be automatically merged when all requirements are met",
            "gh's own words come back trimmed, for the audit record"
        );
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            vec!["pr merge 64 --repo o/r --squash --auto".to_string()],
            "exactly one gh call, and exactly these arguments"
        );
    }

    /// Updating a BEHIND branch is one bounded call, and it names no ref of its own: `gh` merges
    /// the pull request's own base into it, so there is no branch name here for a caller to get
    /// wrong (STUDIO-874).
    #[tokio::test]
    async fn update_branch_is_one_bounded_call() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_recording(
                "  ✓ Updated branch symphony/STUDIO-874\n",
                Arc::clone(&seen),
            )),
        );

        let said = src.update_branch("o", "r", 154).await.expect("update");

        assert_eq!(said, "✓ Updated branch symphony/STUDIO-874");
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            vec!["pr update-branch 154 --repo o/r".to_string()]
        );
    }

    /// An incomplete coordinate spawns no process: being asked to write at a coordinate that
    /// cannot exist is a caller bug, exactly as it is for `merge_pr`.
    #[tokio::test]
    async fn update_branch_refuses_an_incomplete_coordinate_without_asking_github() {
        for (owner, repo, n) in [("", "r", 1), ("o", "", 1), ("o", "r", 0), ("o", "r", -3)] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let src = GH::new("@symphony", Some(run_recording("", Arc::clone(&seen))));
            assert!(src.update_branch(owner, repo, n).await.is_err());
            assert!(
                seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
                "no process for {owner}/{repo}#{n}"
            );
        }
    }

    /// The atomic head guard the auto-merge path needs (STUDIO-874). `--match-head-commit` makes
    /// GITHUB refuse a merge whose head has moved, which is the only way to close the window
    /// between observing a head and merging it: a re-read on this side narrows that race and
    /// cannot end it, and what lands on `main` if it is lost is a commit no reviewer approved.
    #[tokio::test]
    async fn merge_pr_pins_the_head_commit_when_one_is_given() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new("@symphony", Some(run_recording("", Arc::clone(&seen))));

        src.merge_pr("o", "r", 64, MergeMethod::Squash, false, Some("c366a61"))
            .await
            .expect("merge");

        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            vec!["pr merge 64 --repo o/r --squash --match-head-commit c366a61".to_string()],
            "the head GitHub must match is on the command line"
        );
    }

    /// `None` adds nothing to the command line, so the console path is byte-identical to what it
    /// was before the parameter existed.
    #[tokio::test]
    async fn merge_pr_without_a_head_is_the_command_line_it_always_was() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new("@symphony", Some(run_recording("", Arc::clone(&seen))));

        src.merge_pr("o", "r", 64, MergeMethod::Squash, true, None)
            .await
            .expect("merge");

        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            vec!["pr merge 64 --repo o/r --squash --auto".to_string()]
        );
    }

    /// Each method is spelled as its own `gh` flag, and `auto: false` simply omits `--auto` rather
    /// than passing anything in its place.
    #[tokio::test]
    async fn merge_pr_spells_each_method_as_its_flag() {
        for (method, want) in [
            (MergeMethod::Squash, "pr merge 7 --repo o/r --squash"),
            (MergeMethod::Merge, "pr merge 7 --repo o/r --merge"),
            (MergeMethod::Rebase, "pr merge 7 --repo o/r --rebase"),
        ] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let src = GH::new("@symphony", Some(run_recording("", Arc::clone(&seen))));
            src.merge_pr("o", "r", 7, method, false, None)
                .await
                .expect("merge");
            assert_eq!(
                seen.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                vec![want.to_string()]
            );
        }
    }

    /// A conflict is `gh`'s refusal, carried back VERBATIM. The daemon does not rebase, does not
    /// force-push and does not resolve it — the operator is told exactly what GitHub said.
    #[tokio::test]
    async fn merge_pr_carries_a_conflict_back_verbatim() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_failing(
                "X Pull request #64 is not mergeable: the merge commit cannot be cleanly created.",
                Arc::clone(&seen),
            )),
        );

        let err = src
            .merge_pr("o", "r", 64, MergeMethod::Squash, true, None)
            .await
            .expect_err("a conflict is an error");

        let msg = err.to_string();
        assert!(
            msg.contains("is not mergeable"),
            "gh's own complaint is what the operator reads: {msg}"
        );
        assert!(
            msg.contains("gh pr merge 64 --repo o/r"),
            "and it names the call that failed: {msg}"
        );
    }

    /// Failing required checks with auto-merge unavailable is the same shape — an error carrying
    /// GitHub's reason. Nothing here retries, and nothing here decides to merge anyway.
    #[tokio::test]
    async fn merge_pr_carries_red_checks_back_as_an_error() {
        let src = GH::new(
            "@symphony",
            Some(run_failing(
                "X Pull request #64 is not mergeable: 1 required status check is failing.",
                Arc::new(Mutex::new(Vec::new())),
            )),
        );
        let err = src
            .merge_pr("o", "r", 64, MergeMethod::Squash, true, None)
            .await
            .expect_err("red checks are an error");
        assert!(
            err.to_string().contains("required status check is failing"),
            "{err}"
        );
    }

    /// A pull request that is not there is an error too, and deliberately NOT the quiet `Gone` the
    /// reads in this module answer: a merge asked for at a coordinate GitHub cannot resolve means
    /// the caller's coordinate is wrong, and silently reporting success would be the worst
    /// possible answer for an irreversible action.
    #[tokio::test]
    async fn merge_pr_reports_a_missing_pull_request() {
        let src = GH::new(
            "@symphony",
            Some(run_failing(
                "GraphQL: Could not resolve to a PullRequest with the number of 64.",
                Arc::new(Mutex::new(Vec::new())),
            )),
        );
        let err = src
            .merge_pr("o", "r", 64, MergeMethod::Squash, true, None)
            .await
            .expect_err("a missing PR is an error");
        assert!(err.to_string().contains("Could not resolve"), "{err}");
    }

    /// An incomplete coordinate spawns no process and is an error — [`PrCommentSink`]'s rule, for
    /// a stronger version of its reason: `gh pr merge 0 --repo o/` is not a merge anyone meant.
    #[tokio::test]
    async fn merge_pr_refuses_an_incomplete_coordinate_without_asking_github() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new("@symphony", Some(run_recording("", Arc::clone(&seen))));
        for (owner, repo, n) in [("", "r", 1), ("o", "", 1), ("o", "r", 0), ("o", "r", -3)] {
            assert!(
                src.merge_pr(owner, repo, n, MergeMethod::Squash, true, None)
                    .await
                    .is_err(),
                "{owner}/{repo}#{n} should be refused"
            );
        }
        assert!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "no gh process should have been spawned"
        );
    }

    // --- MergeStateSource / BranchUpdateSource (STUDIO-784) ---------------------------------

    /// The argv IS the contract, and it is deliberately narrower than the watcher's: one field.
    /// Widening it here would widen nothing else, but folding this field into `pr_state` would put
    /// it on every two-minute poll of every watched pull request.
    #[tokio::test]
    async fn merge_state_asks_for_one_field_and_upper_cases_the_answer() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_recording(
                r#"{"mergeStateStatus":"behind"}"#,
                Arc::clone(&seen),
            )),
        );

        let state = src.merge_state("o", "r", 117).await.expect("state");

        assert_eq!(state, MERGE_STATE_BEHIND, "GitHub's own value, upper-cased");
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            vec!["pr view 117 --repo o/r --json mergeStateStatus".to_string()],
            "exactly one gh call, and exactly these arguments"
        );
    }

    /// GitHub computes mergeability lazily, so a pull request it has not judged yet answers with
    /// no field at all. That is EMPTY and not an error: the merge path acts only on a value it
    /// recognises, and erroring here would refuse a merge nothing is wrong with.
    #[tokio::test]
    async fn merge_state_treats_an_absent_field_as_unknown() {
        for body in ["{}", r#"{"mergeStateStatus":null}"#] {
            let src = GH::new(
                "@symphony",
                Some(run_recording(body, Arc::new(Mutex::new(Vec::new())))),
            );
            assert_eq!(
                src.merge_state("o", "r", 1).await.expect("state"),
                "",
                "{body}"
            );
        }
    }

    /// A failed lookup is an error carrying `gh`'s own words — never a quiet "not behind", which
    /// would arm an auto-merge on exactly the state this seam exists to catch.
    #[tokio::test]
    async fn merge_state_carries_a_failed_lookup_back_as_an_error() {
        let src = GH::new(
            "@symphony",
            Some(run_failing("HTTP 502", Arc::new(Mutex::new(Vec::new())))),
        );
        let err = src
            .merge_state("o", "r", 9)
            .await
            .expect_err("502 is an error");
        assert!(err.to_string().contains("HTTP 502"), "{err}");
        assert!(err.to_string().contains("gh pr view 9 --repo o/r"), "{err}");
    }

    /// An incomplete coordinate spawns no process, exactly as `merge_pr` refuses one: this seam
    /// exists only on the merge path, where the coordinate was already derived and validated.
    #[tokio::test]
    async fn merge_state_refuses_an_incomplete_coordinate_without_asking_github() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new("@symphony", Some(run_recording("{}", Arc::clone(&seen))));
        for (owner, repo, n) in [("", "r", 1), ("o", "", 1), ("o", "r", 0), ("o", "r", -3)] {
            assert!(
                src.merge_state(owner, repo, n).await.is_err(),
                "{owner}/{repo}#{n} should be refused"
            );
        }
        assert!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "no gh process should have been spawned"
        );
    }

    /// One boolean out of the repository object, asked for by `--jq` rather than decoded whole.
    #[tokio::test]
    async fn allows_branch_update_reads_one_repository_boolean() {
        for (out, want) in [("true\n", true), ("false\n", false)] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let src = GH::new("@symphony", Some(run_recording(out, Arc::clone(&seen))));
            assert_eq!(
                src.allows_branch_update("o", "r").await.expect("policy"),
                want
            );
            assert_eq!(
                seen.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                vec!["api repos/o/r --jq .allow_update_branch".to_string()]
            );
        }
    }

    #[tokio::test]
    async fn strict_protection_reads_classic_rulesets_and_unprotected_bases() {
        for (classic, rules, want) in [
            (true, "[]", true),
            (
                false,
                r#"[{"type":"required_status_checks","parameters":{"strict_required_status_checks_policy":true}}]"#,
                true,
            ),
            (
                false,
                r#"[{"type":"required_status_checks","parameters":{"strict_required_status_checks_policy":false}}]"#,
                false,
            ),
            (false, "[]", false),
        ] {
            let src = GH::new(
                "@symphony",
                Some(Box::new(move |args| {
                    if args.get(1) == Some(&"graphql") {
                        Ok(serde_json::to_vec(
                            &serde_json::json!({"data":{"repository":{"pullRequest":{
                            "baseRefName":"release/next", "baseRef":{"branchProtectionRule":{"requiresStatusChecks":classic,"requiresStrictStatusChecks":classic}}
                                }}}}),
                        )?)
                    } else {
                        assert_eq!(args, ["api", "repos/o/r/rules/branches/release%2Fnext"]);
                        Ok(rules.as_bytes().to_vec())
                    }
                })),
            );
            assert_eq!(src.requires_up_to_date("o", "r", 1).await.unwrap(), want);
        }
        for body in ["{}", r#"{"errors":[{"message":"denied"}]}"#] {
            let src = GH::new(
                "@symphony",
                Some(run_recording(body, Arc::new(Mutex::new(Vec::new())))),
            );
            assert!(src.requires_up_to_date("o", "r", 1).await.is_err());
        }
    }

    /// Neither `true` nor `false` is an ERROR and never a default. Defaulting either way would be
    /// a silent guess about branch protection on the merge path — one that arms an auto-merge
    /// which cannot fire, or refuses a merge that would have landed.
    #[tokio::test]
    async fn allows_branch_update_refuses_to_guess() {
        for out in ["null\n", "", "yes"] {
            let src = GH::new(
                "@symphony",
                Some(run_recording(out, Arc::new(Mutex::new(Vec::new())))),
            );
            assert!(
                src.allows_branch_update("o", "r").await.is_err(),
                "{out:?} is not a boolean and must not be read as one"
            );
        }
        let src = GH::new(
            "@symphony",
            Some(run_failing("HTTP 403", Arc::new(Mutex::new(Vec::new())))),
        );
        let err = src
            .allows_branch_update("o", "r")
            .await
            .expect_err("403 is an error");
        assert!(err.to_string().contains("HTTP 403"), "{err}");
    }

    /// An incomplete coordinate spawns no process here either.
    #[tokio::test]
    async fn allows_branch_update_refuses_an_incomplete_coordinate() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new("@symphony", Some(run_recording("true", Arc::clone(&seen))));
        for (owner, repo) in [("", "r"), ("o", "")] {
            assert!(src.allows_branch_update(owner, repo).await.is_err());
        }
        assert!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "no gh process should have been spawned"
        );
    }

    // STUDIO-811: the enrichment's bound on a `gh` call must be REAL. The runner is synchronous, so
    // calling it inline made `summons_since` a future with no yield point, and a future that never
    // yields cannot be cancelled — `ghenrich`'s `tokio::time::timeout` had no poll at which to fire,
    // and the control task driving it stalled for as long as `gh` took. That is what let six repos'
    // worth of sequential `gh` calls hold the poll path past its own poll interval. With the call
    // handed to the blocking pool the timeout fires on schedule, which is what the poll path's
    // per-tick enrichment budget is built on.
    #[tokio::test]
    async fn a_blocking_gh_call_can_be_timed_out() {
        // Blocks its thread for far longer than the timeout below — a stalled `gh`, in miniature.
        let run: RunFn = Box::new(|_args| {
            std::thread::sleep(std::time::Duration::from_millis(400));
            Ok(b"[[]]".to_vec())
        });
        let src = GH::new("@symphony", Some(run));

        let started = std::time::Instant::now();
        let out = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            src.summons_since("o", "r", utc(2026, 8, 24, 21, 43, 53)),
        )
        .await;
        let elapsed = started.elapsed();

        assert!(out.is_err(), "the timeout must fire, not wait out the call");
        assert!(
            elapsed < std::time::Duration::from_millis(300),
            "the caller must be released at its own deadline, waited {elapsed:?}"
        );
    }

    // --- PrDiffSource / PrChecksSource (STUDIO-749) ------------------------------------------

    /// The argv IS the contract, and `--color never` is the load-bearing half of it: `gh`
    /// colorizes on a tty, and ANSI escapes in this answer would reach a browser as content.
    #[tokio::test]
    async fn pr_diff_asks_gh_for_an_uncolored_diff() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_recording(
                "diff --git a/x.rs b/x.rs\n@@ -1 +1 @@\n-a\n+b\n",
                Arc::clone(&seen),
            )),
        );

        let got = src.pr_diff("o", "r", 64).await.expect("diff");

        assert_eq!(got.patch, "diff --git a/x.rs b/x.rs\n@@ -1 +1 @@\n-a\n+b\n");
        assert!(!got.truncated);
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            vec!["pr diff 64 --repo o/r --color never".to_string()],
            "exactly one gh call, and exactly these arguments"
        );
    }

    /// A patch past the cap is CUT rather than refused, the cut is reported, and it lands on a
    /// line boundary — the console classifies this text line by line, so half a `@@` header would
    /// be a wrong answer where a short one is merely a short one.
    #[tokio::test]
    async fn pr_diff_truncates_on_a_whole_line_and_says_so() {
        // Each line is 64 bytes, so the cap lands well inside the body rather than at its end.
        let line = format!("+{}\n", "x".repeat(62));
        let huge: String = line.repeat(MAX_DIFF_BYTES / line.len() + 64);
        let huge: &'static str = Box::leak(huge.into_boxed_str());
        let src = GH::new(
            "@symphony",
            Some(run_recording(huge, Arc::new(Mutex::new(Vec::new())))),
        );

        let got = src.pr_diff("o", "r", 64).await.expect("diff");

        assert!(got.truncated, "the cut must be reported");
        assert!(got.patch.len() <= MAX_DIFF_BYTES, "{}", got.patch.len());
        assert!(
            got.patch.ends_with('\n'),
            "the cut must land after a whole line, not inside one"
        );
        assert!(
            got.patch.lines().all(|l| l.len() == 63),
            "no line may be cut in half"
        );
    }

    /// A patch whose bytes are not valid UTF-8 is still the change an operator wants to read, so
    /// it is decoded lossily rather than refused — and the cap's char-boundary back-off must not
    /// panic on it.
    #[tokio::test]
    async fn pr_diff_decodes_a_patch_lossily() {
        let src = GH::new(
            "@symphony",
            Some(Box::new(|_: &[&str]| Ok(b"+\xff\xfe\n".to_vec()))),
        );
        let got = src.pr_diff("o", "r", 1).await.expect("diff");
        assert!(got.patch.starts_with('+'), "{:?}", got.patch);
        assert!(!got.truncated);
    }

    /// An incomplete coordinate spawns no process and is an error — [`MergeStateSource`]'s rule:
    /// this seam is reached only past resolution, so half a coordinate is a caller bug, and an
    /// empty patch would read as "this run changed nothing".
    #[tokio::test]
    async fn pr_diff_refuses_an_incomplete_coordinate_without_asking_github() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new("@symphony", Some(run_recording("", Arc::clone(&seen))));
        for (owner, repo, n) in [("", "r", 1), ("o", "", 1), ("o", "r", 0), ("o", "r", -3)] {
            assert!(
                src.pr_diff(owner, repo, n).await.is_err(),
                "{owner}/{repo}#{n} should be refused"
            );
        }
        assert!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "no gh process should have been spawned"
        );
    }

    /// The rollup is heterogeneous, and both of GitHub's spellings are read: a `CheckRun` names
    /// itself with `name` and reports `conclusion`, an older `StatusContext` uses `context` and
    /// `state`. `conclusion` must win over `status`, or every failed check would read `COMPLETED`.
    #[tokio::test]
    async fn pr_checks_reads_both_of_githubs_rollup_shapes() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_recording(
                r#"{"statusCheckRollup":[
                    {"__typename":"CheckRun","name":"test","status":"COMPLETED","conclusion":"failure"},
                    {"__typename":"CheckRun","name":"web","status":"in_progress","conclusion":null},
                    {"__typename":"StatusContext","context":"ci/legacy","state":"success"}
                ]}"#,
                Arc::clone(&seen),
            )),
        );

        let got = src.pr_checks("o", "r", 64).await.expect("checks");

        assert_eq!(
            got,
            vec![
                CheckRun {
                    name: "test".to_string(),
                    state: "FAILURE".to_string()
                },
                CheckRun {
                    name: "web".to_string(),
                    state: "IN_PROGRESS".to_string()
                },
                CheckRun {
                    name: "ci/legacy".to_string(),
                    state: "SUCCESS".to_string()
                },
            ]
        );
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            vec!["pr view 64 --repo o/r --json statusCheckRollup".to_string()],
            "exactly one gh call, and exactly these arguments"
        );
    }

    /// A pull request with no checks configured answers `null`, and that is a TRUE answer rather
    /// than a failure. A nameless entry is dropped, because a row an operator cannot read or look
    /// up is worse than no row.
    #[tokio::test]
    async fn pr_checks_treats_an_absent_rollup_as_no_checks() {
        for body in [
            "{}",
            r#"{"statusCheckRollup":null}"#,
            r#"{"statusCheckRollup":[]}"#,
            r#"{"statusCheckRollup":[{"state":"SUCCESS"},{"name":"  ","state":"SUCCESS"}]}"#,
        ] {
            let src = GH::new(
                "@symphony",
                Some(run_recording(body, Arc::new(Mutex::new(Vec::new())))),
            );
            assert_eq!(
                src.pr_checks("o", "r", 1).await.expect("checks"),
                Vec::new(),
                "body {body}"
            );
        }
    }

    /// A `gh` that failed, or answered something that is not JSON, is an ERROR carrying its own
    /// words — never an empty checks list, which the console would render as "nothing ran".
    #[tokio::test]
    async fn pr_checks_reports_a_failed_lookup_rather_than_an_empty_list() {
        let src = GH::new(
            "@symphony",
            Some(Box::new(|_: &[&str]| Err("HTTP 502".into()))),
        );
        let err = src.pr_checks("o", "r", 1).await.expect_err("an error");
        assert!(err.to_string().contains("HTTP 502"), "{err}");

        let src = GH::new(
            "@symphony",
            Some(run_recording("not json", Arc::new(Mutex::new(Vec::new())))),
        );
        assert!(src.pr_checks("o", "r", 1).await.is_err());
    }

    /// The read seams spawn nothing at an impossible coordinate — the same rule, asserted for
    /// checks too so neither drifts.
    #[tokio::test]
    async fn pr_checks_refuses_an_incomplete_coordinate_without_asking_github() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new("@symphony", Some(run_recording("", Arc::clone(&seen))));
        for (owner, repo, n) in [("", "r", 1), ("o", "", 1), ("o", "r", 0)] {
            assert!(src.pr_checks(owner, repo, n).await.is_err());
        }
        assert!(seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    }

    // --- the manager run's pull-request reads (STUDIO-1014 §4.4) --------------------------------

    #[tokio::test]
    async fn manager_pr_reads_head_base_state_and_checks() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_recording(
                r#"{"headRefOid":"abc123","baseRefName":"main","state":"OPEN","isDraft":false,
                    "mergeable":"MERGEABLE","mergeStateStatus":"CLEAN",
                    "statusCheckRollup":[{"name":"ci","conclusion":"SUCCESS"}]}"#,
                Arc::clone(&seen),
            )),
        );
        let got = src.manager_pr("o", "r", 64).await.expect("pr");
        assert_eq!(got["head"], "abc123");
        assert_eq!(got["base"], "main");
        assert_eq!(got["state"], "OPEN");
        assert_eq!(got["draft"], false);
        assert_eq!(got["mergeable"], "MERGEABLE");
        assert_eq!(got["merge_state"], "CLEAN");
        assert_eq!(got["checks"][0]["name"], "ci");
        assert_eq!(got["checks"][0]["state"], "SUCCESS");
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            vec![
                "pr view 64 --repo o/r --json \
                 headRefOid,baseRefName,state,isDraft,mergeable,mergeStateStatus,statusCheckRollup"
                    .to_string()
            ]
        );
    }

    /// A manager read spawns nothing at an impossible coordinate, and a failed `gh` is an error
    /// rather than a false "nothing there".
    #[tokio::test]
    async fn manager_pr_refuses_a_bad_coordinate_and_reports_a_failed_lookup() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new("@symphony", Some(run_recording("{}", Arc::clone(&seen))));
        for (owner, repo, n) in [("", "r", 1), ("o", "", 1), ("o", "r", 0)] {
            assert!(src.manager_pr(owner, repo, n).await.is_err());
        }
        assert!(seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty());

        let failing = GH::new(
            "@symphony",
            Some(Box::new(|_: &[&str]| Err("HTTP 502".into()))),
        );
        let err = failing.manager_pr("o", "r", 1).await.expect_err("an error");
        assert!(err.to_string().contains("HTTP 502"), "{err}");
    }

    /// `manager_pr_activity` keeps only entries created after `since`; an empty `since` keeps all.
    #[tokio::test]
    async fn manager_pr_activity_filters_by_timestamp() {
        let body = r#"{
            "comments":[
                {"createdAt":"2026-06-25T16:00:00Z","body":"old"},
                {"createdAt":"2026-06-25T17:30:00Z","body":"new"}
            ],
            "reviews":[{"createdAt":"2026-06-25T17:45:00Z","state":"APPROVED"}]
        }"#;
        let src = GH::new(
            "@symphony",
            Some(run_recording(body, Arc::new(Mutex::new(Vec::new())))),
        );
        let got = src
            .manager_pr_activity("o", "r", 7, "2026-06-25T17:00:00Z")
            .await
            .expect("activity");
        assert_eq!(got["comments"].as_array().unwrap().len(), 1);
        assert_eq!(got["comments"][0]["body"], "new");
        assert_eq!(got["reviews"].as_array().unwrap().len(), 1);
        assert_eq!(got["truncated"], false);

        let all = src.manager_pr_activity("o", "r", 7, "").await.expect("all");
        assert_eq!(all["comments"].as_array().unwrap().len(), 2);
    }

    /// `manager_pr_commits` returns the commits AFTER the named sha (oldest first); an unknown sha
    /// yields all rather than a false "none".
    #[tokio::test]
    async fn manager_pr_commits_slices_after_the_given_sha() {
        let body = r#"{"commits":[
            {"oid":"1111","messageHeadline":"first","messageBody":"","committedDate":"d1"},
            {"oid":"2222","messageHeadline":"second","messageBody":"","committedDate":"d2"},
            {"oid":"3333","messageHeadline":"third","messageBody":"","committedDate":"d3"}
        ]}"#;
        let src = GH::new(
            "@symphony",
            Some(run_recording(body, Arc::new(Mutex::new(Vec::new())))),
        );
        let after = src
            .manager_pr_commits("o", "r", 7, "1111")
            .await
            .expect("after");
        let oids: Vec<&str> = after["commits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["oid"].as_str().unwrap())
            .collect();
        assert_eq!(oids, vec!["2222", "3333"]);

        // A sha the list does not name yields ALL commits, never an empty page.
        let unknown = src
            .manager_pr_commits("o", "r", 7, "deadbeef")
            .await
            .expect("unknown");
        assert_eq!(unknown["commits"].as_array().unwrap().len(), 3);
    }

    /// STUDIO-829: every `gh` exec in this module reaches the subprocess through
    /// [`GH::run_off_task`], and this test is what keeps it that way.
    ///
    /// The property is architectural rather than behavioural, which is why it is asserted on
    /// source. An inline `(self.<runner>)(…)` call compiles, passes every other test in this file,
    /// and silently reintroduces the defect STUDIO-811 fixed for one call site: [`RunFn`] is
    /// synchronous, so a future that calls it inline has no await point, holds a tokio WORKER
    /// thread — not merely its own task — for the whole round-trip, and cannot be cancelled by any
    /// `tokio::time::timeout` placed around it. Seven of this module's eight `gh` seams were that
    /// shape until STUDIO-829. Nothing observable at run time distinguishes the two, so the check
    /// is on this module's own text, exactly as
    /// `runmerge::the_resolve_half_is_never_handed_the_merge_seam` is on its.
    #[test]
    fn every_gh_exec_goes_through_the_blocking_pool() {
        let src = include_str!("ghsummons.rs");
        // Assembled at run time so this test's own source is not itself an occurrence of the thing
        // it forbids.
        let field: String = ["self", ".", "run"].concat();
        // A `run_off_task` CALL names the same prefix but reaches the helper rather than past it
        // to the runner, so it is not an occurrence. Every other way of naming the field is — an
        // inline call, an `Arc::clone` of it, a borrow bound to a local.
        let uses: Vec<usize> = src
            .match_indices(field.as_str())
            .map(|(at, _)| at)
            .filter(|&at| !src[at + field.len()..].starts_with("_off_task"))
            .collect();

        let start = src
            .find("async fn run_off_task(")
            .expect("the blocking-pool helper is still called run_off_task");
        let end = start
            + src[start..]
                .find("\n    }")
                .expect("run_off_task is still a braced method inside an impl block");

        assert_eq!(
            uses.len(),
            1,
            "the `gh` runner is named {} times in ghsummons; it must be reached ONLY from \
             run_off_task, or the exec blocks a tokio worker thread and no timeout around it can \
             ever fire (STUDIO-829)",
            uses.len()
        );
        assert!(
            (start..end).contains(&uses[0]),
            "the `gh` runner is named at byte {}, outside run_off_task ({start}..{end}); route \
             that exec through the blocking-pool helper instead (STUDIO-829)",
            uses[0]
        );
    }

    /// A `gh` that never answers releases its caller at the bound instead of parking the task
    /// forever (STUDIO-829).
    ///
    /// The seam under test is [`MergeSource::merge_pr`] deliberately: it is the one an OPERATOR
    /// triggers by clicking Merge in the console, it runs on the HTTP request's own task, and it
    /// had no bound of any kind before this ticket — `runmerge` places no `tokio::time::timeout`
    /// around it, and one placed there would not have fired anyway while the exec was inline.
    ///
    /// The assertion is deliberately narrow: an ERROR, and one that arrives *before* the runner
    /// answers. A test that merely accepted *some* error would have passed before this ticket too,
    /// because every seam here already turns a `gh` failure into one. What is new is that the
    /// caller is released while `gh` is still running.
    #[tokio::test]
    async fn a_gh_that_never_answers_releases_its_caller_at_the_bound() {
        // Stands in for a hung `gh`: it holds its thread until the assertions below let it go, so
        // "the call returned" can only mean the bound fired.
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate = Arc::clone(&released);
        let run: RunFn = Box::new(move |_args| {
            while !gate.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(b"merged".to_vec())
        });
        let bound = std::time::Duration::from_millis(200);
        let src = GH::new("@symphony", Some(run)).with_exec_timeout(bound);

        let started = std::time::Instant::now();
        let got = src
            .merge_pr("o", "r", 64, MergeMethod::Squash, true, None)
            .await;
        let waited = started.elapsed();
        // Released BEFORE the assertions, not after: a panic here with the runner still spinning
        // would leave a blocking-pool thread that never returns, and dropping the test runtime
        // waits for it — so a regression would hang the suite instead of reporting a failure.
        released.store(true, Ordering::SeqCst);

        let err = got.expect_err("a gh that never answers must not be waited on forever");
        assert!(
            waited < std::time::Duration::from_secs(5),
            "the caller must be released at its own deadline ({bound:?}), waited {waited:?}"
        );
        assert!(
            err.to_string().contains("timed out"),
            "the failure must name the bound rather than look like a gh error: {err}"
        );
    }

    /// The bound is real on the READ half of the same operator click too, and a timed-out
    /// [`PrStateSource::pr_state`] is an ERROR rather than [`PrLookup::Gone`].
    ///
    /// That second half is the one worth pinning: `pr_state` maps a not-found `gh` failure to
    /// `Gone`, which RETIRES a watched pull request. A bound whose message drifted into
    /// [`is_gone_message`]'s vocabulary would silently stop watching every pull request during a
    /// GitHub outage.
    #[tokio::test]
    async fn a_timed_out_lookup_is_never_read_as_a_retired_pull_request() {
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate = Arc::clone(&released);
        let run: RunFn = Box::new(move |_args| {
            while !gate.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(b"{}".to_vec())
        });
        let src = GH::new("@symphony", Some(run))
            .with_exec_timeout(std::time::Duration::from_millis(200));

        let got = src.pr_state("o", "r", 64, &HeadAllowlist::none()).await;
        released.store(true, Ordering::SeqCst);

        let err = got.expect_err("a bound that fired is not an answer about the pull request");
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(
            !is_gone_message(&err.to_string()),
            "a timed-out lookup must never retire a watched pull request: {err}"
        );
    }

    /// Every `GH` the daemon builds carries [`GH_EXEC_TIMEOUT`]; the short bound above is a test
    /// affordance and never the shipped policy.
    #[test]
    fn the_shipped_exec_bound_is_the_named_constant() {
        assert_eq!(GH::new("@symphony", None).exec_timeout, GH_EXEC_TIMEOUT);
    }

    // ── STUDIO-959: the delta round's two reads ─────────────────────────────────────────────────

    /// GitHub's `compare` status maps onto the ancestor question, and the argv is pinned: a wrong
    /// path is a silently-failing ancestry check that sends every round full.
    #[tokio::test]
    async fn is_ancestor_maps_the_compare_status() {
        let cases = [
            ("ahead", Some(true)),
            ("identical", Some(true)),
            ("behind", Some(false)),
            ("diverged", Some(false)),
        ];
        for (status, want) in cases {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&seen);
            let body = format!(r#"{{"status":"{status}"}}"#);
            let run: RunFn = Box::new(move |args: &[&str]| {
                sink.lock().expect("argv lock").push(args.join(" "));
                Ok(body.clone().into_bytes())
            });
            let src = GH::new("@symphony", Some(run));
            let got = src
                .is_ancestor("o", "r", "base1", "head2")
                .await
                .expect("the compare answered");
            assert_eq!(got, want.expect("a recognised status"), "status {status}");
            assert_eq!(
                seen.lock().expect("argv lock").as_slice(),
                ["api repos/o/r/compare/base1...head2".to_string()],
                "the compare is read at the pinned path"
            );
        }
    }

    /// Only `ahead`/`behind`/`diverged`/`identical` answer the question; anything else — including a
    /// body with no status at all — is an ERROR, never a silent `false`. Reading an unrecognised
    /// body as "rebased" would send every round full on a parse regression and hide the delta path.
    #[tokio::test]
    async fn is_ancestor_errors_on_an_unrecognised_status() {
        let run: RunFn = Box::new(|_args| Ok(br#"{"status":"mystery"}"#.to_vec()));
        let src = GH::new("@symphony", Some(run));
        assert!(src.is_ancestor("o", "r", "a", "b").await.is_err());

        let run: RunFn = Box::new(|_args| Ok(b"{}".to_vec()));
        let src = GH::new("@symphony", Some(run));
        assert!(src.is_ancestor("o", "r", "a", "b").await.is_err());
    }

    #[tokio::test]
    async fn is_ancestor_propagates_a_failed_read() {
        let run: RunFn = Box::new(|_args| Err("gh: 404".into()));
        let src = GH::new("@symphony", Some(run));
        assert!(src.is_ancestor("o", "r", "a", "b").await.is_err());
    }

    /// Both comment endpoints are read, empty bodies are skipped, and the list comes back oldest
    /// first (the API answers newest first and the round should read it as it happened).
    ///
    /// The argv is pinned in full, like `is_ancestor_maps_the_compare_status`: the repository-wide
    /// `repos/{o}/{r}/issues/comments` list is the shape `SummonSource` wants, and handing a delta
    /// round comments from OTHER pull requests is a defect no assertion on the returned bodies can
    /// see (STUDIO-959, alice's round-1 blocker).
    #[tokio::test]
    async fn prior_findings_reads_both_endpoints_and_orders_them() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let run: RunFn = Box::new(move |args: &[&str]| {
            counter.fetch_add(1, Ordering::SeqCst);
            sink.lock().expect("argv lock").push(args.join(" "));
            let ep = args.last().copied().unwrap_or_default();
            let body = if ep.contains("/issues/12/comments") {
                r#"[[{"body":"newer issue finding","created_at":"2026-09-20T12:00:00Z"},{"body":"   "}]]"#
            } else {
                r#"[[{"body":"older review finding","created_at":"2026-09-20T09:00:00Z"}]]"#
            };
            Ok(body.as_bytes().to_vec())
        });
        let src = GH::new("@symphony", Some(run));
        let got = src
            .prior_findings("o", "r", 12)
            .await
            .expect("both endpoints answered");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "exactly one read per comment endpoint"
        );
        assert_eq!(
            got.bodies,
            vec!["older review finding", "newer issue finding"]
        );
        assert!(!got.clipped, "a short thread is delivered whole");
        let argv = seen.lock().expect("argv lock").clone();
        assert_eq!(
            argv,
            [
                format!(
                    "api --paginate --slurp repos/o/r/issues/12/comments?per_page={DELTA_FINDINGS_PAGE}"
                ),
                format!(
                    "api --paginate --slurp repos/o/r/pulls/12/comments?per_page={DELTA_FINDINGS_PAGE}"
                ),
            ],
            "the comments are read at the pull request's OWN endpoints, paged and unsorted \
             (the per-issue endpoint ignores sort/direction, so the newest is selected in code)"
        );
    }

    /// The per-issue endpoint answers in ASCENDING order and applies only `per_page`/`page`, so a
    /// round that trusts a `direction=desc` query is handed the OLDEST page. This fake models that
    /// documented behaviour — it returns the first `per_page` comments of an ascending 86-comment
    /// thread, wrapped for `--slurp` — and asserts the round still comes away with the newest 20.
    ///
    /// What this pins is the IN-CODE selection, not `DELTA_FINDINGS_PAGE`. The code under test now
    /// sends `--paginate`, and real `gh` follows the Link headers, so even a reverted
    /// `per_page={MAX_DELTA_FINDINGS}&sort=created&direction=desc` query would come back with all 86
    /// comments and the newest would still win — `--paginate` alone closed alice's round-2 defect,
    /// and the page size is a request-count optimisation. The guard that actually matters is the
    /// `sort_by`/`truncate`/`reverse` below, which THIS fake cannot page past (it honours `per_page`
    /// and returns exactly one ascending page), so removing that selection reds this test even
    /// though the literal is not load-bearing for correctness.
    #[tokio::test]
    async fn prior_findings_takes_the_newest_page_of_an_ascending_thread() {
        // 86 comments, ascending, one minute apart. The last is the newest.
        let all: Vec<String> = (0..86)
            .map(|i| {
                format!(
                    r#"{{"body":"finding-{i:02}","created_at":"2026-09-20T{:02}:{:02}:00Z"}}"#,
                    i / 60,
                    i % 60
                )
            })
            .collect();
        let newest = "finding-85";
        let oldest = "finding-00";
        let run: RunFn = Box::new(move |args: &[&str]| {
            let ep = args.last().copied().unwrap_or_default();
            if !ep.contains("/issues/12/comments") {
                return Ok(b"[]".to_vec());
            }
            // Model the endpoint: honour `per_page` (first N of the ascending list), ignore
            // `sort`/`direction` entirely, and wrap the single page for `--slurp`.
            let per_page: usize = ep
                .split("per_page=")
                .nth(1)
                .and_then(|s| s.split('&').next())
                .and_then(|s| s.parse().ok())
                .unwrap_or(30);
            let page: Vec<String> = all.iter().take(per_page).cloned().collect();
            // `--slurp` wraps all pages as `[[page1…],…]`, even for a single page.
            Ok(format!("[[{}]]", page.join(",")).into_bytes())
        });
        let src = GH::new("@symphony", Some(run));
        let got = src.prior_findings("o", "r", 12).await.expect("answered");
        assert_eq!(got.bodies.len(), MAX_DELTA_FINDINGS);
        assert_eq!(got.bodies.last().map(String::as_str), Some(newest));
        assert!(
            !got.bodies.iter().any(|c| c == oldest),
            "the oldest page must not be what a delta round is handed"
        );
    }

    /// THE pin for jimmy's round-4 blocker: a single long comment is handed over WHOLE, tail
    /// included. A real review comment puts its verdict first and its smaller findings LAST, so a
    /// per-comment head-clip silently deleted the findings the round is ordered to confirm. A
    /// 9,000-char body (alice's own round-3 review is 9,518) must arrive complete.
    ///
    /// Mutation: reintroduce a per-comment cap below 9,000 and the `tail` assertion reds.
    #[tokio::test]
    async fn prior_findings_delivers_a_long_comment_whole() {
        let tail = "⚪ Minor: the last finding, which a head-clip would delete";
        let mut long = "x".repeat(9_000 - tail.chars().count());
        long.push_str(tail);
        let body = serde_json::json!([[{ "body": long }]]).to_string();
        let run: RunFn = Box::new(move |args: &[&str]| {
            let ep = args.last().copied().unwrap_or_default();
            if ep.contains("/issues/12/comments") {
                Ok(body.clone().into_bytes())
            } else {
                Ok(b"[]".to_vec())
            }
        });
        let src = GH::new("@symphony", Some(run));
        let got = src.prior_findings("o", "r", 12).await.expect("answered");
        assert_eq!(got.bodies.len(), 1);
        assert!(
            !got.clipped,
            "a 9,000-char comment fits well inside the list budget, so nothing is cut"
        );
        assert!(
            got.bodies[0].ends_with(tail),
            "the whole comment, tail included, must reach the round"
        );
        assert!(!got.bodies[0].ends_with('…'), "nothing was truncated");
    }

    /// The budget is spent on the LIST, not on each comment: the newest comments are taken whole
    /// until the total is spent, then the walk stops — fewer complete comments instead of many
    /// fragments. Nothing that fits is clipped, and the total stays inside the budget.
    #[tokio::test]
    async fn prior_findings_spends_the_budget_on_the_list_not_each_comment() {
        // 30 comments of 3,000 chars each = 90,000, more than the 40,000 budget. Bodies are
        // distinguishable so the newest retained one can be named.
        let all: Vec<String> = (0..30)
            .map(|i| {
                let body = format!("body-{i:02}-{}", "y".repeat(2_990));
                format!(
                    r#"{{"body":{},"created_at":"2026-09-20T{:02}:00:00Z"}}"#,
                    serde_json::to_string(&body).expect("encode"),
                    i
                )
            })
            .collect();
        let run: RunFn = Box::new(move |args: &[&str]| {
            let ep = args.last().copied().unwrap_or_default();
            if ep.contains("/issues/12/comments") {
                // The endpoint answers oldest-first; the code selects the newest.
                Ok(format!("[[{}]]", all.join(",")).into_bytes())
            } else {
                Ok(b"[]".to_vec())
            }
        });
        let src = GH::new("@symphony", Some(run));
        let got = src.prior_findings("o", "r", 12).await.expect("answered");
        assert!(!got.clipped, "the newest body fits the whole budget");
        assert!(
            got.bodies.len() < MAX_DELTA_FINDINGS,
            "the budget, not the count cap, is what binds here"
        );
        let total: usize = got.bodies.iter().map(|b| b.chars().count()).sum();
        assert!(
            total <= MAX_DELTA_FINDINGS_CHARS,
            "the list as a whole must fit the budget: {total}"
        );
        assert!(
            got.bodies.iter().all(|b| !b.ends_with('…')),
            "every retained comment is complete"
        );
        assert!(
            got.bodies
                .last()
                .map(|b| b.starts_with("body-29"))
                .unwrap_or(false),
            "the NEWEST comment must survive the budget"
        );
    }

    /// The one comment that can be clipped: the newest body is larger than the whole list budget.
    /// Dropping it would hand the round no findings at all, so its head is kept and `clipped` says
    /// so, in a form the description renders as host-written words.
    #[tokio::test]
    async fn prior_findings_clips_only_a_body_larger_than_the_whole_budget() {
        let long = "é".repeat(MAX_DELTA_FINDINGS_CHARS + 50);
        let body = serde_json::json!([[{ "body": long }]]).to_string();
        let run: RunFn = Box::new(move |args: &[&str]| {
            let ep = args.last().copied().unwrap_or_default();
            if ep.contains("/issues/12/comments") {
                Ok(body.clone().into_bytes())
            } else {
                Ok(b"[]".to_vec())
            }
        });
        let src = GH::new("@symphony", Some(run));
        let got = src.prior_findings("o", "r", 12).await.expect("answered");
        assert_eq!(got.bodies.len(), 1);
        assert!(got.clipped, "an over-budget body must be flagged as cut");
        assert_eq!(
            got.bodies[0].chars().count(),
            MAX_DELTA_FINDINGS_CHARS + 1,
            "the clipped body is the budget plus the ellipsis, counted in chars"
        );
        assert!(got.bodies[0].ends_with('…'));
    }

    /// If EITHER endpoint fails, the read fails: half a findings list is exactly the "verify a list
    /// you do not have" failure the round exists to avoid, and the caller must fall back to full.
    #[tokio::test]
    async fn prior_findings_fails_when_one_endpoint_fails() {
        let run: RunFn = Box::new(|args: &[&str]| {
            let ep = args.last().copied().unwrap_or_default();
            if ep.contains("/pulls/12/comments") {
                return Err("gh: boom".into());
            }
            Ok(b"[]".to_vec())
        });
        let src = GH::new("@symphony", Some(run));
        assert!(src.prior_findings("o", "r", 12).await.is_err());
    }
    // --- ReviewDiffSource (STUDIO-960) --------------------------------------------------------

    /// The base-ref read asks the one endpoint that names a pull request's target branch, and the
    /// argv is pinned: a wrong path is a silently-failing comparison that arms a full round forever.
    #[tokio::test]
    async fn pr_base_ref_reads_the_pull_requests_target_branch() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new(
            "@symphony",
            Some(run_recording("main\n", Arc::clone(&seen))),
        );

        let got = src.pr_base_ref("o", "r", 64).await.expect("base ref");

        assert_eq!(got, "main");
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            vec!["api repos/o/r/pulls/64 --jq .base.ref".to_string()],
            "exactly one gh call, and exactly these arguments"
        );
    }

    /// An empty answer is an ERROR, never a default: `compare/...<sha>` with no base would compare
    /// against the wrong thing, and the caller must degrade to a normal round rather than act on it.
    #[tokio::test]
    async fn pr_base_ref_refuses_an_empty_answer() {
        let src = GH::new(
            "@symphony",
            Some(run_recording("  \n", Arc::new(Mutex::new(Vec::new())))),
        );
        assert!(src.pr_base_ref("o", "r", 64).await.is_err());
    }

    /// The fingerprint is over the files alone, and it is ORDER-INDEPENDENT: GitHub's `files` array
    /// order is not a contract, so the same change delivered in a different order must compare
    /// equal. A head move that reorders nothing of the diff is not a change.
    #[tokio::test]
    async fn merge_base_patch_is_order_independent_and_patch_sensitive() {
        let one = r#"{"files":[
            {"filename":"a.rs","status":"modified","patch":"@@ -1 +1 @@\n-a\n+b\n"},
            {"filename":"b.rs","status":"added","patch":"@@ -0,0 +1 @@\n+x\n"}
        ]}"#;
        let reordered = r#"{"files":[
            {"filename":"b.rs","status":"added","patch":"@@ -0,0 +1 @@\n+x\n"},
            {"filename":"a.rs","status":"modified","patch":"@@ -1 +1 @@\n-a\n+b\n"}
        ]}"#;
        let changed = r#"{"files":[
            {"filename":"a.rs","status":"modified","patch":"@@ -1 +1 @@\n-a\n+CONFLICT\n"},
            {"filename":"b.rs","status":"added","patch":"@@ -0,0 +1 @@\n+x\n"}
        ]}"#;

        let patch = |body: &'static str| async move {
            GH::new(
                "@symphony",
                Some(run_recording(body, Arc::new(Mutex::new(Vec::new())))),
            )
            .merge_base_patch("o", "r", "main", "sha1")
            .await
            .expect("compare")
        };

        let a = patch(one).await;
        let b = patch(reordered).await;
        let c = patch(changed).await;
        assert_eq!(a, b, "the same diff in another order is the same diff");
        assert_ne!(a, c, "a resolved conflict is a DIFFERENT diff");
    }

    /// A file with no `patch` (binary, or a diff GitHub will not render) is an ERROR rather than a
    /// quietly shorter fingerprint — the one shape that could let a real change to that file compare
    /// equal and skip its review.
    #[tokio::test]
    async fn merge_base_patch_refuses_a_file_with_no_patch() {
        let src = GH::new(
            "@symphony",
            Some(run_recording(
                r#"{"files":[{"filename":"logo.png","status":"modified"}]}"#,
                Arc::new(Mutex::new(Vec::new())),
            )),
        );
        let err = src
            .merge_base_patch("o", "r", "main", "sha1")
            .await
            .expect_err("a missing patch is not provable");
        assert!(err.to_string().contains("logo.png"), "{err}");
    }

    /// A compare at GitHub's file cap is REFUSED: the API drops the files past it with no flag, so a
    /// fingerprint could match while the real change sits in a file nobody enumerated.
    #[tokio::test]
    async fn merge_base_patch_refuses_a_truncated_compare() {
        let files: Vec<serde_json::Value> = (0..MAX_COMPARE_FILES)
            .map(|i| {
                serde_json::json!({
                    "filename": format!("f{i}.rs"),
                    "status": "modified",
                    "patch": "@@ -1 +1 @@\n-a\n+b\n",
                })
            })
            .collect();
        let body = serde_json::json!({ "files": files }).to_string();
        let run: RunFn = Box::new(move |_args| Ok(body.clone().into_bytes()));
        let src = GH::new("@symphony", Some(run));

        assert!(
            src.merge_base_patch("o", "r", "main", "sha1")
                .await
                .is_err()
        );
    }

    /// An incomplete coordinate spawns no process, for [`PrDiffSource::pr_diff`]'s reason: the seam
    /// is reached only past resolution, so half a coordinate is a caller bug.
    #[tokio::test]
    async fn merge_base_patch_refuses_an_incomplete_coordinate_without_asking_github() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let src = GH::new("@symphony", Some(run_recording("{}", Arc::clone(&seen))));
        for (owner, repo, base, sha) in [
            ("", "r", "main", "s"),
            ("o", "", "main", "s"),
            ("o", "r", "", "s"),
            ("o", "r", "main", ""),
        ] {
            assert!(
                src.merge_base_patch(owner, repo, base, sha).await.is_err(),
                "{owner}/{repo} {base}...{sha} should be refused"
            );
        }
        assert!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "no gh process should have been spawned"
        );
    }

    /// **STUDIO-977.** The patch-id normalization drops exactly what `git patch-id --stable`
    /// drops — the `index` blob line and the hunk line ranges — and nothing else. Two fingerprints
    /// that differ only in those compare equal; a changed line does not, and neither does an extra
    /// file, because the file identity is kept.
    ///
    /// MUTATION: make `stable_patch_id` the identity function and the `same_change(old, head)`
    /// assertion reds.
    #[test]
    fn a_base_merge_is_the_same_patch_id_but_a_real_change_is_not() {
        // The REAL shape GitHub's compare sends: `files[].patch` has no `index` line, it starts at
        // `@@` (checked against `compare/main...d17d0b7`). The base move rewrites the ranges.
        let old =
            "src/lib.rs\u{0}modified\u{0}@@ -10,7 +10,7 @@ fn f() {\n ctx\n-old\n+new\n ctx\n\u{0}";
        let head =
            "src/lib.rs\u{0}modified\u{0}@@ -42,7 +42,7 @@ fn f() {\n ctx\n-old\n+new\n ctx\n\u{0}";
        // A raw `git diff` shape too, so the `index` drop (correct patch-id semantics, though
        // production-dead because GitHub never sends the line) stays pinned.
        let git_old = "f.rs\u{0}modified\u{0}index 47ae5b0..aaa1111 100644\n\
                       @@ -10,7 +10,7 @@ fn f() {\n ctx\n-old\n+new\n ctx\n\u{0}";
        let git_head = "f.rs\u{0}modified\u{0}index 1212783..bbb2222 100644\n\
                        @@ -42,7 +42,7 @@ fn f() {\n ctx\n-old\n+new\n ctx\n\u{0}";
        let changed = "src/lib.rs\u{0}modified\u{0}@@ -42,7 +42,7 @@ fn f() {\n ctx\n-old\n+DIFFERENT\n ctx\n\u{0}";
        let extra = format!("{head}g.rs\u{0}added\u{0}@@ -0,0 +1 @@\n+x\n\u{0}");

        assert_ne!(old, head, "the premise: a base move rewrites the ranges");
        assert!(
            same_change(old, head),
            "the same change against a moved base is the same patch-id"
        );
        assert!(
            same_change(git_old, git_head),
            "the index blob line is ignored, and only inside a patch"
        );
        assert!(
            !same_change(old, changed),
            "a changed line is a changed patch-id"
        );
        assert!(
            !same_change(old, &extra),
            "a different file set is a different patch-id"
        );
        // STUDIO-1010: the id is a fixed-size digest, not the whole normalized diff. The diff here
        // is small, so a length assertion alone would not catch a regression to the text form; the
        // content assertion does (the normalized text contains the filename, the digest cannot).
        let id = stable_patch_id(old);
        assert_eq!(id.len(), 64, "the patch-id is a sha256 hex digest");
        assert!(
            id.chars().all(|c| c.is_ascii_hexdigit()),
            "the patch-id is lowercase hex, not diff text: {id}"
        );
        assert!(
            !id.contains("src/lib.rs") && !id.contains("@@"),
            "the patch-id must not carry any of the normalized diff text"
        );
    }

    /// **Sol's round-1 blocker (STUDIO-977).** The fingerprint is a NUL-separated field list, and
    /// only the PATCH field may be normalized. Splitting filenames, statuses and patch lines into
    /// one stream let a filename or status beginning `index ` be dropped as if it were a blob line,
    /// so two changes targeting DIFFERENT files could compare equal and carry an approval onto
    /// changed work. Git permits a filename such as `index old`.
    ///
    /// MUTATION: split the whole fingerprint on `['\n', '\0']` and drop `index `-prefixed segments
    /// (the round-1 shape) and this reds.
    #[test]
    fn distinct_index_prefixed_filenames_never_compare_equal() {
        let a = "index old\u{0}modified\u{0}@@ -1 +1 @@\n-a\n+b\n\u{0}";
        let b = "index new\u{0}modified\u{0}@@ -1 +1 @@\n-a\n+b\n\u{0}";
        assert!(
            !same_change(a, b),
            "a filename beginning `index ` is file identity, not a blob line"
        );
        // A newline in a filename must keep its own boundary too.
        let nl = "weird\nname.rs\u{0}modified\u{0}@@ -1 +1 @@\n-a\n+b\n\u{0}";
        let other = "weird\u{0}name.rs\u{0}@@ -1 +1 @@\n-a\n+b\n\u{0}";
        assert!(
            !same_change(nl, other),
            "a filename with a newline cannot be re-split into fields"
        );
        assert!(same_change(a, a), "and identical fingerprints still match");
    }
}
