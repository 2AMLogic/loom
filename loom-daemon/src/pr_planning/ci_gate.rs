//! Judge is not served a PR whose CI is still running at its head (#11971).
//!
//! Judge's own CI pre-check releases such a PR at once ("CI is still
//! running"), so serving it only buys a claim, a spawn and a release: after
//! the 0.19.1160 roll about two thirds of Judge runs with a PR were exactly
//! that. `pr-queue --role judge` and the Judge spawn gate therefore skip a
//! candidate while its head has CI pending, and serve it once CI concludes.
//!
//! "Pending" is the no-verdict backstop's rule ([`backstop::pending_exempts`],
//! #11867/#11920): a check run or legacy status not yet concluded that
//! started inside [`backstop::PENDING_EXEMPT_HOURS`]. A run stuck queued past
//! that cap no longer holds the PR back, so a head with no runner is still
//! reviewed. An unreadable read counts as not pending: the skip is a
//! best-effort saving, never a reason to starve a PR.
//!
//! A completed failure lifts the hold too (#15946, operator ruling
//! 2026-11-30). A head whose failing job has already completed carries a
//! verdict's whole evidence while its siblings (an hour-long `tools`, say)
//! are still running: `forge wait-checks --settle-red` settles `RED` on it,
//! and the Judge reads that job's log through
//! `GET …/actions/jobs/<job_id>/logs`, which serves a completed job mid-run.
//! Holding such a head only produced one empty draw per cooldown
//! (gf180-parasynth PR #2053: eight in a row). The lift is `--settle-red`'s
//! own rule ([`crate::forge_wait_checks::verdict::decide_settled`]) over the
//! check-run pages — at least one failure about the commit, and every one
//! with an Actions run id its job log can be read through — so the gate
//! admits exactly the heads that snapshot settles RED, and a failure no
//! Actions read can address holds the PR as before. One known asymmetry: a
//! failing legacy status beside an addressable failure is held by
//! `wait-checks` and not seen here (the pages, not the combined status, are
//! read); it costs a step that hands back, per cooldown, until the pending
//! check ends. A run where nothing has failed yet is not covered: that is
//! #15967's case.
//!
//! Cost stays bounded: the listing reads only rows that are otherwise about
//! to be served ([`CI_SCREENED_ROWS`]), the reads are conditional (an
//! unchanged page is a free `304`), no page is read twice (the pending rule
//! and the failure scan share one memo), and a long-lived process (the
//! daemon's spawn gate) keeps each head's answer for [`CACHE_TTL`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::forge_merge_queue::authz::REQUIRED_CHECK_CONTEXT;
use crate::forge_wait_checks::verdict::{actions_run_id, genuinely_failing, name_of};
use crate::judge_backstop as backstop;

/// How many CI-clear rows `pr-queue --role judge` screens before serving the
/// rest unread. A Judge pass claims the first row it can, so only the head
/// of the queue is worth a read; a row further down that is pending is still
/// caught by Judge's own pre-check.
pub(super) const CI_SCREENED_ROWS: usize = 3;

/// How long one head's answer is reused in-process. Short: CI that concludes
/// should be served within a tick or two, and a new push is a new head (a
/// new key) anyway.
pub(super) const CACHE_TTL: Duration = Duration::from_secs(60);

