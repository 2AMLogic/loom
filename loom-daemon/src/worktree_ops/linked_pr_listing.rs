//! Leg 0 of both open-linked-PR probes (#10514): answer "is there an open PR
//! for issue N?" from the ETag-cached REST open-PR listing instead of the
//! GraphQL closes-graph plus a paginated REST timeline walk.
//!
//! Both copies of the probe — `sweep_registry::guards::SweepRegistry::
//! probe_open_linked_pr` (dispatch guard, no-progress predicate, crash-resume)
//! and [`super::gh::probe_open_linked_pr`] (`forge check-claim`,
//! `check-open-pr`, `check-branch`, orphan recovery) — call [`probe`] first and
//! keep their old GraphQL-then-timeline union only as the fallback for a
//! listing that could not be read. One classifier serves both, so they cannot
//! drift apart (#8116).
//!
//! The listing is [`crate::forge_pull_listing::list_open_pulls_cached_as`],
//! read with the same page budget and URL as the claim-reconciliation passes
//! ([`crate::claim_reconciliation::open_pr_listing`]), so on an unchanged repo
//! every probe is a free `304` against the ETag those passes already hold.
//!
//! # Matching
//!
//! An open PR is linked to issue `N` when it survives the H14 trust rule
//! (#9548: drop a FORK PR whose author is known and untrusted) and either
//!
//! - its body declares a local issue link (`Closes/Fixes/Resolves #N`, `Part
//!   of #N`, `Contributes to #N`). Same-repository `OWNER/REPO#N` counts, as do
//!   full issue URLs on GitHub.com. Markdown code examples are skipped; or
//! - its head is the Builder branch `feature/issue-N` in this same repo. This
//!   is a deliberate widening over the closes-graph/timeline union: a Builder
//!   PR whose body lost its `Closes #N` still holds the guard.
//!
//! # Coverage the listing does not have
//!
//! The closes-graph also sees Development-sidebar manual links and cross-repo
//! closing PRs. Those links require data beyond this listing's local PR body
//! declarations.
//!
//! # Failure
//!
//! Only a successfully read listing is a verdict. A failed read (forge error,
//! breaker, more than [`MAX_PAGES`] pages, a listing that moved mid-walk) is
//! `None`, and the caller falls back to the legacy union — never a "no PR"
//! (#7863). After a failed read the listing is skipped for that root for
//! [`LISTING_RETRY_AFTER`], so an outage or a wedged `gh` costs one extra
//! bounded call, not one per probe on top of the fallback's own.
//!
//! # Reuse of the last good listing (#12025)
//!
//! [`probe_many`] alone (the work finder's pre-filter) may stand in the last
//! listing it read whole for a failed read, for up to [`LISTING_REUSE_FOR`],
//! and says so ([`ManyVerdicts::reused`]). The pre-filter fails closed on an
//! unreadable listing, so without this one failed page would hold a whole
//! workspace's dispatch for the tick. [`probe`] never reuses: its `NoneOpen`
//! is the dispatch guard's permit, and a stale permit is a guess.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::claim_reconciliation::open_pr_listing::MAX_PAGES;
use crate::comment_trust::TrustPolicy;
use crate::forge_pull_listing::{list_open_pulls_cached_within, RestPull};
use crate::verdict_gate::{declared_links, github_issue_urls};

use super::gh::{LinkageKind, OpenPrProbe};
use super::naming::branch_name;

