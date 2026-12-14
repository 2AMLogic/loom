//! The per-head bound's release (#15967): the daemon lifts its **own**
//! `loom:operator` hold on a PR once it no longer binds, so the PR gets
//! exactly one more look.
//!
//! `lease pr release` applies the hold when a PR's no-change review passes at
//! one head reach the limit (`judge_backstop`, the `<!-- loom:no-change-hold
//! … -->` record). That record names the head and the head's CI fingerprint
//! at the trip. On every step tick the gather runs [`release_holds`] over the
//! repo's open PRs that carry `loom:operator`: a PR whose newest hold record
//! is at another head than the PR's now (a push), or whose head's CI
//! fingerprint has changed since the trip (CI pending → concluded, or a
//! different failing set), is released — the label comes off and the record
//! is marked `released=<why>`. Time alone never releases a hold, and a human
//! removing the label is a release too (nothing here re-applies it: the next
//! no-change pass trips the bound again, with a new record).
//!
//! Only the daemon's record is ever touched: a `loom:operator` PR with no
//! hold record is someone else's hold. Reads are bounded — at most
//! [`MAX_HOLD_RELEASE_READS`] fresh comment or CI reads per repo per tick,
//! the comments cached per PR `updated_at` (the backstop's cache) and the CI
//! fingerprint per head for [`HOLD_CI_TTL`] — so a repo that holds hundreds
//! of PRs sweeps them over a few ticks. Everything here fails safe: an
//! unreadable comment list or CI read leaves the hold standing.
//!
//! The daemon line: each hold is logged once, the first tick its record is
//! read ([`note_trip`]), with the repo, PR, count and role.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::gather::{backstop_comments_cached, backstop_comments_read};
use super::review_lane_park::{self, Held};
use crate::cli::pr_lease::{write_target, Gh};
use crate::forge_listing::RestIssue;
use crate::judge_backstop::{self as backstop, HeadCi, Hold, HoldRelease};
use crate::observability::pick_journal::JournalEntry;
use crate::telemetry::kinds::hold_transition::transition;

/// At most this many held PRs get a fresh comment or CI read per repo per
/// tick (#15967); the rest wait for a later tick.
pub const MAX_HOLD_RELEASE_READS: usize = 4;

/// How long a head's CI fingerprint answers the release check.
pub const HOLD_CI_TTL: Duration = Duration::from_secs(10 * 60);

type CiCache = HashMap<(String, String), (Instant, Option<HeadCi>)>;

fn ci_cache() -> &'static Mutex<CiCache> {
    static CACHE: OnceLock<Mutex<CiCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// [`cached_ci`] against the daemon's shared cache. The lock is released
/// before this returns, so a caller may read CI on a miss and store it with
/// [`store_ci`]. Never write `match cached_ci(&ci_cache().lock()…, …)`: a
/// guard taken in a `match` scrutinee lives to the end of the `match`, and
/// storing in an arm then locks the same `std::sync::Mutex` twice on one
/// thread. That wedged the work finder on every host the first time a hold
/// stood at an unchanged head with readable CI (2026-12-01).
fn lookup_ci(slug: &str, sha: &str, now: Instant) -> Option<Option<HeadCi>> {
    let cache = ci_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cached_ci(&cache, slug, sha, now)
}

/// [`cache_ci`] against the daemon's shared cache; the lock is held only for
/// the insert.
fn store_ci(slug: &str, sha: &str, ci: Option<HeadCi>, now: Instant) {
    let mut cache = ci_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache_ci(&mut cache, slug, sha, ci, now);
}

/// The daemon's hold standing on a PR, from its trusted comments: the
/// comment carrying the newest unreleased hold record
/// ([`backstop::standing_hold`]), that record, and the comment's own
/// `updated_at` (when the hold began). `None` when the PR carries no such
/// record: someone else's hold. Pure.
#[must_use]
pub fn standing(comments: &[Value]) -> Option<(u64, Hold, DateTime<Utc>)> {
    let (id, hold) = backstop::standing_hold(
        comments
            .iter()
            .filter_map(|c| Some((c.get("id")?.as_u64()?, c.get("body")?.as_str()?))),
    )?;
    let at = comments
        .iter()
        .find(|c| c.get("id").and_then(Value::as_u64) == Some(id))
        .and_then(|c| c.get("updated_at"))
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc))?;
    Some((id, hold, at))
}