/// Whether `sha` (a PR head) has CI pending young enough to hold it from
/// Judge, read through `get(kind, path)` with `path` relative to `repos/{o}/{r}/`:
/// every check-run page up to [`backstop::MAX_CHECK_RUN_PAGES`], then the
/// legacy commit statuses — pending unless a failure `--settle-red` would
/// report mid-run is among the check runs (#15946). Stops at the first read
/// that is pending, so the usual cost is one call; an unreadable read counts
/// as not pending. Each path is read at most once.
pub fn ci_pending(
    sha: &str,
    now: DateTime<Utc>,
    get: impl FnMut(backstop::CiRead, &str) -> Option<Value>,
) -> bool {
    ci_gate(sha, now, get).pending()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CiGateFacts {
    pub state: Option<backstop::CiState>,
    pub settled_red: bool,
    pub check_runs: usize,
    pub statuses: usize,
    pub pending_rows: usize,
    pub cache_hit: bool,
    /// An order-independent digest of every row read: each check run's
    /// `(name, status, conclusion)` and each legacy status's
    /// `(context, state)` (#16781). Two reads with the same counts but one
    /// conclusion flipped differ; the same rows in another page order do
    /// not. `0` when nothing was read.
    pub rows_digest: u64,
    /// Whether every row was read (#16781): no page read failed, the
    /// check-run listing reached its `total_count` (not cut at
    /// [`backstop::MAX_CHECK_RUN_PAGES`]), and the commit statuses were read
    /// whole. Only a complete read may stand for the head's CI in an input
    /// fingerprint.
    pub complete: bool,
}

impl CiGateFacts {
    #[must_use]
    pub fn pending(&self) -> bool {
        self.state == Some(backstop::CiState::Young) && !self.settled_red
    }

    #[must_use]
    pub fn state_token(&self) -> &'static str {
        match self.state {
            Some(backstop::CiState::Young) => "young",
            Some(backstop::CiState::Stuck) => "stuck",
            Some(backstop::CiState::Settled) => "settled",
            None => "unread",
        }
    }
}

#[derive(Default)]
struct Rows {
    observed: bool,
    check_runs: usize,
    statuses: usize,
    pending_rows: usize,
    /// One entry per row read, for [`CiGateFacts::rows_digest`].
    entries: Vec<String>,
    /// A page read returned nothing.
    failed: bool,
    /// The largest check-run `total_count` any page named; `None` when a
    /// page named none.
    runs_total: Option<u64>,
    /// A check-run page named no `total_count`.
    runs_total_missing: bool,
    /// The combined status read whole: read, and listing its `total_count`.
    statuses_whole: bool,
}

impl Rows {
    fn observe(&mut self, kind: backstop::CiRead, page: &Value) {
        self.observed = true;
        let total = page.get("total_count").and_then(Value::as_u64);
        match kind {
            backstop::CiRead::CheckRuns => {
                self.check_runs += backstop::check_runs_listed(page);
                self.pending_rows += backstop::pending_check_runs(page).len();
                match total {
                    Some(t) => self.runs_total = Some(self.runs_total.map_or(t, |r| r.max(t))),
                    None => self.runs_total_missing = true,
                }
                for row in page
                    .get("check_runs")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    self.entries.push(format!(
                        "c\t{}\t{}\t{}",
                        name_of(row),
                        field(row, "status"),
                        field(row, "conclusion"),
                    ));
                }
            }
            backstop::CiRead::CommitStatus => {
                let listed = page["statuses"].as_array().map_or(0, Vec::len);
                self.statuses += listed;
                self.pending_rows += backstop::pending_statuses(page).len();
                self.statuses_whole = total.is_some_and(|t| listed as u64 >= t);
                for row in page
                    .get("statuses")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    self.entries.push(format!(
                        "s\t{}\t{}",
                        field(row, "context"),
                        field(row, "state"),
                    ));
                }
            }
        }
    }

    /// [`CiGateFacts::complete`].
    fn complete(&self) -> bool {
        !self.failed
            && self.statuses_whole
            && !self.runs_total_missing
            && self.runs_total.is_some_and(|t| self.check_runs as u64 >= t)
    }

    /// [`CiGateFacts::rows_digest`]: SHA-256 over the sorted entries, so the
    /// page order never matters and a repeated row still counts.
    fn digest(&self) -> u64 {
        use sha2::{Digest, Sha256};
        if self.entries.is_empty() {
            return 0;
        }
        let mut sorted: Vec<&str> = self.entries.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        let hash = Sha256::digest(sorted.join("\n").as_bytes());
        let mut first = [0u8; 8];
        first.copy_from_slice(&hash[..8]);
        u64::from_be_bytes(first)
    }
}