/// Leg 0 for `issue` in `owner_repo` (`owner/name`): `Some(Open(pr))` /
/// `Some(NoneOpen)` from a listing that was read, `None` when it could not be
/// read (the caller then runs its GraphQL-then-timeline fallback).
///
/// The listing is always read for `owner_repo` — the repo the caller resolved
/// and asks its fallback legs about — never re-resolved from `root`'s
/// `origin` or `LOOM_REPO`. In a fork clone (or after `gh repo set-default`)
/// `origin` names a different repo than the closes-graph is asked about, and
/// a successful read of the fork's (empty) listing would be a false "no PR"
/// that also skips the fallback (#10514 review). For the usual clone, where
/// `origin` is that same repo on github.com, the cache key and URL equal the
/// claim-reconciliation passes', so the ETag is still shared. The
/// `worktree_ops` probe's repo additionally never comes from `LOOM_REPO`
/// (#5511). `timeout` bounds each page read (`None` = the conditional-read
/// default); the registry guard passes its `reap_gh_timeout`, like its other
/// legs.
pub(crate) fn probe(
    caller: &'static str,
    gh_bin: &Path,
    root: &Path,
    (owner_repo, issue): (&str, u32),
    timeout: Option<Duration>,
) -> Option<OpenPrProbe> {
    let rows = read_rows(caller, gh_bin, root, owner_repo, timeout)?;
    let policy = TrustPolicy::for_root(root);
    let github_urls = github_issue_urls(root);
    match classify_open_linked_pr_rows(&rows, issue, owner_repo, &policy, github_urls) {
        OpenPrProbe::ProbeFailed => None,
        verdict => Some(verdict),
    }
}

/// [`probe_many`]'s answer: the verified verdict of each asked issue, and
/// whether a recent listing stood in for a failed read (#12025).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ManyVerdicts {
    /// `Open(pr)` or `NoneOpen` per asked issue the classifier answered.
    pub(crate) verdicts: Vec<(u32, OpenPrProbe)>,
    /// `None` for a listing read just now. `Some(age)` when the read failed
    /// and the last good listing of this root and repo, read `age` ago (at
    /// most [`LISTING_REUSE_FOR`]), answered instead.
    pub(crate) reused: Option<Duration>,
}

/// [`probe`] for many issues from ONE listing read (#8865): the verified
/// verdict of each issue in `issues`, in that order. `None` when the listing
/// could not be read and no good listing of the last [`LISTING_REUSE_FOR`]
/// can stand in (#12025), which is no verdict for any of them.
///
/// The read, the repo, the classifier and the trust rule are [`probe`]'s, so
/// an issue's verdict here is exactly what [`probe`] over the same rows would
/// answer for it: `Open(pr)` or `NoneOpen`. An issue the classifier could not
/// answer for (`ProbeFailed`) is left out, so every pair returned is a
/// verified one. `NoneOpen` is the same verified absence the 2.6 guard's leg
/// 0 acts on; the work finder's pre-filter, the one caller, uses it to
/// invalidate the #6788 memo (fresh reads only) and to let a candidate go on
/// to `dispatch()`, whose own guard still decides.
pub(crate) fn probe_many(
    caller: &'static str,
    gh_bin: &Path,
    root: &Path,
    (owner_repo, issues): (&str, &[u32]),
    timeout: Option<Duration>,
) -> Option<ManyVerdicts> {
    let (rows, reused) = match read_rows(caller, gh_bin, root, owner_repo, timeout) {
        Some(rows) => {
            let rows = Arc::new(rows);
            remember_good(root, owner_repo, Arc::clone(&rows));
            (rows, None)
        }
        None => {
            let (age, rows) = recent_good(root, owner_repo, Instant::now())?;
            (rows, Some(age))
        }
    };
    let policy = TrustPolicy::for_root(root);
    let mut by_issue = HashMap::<u32, u32>::new();
    for (issue, pr) in open_pr_links(&rows, owner_repo, &policy, github_issue_urls(root)) {
        by_issue
            .entry(issue)
            .and_modify(|old| *old = (*old).min(pr))
            .or_insert(pr);
    }
    let verified = issues.iter().map(|&issue| {
        let verdict = by_issue
            .get(&issue)
            .copied()
            .map_or(OpenPrProbe::NoneOpen, OpenPrProbe::Open);
        (issue, verdict)
    });
    Some(ManyVerdicts {
        verdicts: verified.collect(),
        reused,
    })
}

/// How long [`probe_many`] may answer from the last good listing of a root
/// after a failed read (#12025). Short: an `Open` verdict it reuses only
/// removes a candidate, but a reused `NoneOpen` lets one reach `dispatch()`,
/// whose own guard is then the only check of a PR opened since.
pub(crate) const LISTING_REUSE_FOR: Duration = Duration::from_secs(300);

/// The last listing [`probe_many`] read whole, per root and repo, and when.
type GoodListings = HashMap<(PathBuf, String), (Instant, Arc<Vec<RestPull>>)>;