/// The head's CI fingerprint from the cache, when read within [`HOLD_CI_TTL`]
/// (`Some(None)` = cached as unreadable). Pure.
#[must_use]
pub fn cached_ci(cache: &CiCache, slug: &str, sha: &str, now: Instant) -> Option<Option<HeadCi>> {
    cache
        .get(&(slug.to_string(), sha.to_ascii_lowercase()))
        .filter(|(at, _)| now.duration_since(*at) < HOLD_CI_TTL)
        .map(|(_, ci)| ci.clone())
}

/// Remember `ci` (readable or not) for `sha` under `slug`, dropping entries
/// past their TTL. Pure.
pub fn cache_ci(cache: &mut CiCache, slug: &str, sha: &str, ci: Option<HeadCi>, now: Instant) {
    cache.retain(|_, (at, _)| now.duration_since(*at) < HOLD_CI_TTL);
    cache.insert((slug.to_string(), sha.to_ascii_lowercase()), (now, ci));
}

/// Read `sha`'s CI through `gh`, under the discovery purpose the gather's
/// other reads run under (#12310).
fn read_ci(gh: &Gh, sha: &str) -> Option<HeadCi> {
    let _discovery = crate::gh_invocation::purpose::discovery();
    gh.head_ci(sha)
}

/// Log the hold once, the first tick its record is read: the daemon line of
/// a trip (#15967). One line per hold record, ever.
pub fn note_trip(slug: &str, pr: u32, comment: u64, hold: &Hold) {
    static SEEN: OnceLock<Mutex<HashSet<(String, u32, u64)>>> = OnceLock::new();
    let seen = SEEN.get_or_init(|| Mutex::new(HashSet::new()));
    let fresh = seen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert((slug.to_string(), pr, comment));
    if fresh {
        let head: String = hold.head.chars().take(12).collect();
        log::warn!(
            "work_finder: {slug}#{pr}: no-change hold at head {head}: {} no-change review \
             passes ({}) held the PR for the operator; ci={}",
            hold.count,
            hold.role.as_str(),
            hold.ci
        );
    }
}

/// Lift one hold: the label off, the record marked, one `hold.transition`
/// `remove` emitted. Returns whether the label came off.
fn lift(
    gh: &Gh,
    slug: &str,
    pr: u32,
    comments: &[Value],
    standing: (u64, Hold, DateTime<Utc>),
    why: HoldRelease,
) -> bool {
    let (comment, hold, began) = standing;
    if !gh.remove_label(u64::from(pr), backstop::OPERATOR_LABEL) {
        log::warn!(
            "work_finder: {slug}#{pr}: no-change hold is due for release ({}) but `{}` could not \
             be removed; retrying next tick",
            why.token(),
            backstop::OPERATOR_LABEL
        );
        return false;
    }
    // Bookkeeping after the label: a failed rewrite leaves the record
    // unreleased, which binds nothing once the label is gone.
    let marked = comments
        .iter()
        .find(|c| c.get("id").and_then(Value::as_u64) == Some(comment))
        .and_then(|c| c.get("body"))
        .and_then(Value::as_str)
        .and_then(|body| backstop::release_hold(body, why.token()));
    match marked {
        Some(body) => {
            let _ = gh.patch(comment, &body);
        }
        None => log::debug!("work_finder: {slug}#{pr}: hold record {comment} already released"),
    }
    log::warn!(
        "work_finder: {slug}#{pr}: no-change hold released ({}): one more look",
        why.token()
    );
    crate::observability::hold_transition::emit_role_tick(
        slug,
        &[JournalEntry::Hold {
            at: Utc::now(),
            number: pr,
            transition: transition::REMOVE.to_string(),
            reason_code: backstop::HOLD_REASON_CODE.to_string(),
            trigger: why.token().to_string(),
            confirmed: true,
            entered_at: Some(began),
            confidence_pct: None,
            role: Some(hold.role.as_str().to_string()),
            count: u32::try_from(hold.count).ok(),
        }],
    );
    true
}