/// A row's string `key`, empty when absent or null.
fn field<'a>(row: &'a Value, key: &str) -> &'a str {
    row.get(key).and_then(Value::as_str).unwrap_or_default()
}

pub fn ci_gate(
    sha: &str,
    now: DateTime<Utc>,
    get: impl FnMut(backstop::CiRead, &str) -> Option<Value>,
) -> CiGateFacts {
    ci_gate_required(sha, now, &[], get)
}

/// [`ci_gate`], also holding a head while a context the base branch
/// `required`s has not registered on it, for [`backstop::PENDING_EXEMPT_HOURS`]
/// after CI began there ([`backstop::ci_state_required`], #16721): the
/// Judge's `wait-checks` snapshot waits on such a context, so a step drawn
/// onto it only hands back `ci_pending`. Past the cap the head is served as
/// any stuck CI is. An empty `required` is [`ci_gate`].
pub fn ci_gate_required(
    sha: &str,
    now: DateTime<Utc>,
    required: &[String],
    mut get: impl FnMut(backstop::CiRead, &str) -> Option<Value>,
) -> CiGateFacts {
    let mut read: HashMap<String, Option<Value>> = HashMap::new();
    let mut rows = Rows::default();
    let mut once = |kind: backstop::CiRead, path: &str| {
        if let Some(v) = read.get(path) {
            return v.clone();
        }
        let v = get(kind, path);
        match &v {
            Some(page) => rows.observe(kind, page),
            None => rows.failed = true,
        }
        read.insert(path.to_string(), v.clone());
        v
    };
    let state = backstop::ci_state_required(sha, now, required, &mut once);
    let settled_red = state == backstop::CiState::Young && settles_red_mid_run(sha, &mut once);
    CiGateFacts {
        state: rows.observed.then_some(state),
        settled_red,
        check_runs: rows.check_runs,
        statuses: rows.statuses,
        pending_rows: rows.pending_rows,
        cache_hit: false,
        rows_digest: rows.digest(),
        complete: rows.complete(),
    }
}

/// Whether a `forge wait-checks --settle-red` snapshot of `sha` would settle
/// `RED` while CI is still young (#15946), over every check-run page through
/// `get` as in [`ci_pending`]: `--settle-red`'s own rule — at least one
/// failure about the commit, and every one addressable ([`addressable`]) —
/// so the gate admits exactly the heads that snapshot settles. The pages the
/// pending rule already read are memo hits.
fn settles_red_mid_run(
    sha: &str,
    get: &mut impl FnMut(backstop::CiRead, &str) -> Option<Value>,
) -> bool {
    let base = format!("commits/{sha}/check-runs?per_page={}", backstop::CI_PAGE);
    let mut listed = 0;
    let mut any = false;
    for page in 1..=backstop::MAX_CHECK_RUN_PAGES {
        let path = if page == 1 {
            base.clone()
        } else {
            format!("{base}&page={page}")
        };
        let Some(v) = get(backstop::CiRead::CheckRuns, &path) else {
            break;
        };
        for row in v
            .get("check_runs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(addressable) = addressable(row) {
                if !addressable {
                    return false;
                }
                any = true;
            }
        }
        listed += backstop::check_runs_listed(&v);
        if !backstop::more_check_runs(&v, listed) {
            break;
        }
    }
    any
}

/// A failure verdict about the commit (`wait-checks`'s own test, the
/// authorization context left out as there): `Some(true)` when its
/// `details_url` names an Actions run, so `GET …/actions/jobs/<job_id>/logs`
/// can name its test mid-run; `Some(false)` when it does not, which holds
/// the red as before; `None` for a row that is not failing.
fn addressable(row: &Value) -> Option<bool> {
    (name_of(row) != REQUIRED_CHECK_CONTEXT && genuinely_failing(row)).then(|| {
        row.get("details_url")
            .and_then(Value::as_str)
            .and_then(actions_run_id)
            .is_some()
    })
}