fn good_listings() -> &'static Mutex<GoodListings> {
    static GOOD: OnceLock<Mutex<GoodListings>> = OnceLock::new();
    GOOD.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record `rows` as the last good listing of `owner_repo` at `root`.
fn remember_good(root: &Path, owner_repo: &str, rows: Arc<Vec<RestPull>>) {
    let mut good = good_listings().lock().unwrap_or_else(|p| p.into_inner());
    good.insert((root.to_path_buf(), owner_repo.to_string()), (Instant::now(), rows));
}

/// The last good listing of `owner_repo` at `root` and its age at `now`, if
/// it is at most [`LISTING_REUSE_FOR`] old. An older one is dropped.
fn recent_good(
    root: &Path,
    owner_repo: &str,
    now: Instant,
) -> Option<(Duration, Arc<Vec<RestPull>>)> {
    let mut good = good_listings().lock().unwrap_or_else(|p| p.into_inner());
    let key = (root.to_path_buf(), owner_repo.to_string());
    let (at, rows) = good.get(&key)?;
    let age = now.saturating_duration_since(*at);
    if age > LISTING_REUSE_FOR {
        good.remove(&key);
        return None;
    }
    Some((age, Arc::clone(rows)))
}

/// Test hook: make the last good listing of `owner_repo` at `root` `by`
/// older, as if it had been read that much earlier.
#[cfg(test)]
pub(crate) fn age_good_listing(root: &Path, owner_repo: &str, by: Duration) {
    let mut good = good_listings().lock().unwrap_or_else(|p| p.into_inner());
    if let Some((at, _)) = good.get_mut(&(root.to_path_buf(), owner_repo.to_string())) {
        *at = at.checked_sub(by).unwrap_or(*at);
    }
}

/// The open-PR listing of `owner_repo`, or `None` when it could not be read
/// (or failed for `root` less than [`LISTING_RETRY_AFTER`] ago).
fn read_rows(
    caller: &'static str,
    gh_bin: &Path,
    root: &Path,
    owner_repo: &str,
    timeout: Option<Duration>,
) -> Option<Vec<RestPull>> {
    if listing_down(root) {
        return None;
    }
    let listed = list_open_pulls_cached_within(
        caller,
        gh_bin,
        Some(root),
        Some(owner_repo),
        MAX_PAGES,
        timeout,
    );
    mark_listing(root, listed.is_ok());
    match listed {
        Ok(rows) => Some(rows),
        Err(e) => {
            log::debug!(
                "{caller}: open-PR listing of {owner_repo} unavailable ({e:#}); no listing \
                 verdict for {}s (#10514)",
                LISTING_RETRY_AFTER.as_secs()
            );
            None
        }
    }
}

/// How long a failed listing read keeps leg 0 off for its root.
pub(crate) const LISTING_RETRY_AFTER: Duration = Duration::from_secs(60);

/// Roots whose last listing read failed, and when.
fn failed_reads() -> &'static Mutex<HashMap<PathBuf, Instant>> {
    static FAILED: OnceLock<Mutex<HashMap<PathBuf, Instant>>> = OnceLock::new();
    FAILED.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The listing failed for `root` less than [`LISTING_RETRY_AFTER`] ago.
fn listing_down(root: &Path) -> bool {
    let guard = failed_reads().lock().unwrap_or_else(|p| p.into_inner());
    guard
        .get(root)
        .is_some_and(|at| at.elapsed() < LISTING_RETRY_AFTER)
}

/// Record the outcome of a listing read for `root`.
fn mark_listing(root: &Path, ok: bool) {
    let mut guard = failed_reads().lock().unwrap_or_else(|p| p.into_inner());
    if ok {
        guard.remove(root);
    } else {
        guard.insert(root.to_path_buf(), Instant::now());
    }
}

