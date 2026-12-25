//! `loom-daemon lease co-occupancy <issue>` — refuse to hand back a shared
//! issue worktree that more than one live sweep may be editing at once
//! (rjwalters/kicad-tools#5783).
//!
//! ## The incident
//!
//! kicad-tools issue #5781 was claimed by four independent `/loom:sweep` runs
//! on the SAME host within ~30 minutes. Two of them dispatched Builders into
//! the shared `.loom/worktrees/issue-5781` at the same time: `worktree.sh N`
//! always resolves to the same path whichever sweep asks, and its "worktree
//! already exists and has uncommitted changes -> preserve it" fast path handed
//! the directory back unconditionally. One Builder's in-progress edit leaked
//! into the other's pushed commit (kicad-tools PR #5782).
//!
//! `sweep-lease-publish.sh` now closes most of that at the source: a fresh
//! lease from ANY other (host, sweep) pair on the same issue — same host or
//! not — makes publication exit 4, so the second sweep skips the issue before
//! it ever reaches a worktree. This subcommand is the worktree-layer backstop
//! for what that does not cover: a claim that never went through
//! `sweep-lease-publish.sh` (the daemon's own dispatch-time lease, #6179), a
//! `worktree.sh N` run outside any sweep lifecycle, or the narrow window
//! between two publishes.
//!
//! ## Why "2+ live leases" rather than "self vs. foreign"
//!
//! `worktree.sh` cannot reliably know which sweep it is running for — an
//! in-session Builder subagent's tool-call shell does not inherit the
//! orchestrator's run id, and an operator's manual `worktree.sh N` has none.
//! So this does not compare identities. It looks for the one state that is
//! never legitimate whoever "self" is: TWO OR MORE distinct (host, sweep)
//! pairs each holding a fresh, un-yielded lease on the same issue at once.
//!
//! ## Fail-open, like every other forge probe in the lease subsystem
//!
//! A missing `gh`, a failed or timed-out read, or zero/one live lease all exit
//! `0` — absence of evidence is not evidence of a peer
//! (`defaults/docs/lease-record.md`'s reader contract). Only an observed
//! 2+-live-lease state exits `1`. The read is bounded
//! (`LOOM_WORKTREE_LEASE_GUARD_TIMEOUT`, default 10s) because `worktree.sh`
//! sits on every Builder dispatch's hot path.
//!
//! ## Only trusted authors' records count (#9631)
//!
//! Every row is attributed (a raw REST comment carries its author) and
//! passed through [`TrustPolicy`] before any marker is parsed, exactly like
//! `sweep_registry::guards`' lease reader (#9593/#9548): a lease or
//! lease-yield from an untrusted author reads as absent, and a row with no
//! author at all is untrusted. Otherwise an outsider could post two fresh
//! "leases" to wedge every Builder dispatch on the issue, or a fake yield to
//! excuse a real peer's live lease. Trust fails closed (nothing an
//! unresolved roster cannot vouch for is believed); the verdict itself stays
//! fail-open on a failed read, as above.
//!
//! ## The listing is walked, never trusted to `--paginate` (#17520)
//!
//! `gh api --paginate` follows the response's `rel="next"` link. Answered
//! with none on a full 100-row page while more pages exist (as a forge proxy
//! has been seen to do), it returns page 1 and exits `0`, so a lease record
//! past the 100th comment read as absent and strict Builder admission
//! (`lease ensure --require-ownership`) answered `INDETERMINATE` on every
//! dispatch to such an issue. A `--jq` projection cannot notice: it drops the
//! ordinary comments whose count is the only evidence that a page is full.
//! [`read_rows`] therefore asks for each page by number and judges
//! completeness itself: a page shorter than the page size is the last one, a
//! full one makes the next page required, and a required page that fails, is
//! malformed or times out fails the whole read.
//!
//! ## Why this is Rust and not a `lib/*.sh` helper
//!
//! The kicad-tools fix shipped as a new `lib/worktree-foreign-lease-guard.sh`.
//! Upstream, `worktree.sh` is a `contract` file whose portable
//! shell should not grow, and a new `.sh` cannot be admitted to the shell allowlist
//! as `contract` (`.loom/docs/shell-language-policy.md`). So the logic lives
//! here and `worktree.sh` keeps a one-line reach into it, the same shape as
//! `worktree-lock check-issue` (#8553) directly above it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::comment_trust::TrustPolicy;
use crate::forge_check_claim::{is_lease_record, parse_yield_marker_line};
use crate::forge_pull_listing::{parse_comment_page, MAX_COMMENT_PAGES, PER_PAGE};
use crate::sweep_registry::SweepRegistry;
use anyhow::Result;
use chrono::{DateTime, Utc};

/// The lease-comment row type is the claim guard's (`forge_check_claim`),
/// shared here since #14580 so a record-format change needs one edit.
/// Re-exported crate-locally so `lease ensure` / `lease release` keep their
/// `cli::lease_co_occupancy` paths.
pub(crate) use crate::forge_check_claim::LeaseRow;