/// How long one base branch's required-context set is reused in-process:
/// a ruleset changes rarely, and the spawn gate asks on every Judge spawn.
pub(super) const REQUIRED_TTL: Duration = Duration::from_secs(600);

type RequiredCache = Mutex<HashMap<(PathBuf, String), (Vec<String>, Instant)>>;

/// `read()`'s required-context set for branch `base` of the repository at
/// `root`, reused for [`REQUIRED_TTL`]. A failed read (`None`) is not kept,
/// and answers empty: an unknown set holds nothing, as before #16721.
pub(super) fn required_cached(
    root: &Path,
    base: &str,
    read: impl FnOnce() -> Option<Vec<String>>,
) -> Vec<String> {
    static CACHE: OnceLock<RequiredCache> = OnceLock::new();
    let cache = CACHE.get_or_init(RequiredCache::default);
    let key = (root.to_path_buf(), base.to_string());
    let hit = cache.lock().ok().and_then(|c| c.get(&key).cloned());
    if let Some((set, at)) = hit {
        if at.elapsed() < REQUIRED_TTL {
            return set;
        }
    }
    let Some(set) = read() else {
        return Vec::new();
    };
    if let Ok(mut c) = cache.lock() {
        c.insert(key, (set.clone(), Instant::now()));
    }
    set
}

type Cache = Mutex<HashMap<(PathBuf, String), (CiGateFacts, Instant)>>;

fn cache() -> &'static Cache {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    CACHE.get_or_init(Cache::default)
}

/// `read()`'s answer for head `sha` of the repository at `root`, reused for
/// [`CACHE_TTL`]. Expired entries are dropped on every miss.
pub(super) fn cached(root: &Path, sha: &str, read: impl FnOnce() -> CiGateFacts) -> CiGateFacts {
    let key = (root.to_path_buf(), sha.to_string());
    let now = Instant::now();
    let hit = cache().lock().ok().and_then(|c| c.get(&key).copied());
    if let Some((facts, at)) = hit {
        if now.duration_since(at) < CACHE_TTL {
            return CiGateFacts {
                cache_hit: true,
                ..facts
            };
        }
    }
    let facts = CiGateFacts {
        cache_hit: false,
        ..read()
    };
    if let Ok(mut c) = cache().lock() {
        c.retain(|_, (_, at)| now.duration_since(*at) < CACHE_TTL);
        c.insert(key, (facts, now));
    }
    facts
}

/// The cached answer for head `sha` of the repository at `root`, when one is
/// still fresh; never reads. Lets a budgeted caller (the step draw's Judge
/// hold, #12042) spend its reads on heads it has no answer for.
pub fn cached_answer(root: &Path, sha: &str) -> Option<bool> {
    let key = (root.to_path_buf(), sha.to_string());
    let hit = cache().lock().ok().and_then(|c| c.get(&key).copied())?;
    (hit.1.elapsed() < CACHE_TTL).then_some(hit.0.pending())
}

/// The cached facts for head `sha` of the repository at `root` with the
/// instant they were read, when still fresh; never reads (#16781). A cache
/// hit keeps the original read instant, so a caller can tell a read made in
/// its own pass from one an earlier pass left.
pub fn cached_facts(root: &Path, sha: &str) -> Option<(CiGateFacts, Instant)> {
    let key = (root.to_path_buf(), sha.to_string());
    let hit = cache().lock().ok().and_then(|c| c.get(&key).copied())?;
    (hit.1.elapsed() < CACHE_TTL).then_some(hit)
}

/// Forget every cached answer (tests that change CI under one head).
#[cfg(test)]
pub(super) fn clear_cache() {
    if let Ok(mut c) = cache().lock() {
        c.clear();
    }
}