/// The verdict for `issue` over the open-PR listing `rows` of `owner_repo`:
/// the lowest-numbered linked PR (see the module docs for what links), else
/// [`OpenPrProbe::NoneOpen`].
#[must_use]
pub(crate) fn classify_open_linked_pr_rows(
    rows: &[RestPull],
    issue: u32,
    owner_repo: &str,
    policy: &TrustPolicy,
    github_issue_urls: bool,
) -> OpenPrProbe {
    open_pr_links(rows, owner_repo, policy, github_issue_urls)
        .filter_map(|(number, pr)| (number == issue).then_some(pr))
        .min()
        .map_or(OpenPrProbe::NoneOpen, OpenPrProbe::Open)
}

fn open_pr_links<'a>(
    rows: &'a [RestPull],
    owner_repo: &'a str,
    policy: &'a TrustPolicy,
    github_issue_urls: bool,
) -> impl Iterator<Item = (u32, u32)> + 'a {
    rows.iter()
        .filter(|row| row.state.eq_ignore_ascii_case("open"))
        .flat_map(move |row| {
            let (same_repo, untrusted) = link_facts(row, owner_repo, policy);
            linked_issues(
                owner_repo,
                row.body.as_deref(),
                row.head_ref.as_deref(),
                same_repo,
                untrusted,
                github_issue_urls,
            )
            .into_keys()
            .map(|issue| (issue, row.number))
        })
}

/// Local issues linked by the PR body or its same-repository Builder branch,
/// shared by the step engine and targeted Judge. Closing links take precedence
/// over partial links. The Builder branch must match [`branch_name`] exactly.
/// A fork PR from a known-untrusted author supplies no links (H14).
#[must_use]
pub(crate) fn linked_issues(
    owner_repo: &str,
    body: Option<&str>,
    head_ref: Option<&str>,
    same_repo: bool,
    known_untrusted: bool,
    github_issue_urls: bool,
) -> BTreeMap<u32, LinkageKind> {
    let mut linked = BTreeMap::<u32, LinkageKind>::new();
    if !same_repo && known_untrusted {
        return linked;
    }
    for (target, kind) in declared_links(body.unwrap_or_default(), github_issue_urls) {
        let target = target.in_pr_repo(owner_repo);
        let Ok(number) = u32::try_from(target.number) else {
            continue;
        };
        if target.repo.is_none() {
            linked
                .entry(number)
                .and_modify(|old| *old = (*old).min(kind))
                .or_insert(kind);
        }
    }
    let branch_issue = head_ref.and_then(builder_branch_issue);
    if let (true, Some(n)) = (same_repo, branch_issue) {
        linked.insert(n, LinkageKind::Closes);
    }
    linked
}

/// The issue whose Builder branch `head_ref` is: it must match [`branch_name`]
/// exactly.
#[must_use]
pub(crate) fn builder_branch_issue(head_ref: &str) -> Option<u32> {
    super::naming::issue_from_branch(head_ref).filter(|&n| branch_name(n) == head_ref)
}

/// The two trust facts [`linked_issues`] reads, from a listing row of
/// `owner_repo`: `(same_repo, known_untrusted)`.
#[must_use]
pub(crate) fn link_facts(row: &RestPull, owner_repo: &str, policy: &TrustPolicy) -> (bool, bool) {
    (is_same_repo(row, owner_repo), policy.known_untrusted(&author_json(row)))
}

/// The PR's head lives in `owner_repo` itself. An absent head repo (GitHub
/// omits it for a deleted fork) is not known to be same-repo.
fn is_same_repo(row: &RestPull, owner_repo: &str) -> bool {
    row.head_repo
        .as_deref()
        .is_some_and(|r| r.eq_ignore_ascii_case(owner_repo))
}

/// The row's author in the REST shape [`TrustPolicy::known_untrusted`] reads.
/// Absent fields stay absent, so a row with no author is *unknown* (counted),
/// never untrusted — the same rule as the closes-graph leg.
fn author_json(row: &RestPull) -> serde_json::Value {
    let mut v = serde_json::Map::new();
    if let Some(login) = &row.author {
        let kind = if row.author_is_bot { "Bot" } else { "User" };
        v.insert("user".to_string(), serde_json::json!({ "login": login, "type": kind }));
    }
    if let Some(assoc) = &row.author_association {
        v.insert("author_association".to_string(), serde_json::json!(assoc));
    }
    serde_json::Value::Object(v)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "linked_pr_listing_tests.rs"]
mod tests;