/// The release pass over one repo's rows ([`crate::step_dispatch::gather::list`]):
/// every open PR carrying `loom:operator`, its head from `heads`. Returns
/// how many holds lifted and how many fresh forge reads that took (for the
/// snapshot's live-read count). What the pass saw of each standing hold it
/// also folds into the repo-level breaker's map
/// ([`review_lane_park::observe_holds`], #15971) — no read is added.
pub fn release_holds(
    slug: &str,
    root: &Path,
    rows: &[RestIssue],
    heads: &HashMap<u32, String>,
    gh_bin: &Path,
    now: Instant,
) -> (usize, usize) {
    let held: Vec<&RestIssue> = rows
        .iter()
        .filter(|r| r.is_pull_request && r.labels.iter().any(|l| l == backstop::OPERATOR_LABEL))
        .collect();
    let held_numbers: BTreeSet<u32> = held.iter().map(|r| r.number).collect();
    if held.is_empty() {
        review_lane_park::observe_holds(slug, &held_numbers, []);
        return (0, 0);
    }
    let mut reads = 0usize;
    let mut lifted = 0usize;
    let mut seen: Vec<(u32, Option<Held>)> = Vec::new();
    let entry = |hold: &Hold, comment: u64, began: DateTime<Utc>, failing: Vec<String>| Held {
        ci: hold.ci.clone(),
        comment,
        began,
        head: hold.head.clone(),
        count: hold.count,
        role: hold.role,
        failing,
    };
    let gh = Gh {
        bin: gh_bin.to_path_buf(),
        root: root.to_path_buf(),
        write_repo: write_target(root),
    };
    // Read once, and only when a held row asks for its comments.
    let mut trust: Option<String> = None;
    for row in held {
        let Some(head) = heads.get(&row.number) else {
            continue;
        };
        let comments: Option<Vec<Value>> = match backstop_comments_cached(
            slug,
            row,
            trust.get_or_insert_with(|| crate::comment_trust::TrustPolicy::for_root(root).digest()),
        ) {
            Some(cached) => Some(cached),
            None if reads < MAX_HOLD_RELEASE_READS => {
                reads += 1;
                backstop_comments_read(slug, root, row).ok()
            }
            None => continue,
        };
        let Some(comments) = comments else { continue };
        let Some((comment, hold, began)) = standing(&comments) else {
            // Someone else's `loom:operator`, or a record already released.
            seen.push((row.number, None));
            continue;
        };
        note_trip(slug, row.number, comment, &hold);
        let same_head = head.eq_ignore_ascii_case(&hold.head);
        let ci = if !same_head || hold.ci == backstop::CI_UNREADABLE {
            None
        } else {
            // `lookup_ci` returns with the cache unlocked: the miss arm
            // below stores into it.
            match lookup_ci(slug, head, now) {
                Some(ci) => ci,
                None => {
                    if reads >= MAX_HOLD_RELEASE_READS {
                        // Out of budget: the hold stands this tick and its
                        // release waits; the breaker counts it all the same.
                        seen.push((row.number, Some(entry(&hold, comment, began, Vec::new()))));
                        continue;
                    }
                    reads += 1;
                    let ci = read_ci(&gh, head);
                    store_ci(slug, head, ci.clone(), now);
                    ci
                }
            }
        };
        let Some(why) =
            backstop::hold_release(&hold, head, ci.as_ref().map(|c| c.fingerprint.as_str()))
        else {
            let failing = ci
                .as_ref()
                .filter(|c| c.fingerprint == hold.ci)
                .map_or_else(Vec::new, |c| c.failing.clone());
            seen.push((row.number, Some(entry(&hold, comment, began, failing))));
            continue;
        };
        // Due for release: not a hold the breaker counts, whether or not the
        // label comes off this tick.
        seen.push((row.number, None));
        if lift(&gh, slug, row.number, &comments, (comment, hold, began), why) {
            lifted += 1;
        }
    }
    review_lane_park::observe_holds(slug, &held_numbers, seen);
    (lifted, reads)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "hold_release_tests.rs"]
mod tests;