/// Set to `1` to proceed despite a detected co-occupancy.
pub(crate) const OVERRIDE_ENV: &str = "WORKTREE_ALLOW_SHARED_LEASE";

/// Bound, in seconds, on the whole comments walk [`read_rows`] makes.
const TIMEOUT_ENV: &str = "LOOM_WORKTREE_LEASE_GUARD_TIMEOUT";
const DEFAULT_TIMEOUT_SECS: u64 = 10;

/// The same TTL knob, and default, `sweep-lease-publish.sh` uses.
const TTL_ENV: &str = "LOOM_LEASE_TTL_MINUTES";
const DEFAULT_TTL_MINUTES: f64 = 15.0;

#[derive(clap::Args)]
pub(crate) struct LeaseCoOccupancyArgs {
    /// The issue whose shared worktree is about to be handed back.
    #[arg(value_name = "ISSUE")]
    pub(crate) issue: u64,

    /// Repo checkout the `gh api` read resolves `{owner}/{repo}` from.
    #[arg(long, default_value = ".")]
    pub(crate) repo: PathBuf,

    /// On refusal, print worktree.sh's `{"success": false, ...}` document on
    /// stdout (for its `--json` contract) instead of human text on stderr.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Every distinct `(host, sweep)` pair holding a lease on the issue that is
/// within `ttl` of `now` and has not posted a matching `loom:lease-yield`
/// (#5331/#6485: a yielded claimant has already stood down).
pub(crate) fn live_pairs(
    rows: &[LeaseRow],
    now: DateTime<Utc>,
    ttl: chrono::Duration,
) -> BTreeSet<(String, String)> {
    let yielded: BTreeSet<(String, String)> = rows
        .iter()
        .filter_map(|r| parse_yield_marker_line(&r.body))
        .collect();
    rows.iter()
        .filter(|r| now.signed_duration_since(r.updated_at) <= ttl)
        .filter_map(|r| SweepRegistry::parse_lease_marker_line(&r.body))
        .filter(|pair| !yielded.contains(pair))
        .collect()
}

/// Read the issue's lease + lease-yield comments written by authors `policy`
/// trusts (#9631); every other row is dropped before its marker is read.
/// `None` on ANY failure — spawn error, nonzero exit, a page that is not a
/// listing of comments, a listing that fills the page budget, or the
/// deadline — which the caller treats as "no evidence" (fail open), never as
/// "no marker". Nothing already read survives a failure: rows from an
/// incomplete walk are never handed back as if they were the whole thread.
///
/// The listing is walked one `?per_page=…&page=N` request at a time (the
/// `forge_pull_listing::pull_comments_cached_as` shape, #17520): the walk
/// stops at the first page shorter than [`PER_PAGE`], and a full page makes
/// the next one required. `timeout` bounds the whole walk.
pub(crate) fn read_rows(
    gh_bin: &Path,
    repo: &Path,
    issue: u64,
    timeout: Duration,
    policy: &TrustPolicy,
) -> Option<Vec<LeaseRow>> {
    Some(
        read_records(gh_bin, repo, issue, timeout, policy)?
            .into_iter()
            .map(|record| record.row)
            .collect(),
    )
}

/// One lease or lease-yield comment as read off the forge: the row every
/// lease reader shares ([`LeaseRow`]) with the forge-assigned comment `id`,
/// which the publisher's claim-order check orders by (#14376). `None` when
/// the listing carries no id for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LeaseRecord {
    pub(crate) id: Option<u64>,
    pub(crate) row: LeaseRow,
}

/// [`read_rows`] keeping each record's comment `id` ([`LeaseRecord`]), for
/// the one reader that orders records: the native lease publisher's strict
/// confirmation (#17628). Same walk, the same trust filter and the same
/// `None`-on-any-failure contract.
pub(crate) fn read_records(
    gh_bin: &Path,
    repo: &Path,
    issue: u64,
    timeout: Duration,
    policy: &TrustPolicy,
) -> Option<Vec<LeaseRecord>> {
    use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};

    let started = Instant::now();
    let mut rows = Vec::new();
    for page in 1..=MAX_COMMENT_PAGES {
        let left = timeout
            .checked_sub(started.elapsed())
            .filter(|d| !d.is_zero())?;
        // Count each page as its own facade read; keep the fetch and the trust
        // filter together so the raw comments cannot escape this reader.
        let outcome = GhInvocation::new(
            Operation::new("lease.co_occupancy_comments"),
            AccessIntent::Read,
            GhTarget::None,
            left,
        )
        .forge_op(crate::forge_call_stats::ops::COMMENT_LIST)
        .program(gh_bin)
        .arg("api")
        .arg(format!(
            "repos/{{owner}}/{{repo}}/issues/{issue}/comments?per_page={PER_PAGE}&page={page}"
        ))
        .current_dir(repo)
        .run();
        let output = outcome.ok_output()?;
        let batch = parse_comment_page(&String::from_utf8_lossy(&output.stdout)).ok()?;
        // Judged on the unfiltered page: the projection keeps only the
        // records, and a page of ordinary comments is still a full page.
        let full = batch.len() >= PER_PAGE;
        // #9631: an untrusted (or unattributed) row is prose.
        rows.extend(policy.filter(batch).into_iter().filter_map(|row| {
            let body = row.get("body")?.as_str()?;
            is_lease_record(body)
                .then(|| {
                    Some(LeaseRecord {
                        id: row.get("id").and_then(serde_json::Value::as_u64),
                        row: LeaseRow::from_json(&row)?,
                    })
                })
                .flatten()
        }));
        if !full {
            return Some(rows);
        }
    }
    // Every page was full: "exactly MAX_COMMENT_PAGES pages" cannot be told
    // from "more", and a prefix must never read as the whole listing.
    None
}

/// What the caller should do, and what to tell it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Verdict {
    /// `0` = proceed, `1` = refuse.
    pub(crate) exit_code: i32,
    pub(crate) stderr: Vec<String>,
    pub(crate) stdout: Option<String>,
}

/// The whole decision, with the forge read and the environment injected.
pub(crate) fn decide(
    issue: u64,
    rows: Option<&[LeaseRow]>,
    now: DateTime<Utc>,
    ttl: chrono::Duration,
    allow_shared: bool,
    json: bool,
) -> Verdict {
    let proceed = |stderr| Verdict {
        exit_code: 0,
        stderr,
        stdout: None,
    };
    let Some(rows) = rows else {
        return proceed(Vec::new());
    };
    let live = live_pairs(rows, now, ttl);
    if live.len() < 2 {
        return proceed(Vec::new());
    }
    let mut stderr = vec![format!(
        "WARNING: issue #{issue} carries {} simultaneously FRESH sweep leases -- more than one \
         live worker has claimed this issue at once (rjwalters/kicad-tools#5783).",
        live.len()
    )];
    stderr.extend(
        live.iter()
            .map(|(host, sweep)| format!("WARNING:   live lease: host={host} sweep={sweep}")),
    );
    if allow_shared {
        stderr.push(format!(
            "WARNING: {OVERRIDE_ENV}=1 set - proceeding despite multiple live leases on issue \
             #{issue}."
        ));
        return proceed(stderr);
    }
    let error = format!(
        "Issue #{issue} carries more than one simultaneously fresh sweep lease - refusing to \
         hand back a worktree with uncommitted changes that may belong to a co-occupant. Set \
         {OVERRIDE_ENV}=1 to override."
    );
    let stdout = if json {
        Some(serde_json::json!({ "success": false, "error": error }).to_string())
    } else {
        stderr.push(format!(
            "ERROR: refusing to hand back .loom/worktrees/issue-{issue}: it has uncommitted \
             changes AND the issue carries more than one live sweep lease - it may be \
             co-occupied by another sweep right now."
        ));
        stderr.push(format!(
            "If you are certain this is safe (e.g. a dead peer whose lease has not yet aged past \
             its TTL), re-run with {OVERRIDE_ENV}=1."
        ));
        None
    };
    Verdict {
        exit_code: 1,
        stderr,
        stdout,
    }
}

fn env_parse<T: std::str::FromStr>(key: &str) -> Option<T> {
    std::env::var(key).ok()?.trim().parse().ok()
}

impl LeaseCoOccupancyArgs {
    pub(crate) fn run(self) -> Result<()> {
        let gh_bin = PathBuf::from(std::env::var("LOOM_GH_BIN").unwrap_or_else(|_| "gh".into()));
        let timeout = Duration::from_secs(env_parse(TIMEOUT_ENV).unwrap_or(DEFAULT_TIMEOUT_SECS));
        let ttl_minutes: f64 = env_parse(TTL_ENV)
            .filter(|m: &f64| m.is_finite() && *m >= 0.0)
            .unwrap_or(DEFAULT_TTL_MINUTES);
        let ttl = chrono::Duration::seconds((ttl_minutes * 60.0) as i64);
        let policy = TrustPolicy::for_root(&self.repo);
        let rows = read_rows(&gh_bin, &self.repo, self.issue, timeout, &policy);
        let allow_shared = std::env::var(OVERRIDE_ENV).is_ok_and(|v| v == "1");
        let verdict = decide(self.issue, rows.as_deref(), Utc::now(), ttl, allow_shared, self.json);
        for line in &verdict.stderr {
            eprintln!("{line}");
        }
        if let Some(doc) = &verdict.stdout {
            println!("{doc}");
        }
        std::process::exit(verdict.exit_code);
    }
}

#[cfg(test)]
mod tests;
