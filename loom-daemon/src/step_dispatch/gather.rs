//! One workspace's items for the step tick (#11909): list, join, classify,
//! and the facts the classifier and the draw read.
//!
//! The pure half ([`build_inputs`], [`draw_inputs`], [`ladder_due`]) turns
//! listing rows and forge facts into the classifier's
//! [`Inputs`](crate::work_finder::step_item::Inputs) and the draw's
//! [`DrawInput`]s. The forge half ([`gather`]) reads them, each read
//! bounded:
//!
//! - **the items, and the PRs' head and author**: the tick's one discovery
//!   snapshot ([`crate::discovery`], #12306); the gather lists nothing itself.
//!   The Direct backend lists per repo ([`super::listing::list_all_open_on`]
//!   and the ETag-cached open-PR listing), the Mirror backend reads one
//!   worklist for every repo. The last good copy of either stands in on a
//!   failure (#12074), so the Builder branch links as it does in the open-PR
//!   guard. When the PRs cannot be read, a PR row links by its body alone;
//! - **hold markers** on `loom:blocked` PRs: their trusted comments, cached
//!   per `(repo, PR, updated_at)`, at most [`MAX_MARKER_READS`] per tick;
//! - **landed** `loom:issue` items: the landed pre-filter's batched,
//!   cached verdicts (`work_finder::landed_prefilter`);
//! - **stage entry**: the provider (`super::stage_entry`), for stepped
//!   items only (a pass needs no age);
//! - **CI at a Judge step's head** (#12042): a Judge step whose PR head has
//!   CI pending becomes a [`PassReason::CiPending`] pass ([`hold_ci_pending`]),
//!   the step path's copy of the #12003 role-runner gate (`pr_planning`'s
//!   `has_judge_work`), with its rule (started under 6 h ago) and its per-head
//!   60 s cache. At most [`MAX_CI_READS`] uncached heads are read per repo per
//!   tick; the reads are conditional;
//! - **the Judge no-verdict backstop** (#15097): a Judge step whose PR's
//!   passes at its head and label set already ended without a verdict often
//!   enough becomes a [`PassReason::BackstopHeld`] pass
//!   ([`hold_judge_backstop`]), the step path's copy of `pr_planning`'s
//!   `backstop_holds` rule — one rule, [`crate::judge_backstop`]'s
//!   `hold_from_comments` — from the PR's trusted comments, cached per
//!   `updated_at`, at most [`MAX_MARKER_READS`] reads per tick. The read
//!   fails open: a held PR without its records is drawn, and the pre-claim
//!   still stands it down.
//! - **the per-head bound's release** (#15967, [`super::hold_release`]): the
//!   trusted comments of the open PRs carrying `loom:operator` (the same
//!   cache), and for one whose hold record names the PR's current head the
//!   head's CI fingerprint, at most [`super::hold_release::MAX_HOLD_RELEASE_READS`]
//!   fresh reads per repo per tick. A hold whose head moved, or whose CI
//!   state changed, is lifted in place: the label comes off and the record
//!   is marked, so the PR gets one more look.
//!
//! - **a scoped step's inputs** (#16722, [`fill_step_inputs`]): for every
//!   drawn step the captain compares by input (Judge, Doctor, Champion merge
//!   and hold re-evaluation), the
//!   [`super::input_fingerprint::InputFingerprint`] its claim sends, from the
//!   reads above plus three budgeted ones of its own, each only for a step
//!   the other inputs could complete: the PR's trusted comments when they
//!   were not read above, its trusted formal reviews, and for the kinds that
//!   read the base, the base branch's tip (one read per base, reused for
//!   [`BASE_TIP_TTL`]). At most [`MAX_INPUT_READS`] fresh reads per repo per
//!   tick; anything missing or stale sends none, and the captain decides by
//!   time. A step already passed for this tick reads nothing.
//! - **a held PR's newer input** (#16722): a trusted review submitted after
//!   the hold's record, read from the same review cache, is a release signal
//!   for [`hold_at_recorded_head`] beside `loom:auto-merge-ok`, the standing
//!   authorization and a trusted comment after the record.
//!
//! A read that fails or runs out of budget leaves its fact at the value that
//! passes the item (a held PR without its marker reads as `blocked`): never a
//! step the forge did not vouch for.
//!
//! A dependency park's blockers are **not** read here (#12078): a curated,
//! dependency-parked issue is a Champion re-evaluate on every draw, and
//! Champion re-checks the blockers itself (`champion-targeted.md`, `--issue`
//! step 1).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use super::item_draw::DrawInput;
use super::stage_entry::{GhEventsReader, StageEntry, StageEntryProvider};
use crate::discovery::{Target, TickSnapshot};
use crate::forge_listing::RestIssue;
use crate::forge_merge_queue::{
    github::GhQueueApi,
    mode::{resolve_merge_mode, MergeMode, MergeModeError},
};
use crate::forge_pull_listing::RestPull;
use crate::host_affinity::HostConstraint;
use crate::step_role::StepRole;
use crate::sweep_registry::SweepRegistry;
use crate::work_finder::step_item::{
    self, HostInput, Inputs, IssueInput, IssueMarkers, Item, ItemState, LinkKind, MergedLink,
    ParkKind, PassReason, PullInput, PullMarkers, RepoInput, Step, TrustedComments, Verdict,
};
use crate::worktree_ops::linked_pr_listing::linked_issues;

/// At most this many PRs' comments are read for hold markers per repo per
/// tick.
pub const MAX_MARKER_READS: usize = 8;
/// Pages of the open-PR listing read per tick.
pub const PULL_PAGES: usize = 10;
/// At most this many Judge-step heads without a cached CI answer are read
/// per repo per tick (#12042). A head past the budget is drawn unread: Judge's
/// own pre-check still stands it down, and a `ci_pending` no-op only cools
/// down for the short window (`outcome_ledger::EXTERNAL_WAIT_NOOPS`).
pub const MAX_CI_READS: usize = 4;
/// At most this many fresh reads a scoped step's input fingerprint costs per
/// repo per tick (#16722): a PR's trusted comments or formal reviews it did
/// not read above, or a base branch's tip. A step past the budget carries no
/// inputs that tick and reads again on the next.
pub const MAX_INPUT_READS: usize = 6;
/// How long a base branch's tip is reused for the kinds that read it (#16722,
/// [`BASE_KINDS`]): one read per base for the window, however many steps
/// draw, so a busy repo pays six an hour and a quiet tick none. A base that
/// moves inside the window is seen at the next read after it, so it delays a
/// held merge step by at most this, never holds it.
///
/// [`BASE_KINDS`]: super::input_fingerprint::BASE_KINDS
pub const BASE_TIP_TTL: Duration = Duration::from_secs(10 * 60);
/// How long a PR's formal reviews are reused (#16722). A listing is also
/// keyed on the row's `updated_at`, which a new review moves, so this only
/// bounds how long a change the row does not show (a review dismissed, its
/// body edited) can go unseen.
pub const REVIEWS_TTL: Duration = Duration::from_secs(10 * 60);

const ISSUE: &str = concat!("loom", ":issue");
const CURATED: &str = concat!("loom", ":curated");

/// The per-issue facts read from the forge.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IssueFacts {
    /// Issue → its merged closing PR (landed, not yet kept by Curator).
    pub landed: HashMap<u32, u32>,
    /// Issues whose red-main-fix marker counts: promoted, or filed by a
    /// trusted author.
    pub red_fix: HashSet<u32>,
}

/// One workspace's draw inputs, and what else the tick reads from it.
#[derive(Debug, Clone, Default)]
pub struct Gathered {
    /// The merge mode used to gather this tick, also used to size the merge lane.
    pub queue_mode: bool,
    /// The forge slug.
    pub slug: String,
    pub inputs: Vec<DrawInput>,
    /// The Champion re-evaluation ladder's due times, from the bodies.
    pub ladder: Vec<(u32, StepRole, DateTime<Utc>)>,
    /// The same ladder records' rung and raw `next`, by item number (#12918).
    pub reevals: HashMap<u32, super::reeval_ladder::Reeval>,
    /// Creation times by number.
    pub created_at: HashMap<u32, String>,
    /// The open-PR listing answered. When it did not, a PR linked only by
    /// its Builder branch is invisible, so the tick draws no Builder step in
    /// the repo (a duplicate build is worse than a tick's wait).
    pub pulls_complete: bool,
    /// The item listing failed and the rows are the last good one
    /// ([`LAST_GOOD_TTL`] old at most).
    pub stale_listing: bool,
    /// The repo's review lane is parked on this cause (#15971): its Judge
    /// and Doctor steps leave the pool.
    pub parked: Option<super::review_lane_park::Cause>,
}

/// How old a last good listing may be and still stand in for a failed one.
/// A fleet-wide forge outage (a secondary rate limit) would otherwise stop
/// every item dispatch everywhere; a short window rides it out. The
/// non-Builder claims (the role-keyed lease) re-read the forge; a Builder
/// claim is a blind label flip, so no Builder step is drawn from it
/// ([`Gathered::stale_listing`]).
pub const LAST_GOOD_TTL: Duration = Duration::from_secs(10 * 60);

type LastGood = HashMap<String, (Instant, Vec<RestIssue>)>;

fn last_good() -> &'static Mutex<LastGood> {
    static CACHE: OnceLock<Mutex<LastGood>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The listing, or on its failure the last good one while it is fresh.
fn listing_or_last_good(
    slug: &str,
    listing: anyhow::Result<Vec<RestIssue>>,
) -> anyhow::Result<(Vec<RestIssue>, bool)> {
    let mut cache = last_good()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match listing {
        Ok(rows) => {
            cache.insert(slug.to_string(), (Instant::now(), rows.clone()));
            Ok((rows, false))
        }
        Err(e) => match cache.get(slug) {
            Some((at, rows)) if at.elapsed() < LAST_GOOD_TTL => {
                log::warn!(
                    "work_finder: {slug}: step listing failed ({e:#}); using the listing from \
                     {}s ago",
                    at.elapsed().as_secs()
                );
                Ok((rows.clone(), true))
            }
            _ => Err(e),
        },
    }
}

type LastGoodPulls = HashMap<String, (Instant, Vec<RestPull>)>;

fn last_good_pulls() -> &'static Mutex<LastGoodPulls> {
    static CACHE: OnceLock<Mutex<LastGoodPulls>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The open-PR listing, or on its failure the last good one while it is
/// fresh (#12074), and whether this tick's listing answered. A shed listing
/// (a reader back-off) then keeps the PR set (heads for the CI hold, branch
/// links, authors) instead of emptying it. It never vouches for a Builder
/// step: the second value stays `false`, so [`super::driver::shape_pool`]
/// still holds Builders (#12025).
pub fn pulls_or_last_good(
    slug: &str,
    listing: anyhow::Result<Vec<RestPull>>,
) -> (Vec<RestPull>, bool) {
    let mut cache = last_good_pulls()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match listing {
        Ok(pulls) => {
            cache.insert(slug.to_string(), (Instant::now(), pulls.clone()));
            (pulls, true)
        }
        Err(_) => match cache.get(slug) {
            Some((at, pulls)) if at.elapsed() < LAST_GOOD_TTL => (pulls.clone(), false),
            _ => (Vec::new(), false),
        },
    }
}

fn has(labels: &[String], label: &str) -> bool {
    labels.iter().any(|l| l == label)
}

fn parse_time(s: Option<&str>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s?)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// A body carries the red-main-fix marker at the start of a line.
#[must_use]
pub fn has_red_fix_marker(body: Option<&str>) -> bool {
    body.is_some_and(|b| {
        b.lines().any(|l| {
            l.trim_start()
                .starts_with(crate::work_finder::main_red_fix::MAIN_RED_FIX_MARKER)
        })
    })
}

/// The tracker marker (#10886): a living tracker, never drawn as work.
const TRACKER_MARKER: &str = "<!-- loom:tracker -->";

/// A body carries the tracker marker alone on a line, outside a code fence
/// (`label-state-machine.md` § "Tracker marker"); a quoted or inline mention
/// does not count.
#[must_use]
pub fn has_tracker_marker(body: Option<&str>) -> bool {
    body.is_some_and(|b| {
        crate::merge_pr::refs::strip_fenced_code_blocks(b)
            .lines()
            .any(|l| l.trim() == TRACKER_MARKER)
    })
}

/// Whether the daemon writer `site` must NOT re-add `loom:issue` to `issue`
/// in `root` (Issue #16162): a tracker is never work, so a restore that
/// re-arms one buys a Builder draw and a Guide strip per pass, and the write
/// on gf180-ldo#79 (2026-11-28) could not be attributed after the fact. So
/// the one line this logs names the writer — site, issue, repo — and
/// skipping the write is the suppression. A body the site could not read
/// fails open: the write goes ahead, and that is logged too.
#[must_use]
pub(crate) fn tracker_restore_veto(
    site: &str,
    root: &Path,
    issue: u32,
    body: Option<&str>,
) -> bool {
    let Some(body) = body else {
        log::warn!(
            "{site}: the body of #{issue} in {} could not be read — re-adding `loom:issue` \
             unchecked (fail-open, #16162)",
            root.display()
        );
        return false;
    };
    if !has_tracker_marker(Some(body)) {
        return false;
    }
    log::info!(
        "{site}: NOT re-adding `loom:issue` to #{issue} in {} — the issue body carries the \
         tracker marker, and a living tracker is never work (#16162)",
        root.display()
    );
    true
}

/// A PR as the classifier reads it, from an issue-listing row alone: its
/// body links it, its branch cannot (head unknown).
#[must_use]
pub fn pull_from_row(row: &RestIssue, markers: PullMarkers) -> PullInput {
    PullInput {
        number: row.number,
        labels: row.labels.clone(),
        body: row.body.clone(),
        head_ref: None,
        base_ref: None,
        same_repo: false,
        author_untrusted: false,
        linkage_unverified: true,
        queued: false,
        draft: row.draft,
        markers,
    }
}

/// The classifier's inputs from the open issue rows, the PRs and the facts.
/// Pure.
#[must_use]
pub fn build_inputs(
    rows: &[RestIssue],
    pulls: Vec<PullInput>,
    facts: &IssueFacts,
    repo: RepoInput,
    host: HostInput,
) -> Inputs {
    let issues = rows
        .iter()
        .filter(|r| !r.is_pull_request)
        .map(|r| {
            let park = step_item::park_kind(&r.labels, r.body.as_deref());
            IssueInput {
                number: r.number,
                labels: r.labels.clone(),
                park,
                capabilities: match (park, r.body.as_deref()) {
                    (ParkKind::Capability, Some(body)) => step_item::declared_capabilities(body),
                    _ => Vec::new(),
                },
                merged_links: facts
                    .landed
                    .get(&r.number)
                    .map(|&pr| {
                        vec![MergedLink {
                            pr,
                            kind: LinkKind::Closes,
                        }]
                    })
                    .unwrap_or_default(),
                markers: IssueMarkers::default(),
                red_fix: facts.red_fix.contains(&r.number),
                tracker: has_tracker_marker(r.body.as_deref()),
            }
        })
        .collect();
    Inputs {
        issues,
        pulls,
        repo,
        host,
    }
}

/// The label naming the stage an item is in, whose entry time is its age;
/// `None` reads its creation time.
#[must_use]
pub fn stage_label(state: ItemState) -> Option<&'static str> {
    Some(match state {
        ItemState::Triage => concat!("loom", ":triage"),
        ItemState::DecisionMalformed => concat!("loom", ":decision-malformed"),
        ItemState::Curated => CURATED,
        ItemState::Ready => ISSUE,
        ItemState::Blocked | ItemState::Held => concat!("loom", ":blocked"),
        ItemState::ReviewRequested => concat!("loom", ":review-requested"),
        ItemState::ChangesRequested => concat!("loom", ":changes-requested"),
        ItemState::Approved => concat!("loom", ":pr"),
        _ => return None,
    })
}

/// The draw's inputs for `items`, reading each item's priority labels and
/// creation time from its rows; `entry` answers a stepped item's stage entry
/// from its target's row and stage label.
pub fn draw_inputs(
    items: Vec<Item>,
    rows: &[RestIssue],
    mut entry: impl FnMut(&RestIssue, &'static str) -> Option<StageEntry>,
) -> Vec<DrawInput> {
    let by_number: HashMap<u32, &RestIssue> = rows.iter().map(|r| (r.number, r)).collect();
    items
        .into_iter()
        .map(|item| {
            let own = item
                .issue
                .or(item.pr)
                .and_then(|n| by_number.get(&n).copied());
            let stage_entry = item
                .target()
                .and_then(|n| by_number.get(&n).copied())
                .zip(stage_label(item.state))
                .and_then(|(row, label)| entry(row, label));
            DrawInput {
                labels: own.map(|r| r.labels.clone()).unwrap_or_default(),
                host_constraint: own.map_or_else(HostConstraint::default, |r| {
                    crate::host_affinity::host_constraint(&r.labels, r.body.as_deref())
                }),
                created_at: own.and_then(|r| parse_time(r.created_at.as_deref())),
                stage_entry,
                item,
            }
        })
        .collect()
}

/// The Champion re-evaluation ladder's due times in the rows' bodies: a
/// curated issue's for a promote step, a PR's for a merge step (#11900).
/// Read at `now`: a marker written under the pre-#12513 ladder is due `now`
/// ([`super::reeval_ladder::Reeval::due_at`]).
#[must_use]
pub fn ladder_due(rows: &[RestIssue], now: DateTime<Utc>) -> Vec<(u32, StepRole, DateTime<Utc>)> {
    rows.iter()
        .filter_map(|r| {
            let role = if r.is_pull_request {
                StepRole::ChampionMerge
            } else {
                StepRole::ChampionPromote
            };
            let due = super::reeval_ladder::due(r.body.as_deref()?, role, now)?;
            Some((r.number, role, due))
        })
        .collect()
}

/// The ladder record each row's body carries, by number (#12918): the one
/// [`ladder_due`] reads (a PR's `champion_merge`, an issue's
/// `champion_promote`), with its rung and its raw `next`. Read at `now` for
/// the choice between several records, as [`ladder_due`] does.
#[must_use]
pub fn ladder_state(
    rows: &[RestIssue],
    now: DateTime<Utc>,
) -> HashMap<u32, super::reeval_ladder::Reeval> {
    rows.iter()
        .filter_map(|r| {
            let role = if r.is_pull_request {
                StepRole::ChampionMerge
            } else {
                StepRole::ChampionPromote
            };
            let record = super::reeval_ladder::parse(r.body.as_deref()?)
                .into_iter()
                .filter(|e| e.step == role)
                .max_by_key(|e| e.due_at(now))?;
            Some((r.number, record))
        })
        .collect()
}

/// Turn every Judge step whose PR head has CI pending into a
/// [`PassReason::CiPending`] pass (#12042), and return how many it held.
/// `heads` maps a PR to its head SHA (a PR with none is drawn unread);
/// `known` is a cached answer, free; `read` asks the forge and is called at
/// most `max_reads` times. A head past the budget is drawn. Pure.
pub fn hold_ci_pending(
    items: &mut [Item],
    heads: &HashMap<u32, String>,
    max_reads: usize,
    mut known: impl FnMut(&str) -> Option<bool>,
    mut read: impl FnMut(&str) -> bool,
) -> usize {
    let mut reads = 0usize;
    let mut held = 0usize;
    for item in items.iter_mut() {
        if item.step() != Some(Step::Judge) {
            continue;
        }
        let Some(head) = item.target().and_then(|pr| heads.get(&pr)) else {
            continue;
        };
        let pending = known(head).unwrap_or_else(|| {
            if reads < max_reads {
                reads += 1;
                read(head)
            } else {
                false
            }
        });
        if pending {
            item.verdict = Verdict::Pass(PassReason::CiPending);
            held += 1;
        }
    }
    held
}

/// Turn every Judge step whose PR the no-verdict backstop holds (#11855,
/// #15097) into a [`PassReason::BackstopHeld`] pass, and return how many it
/// held — the step draw's copy of `pr_planning`'s `backstop_holds` rule, so
/// a held PR stops spending the tick's draw slots and a pre-claim subprocess
/// only to be refused `EXIT_BACKSTOP`. One rule, not a second: the hold is
/// [`crate::judge_backstop::hold_from_comments`] over the PR's trusted
/// comments. `heads` maps a PR to its head SHA and `labels` to its label
/// set; `known` asks the cache for a PR's trusted comments (free), `read`
/// asks the forge and is called at most `max_reads` times. Fails open: a PR
/// with no head or labels, past the budget, or whose comments cannot be
/// read is drawn — the pre-claim's own backstop still stands it down. Pure.
pub fn hold_judge_backstop(
    items: &mut [Item],
    heads: &HashMap<u32, String>,
    labels: &HashMap<u32, Vec<String>>,
    max_reads: usize,
    now: DateTime<Utc>,
    mut known: impl FnMut(u32) -> Option<Vec<serde_json::Value>>,
    mut read: impl FnMut(u32) -> Option<Vec<serde_json::Value>>,
) -> usize {
    let mut reads = 0usize;
    let mut held = 0usize;
    for item in items.iter_mut() {
        if item.step() != Some(Step::Judge) || item.second_review.is_some() {
            continue;
        }
        let Some(pr) = item.target() else { continue };
        let (Some(head), Some(labels)) = (heads.get(&pr), labels.get(&pr)) else {
            continue;
        };
        let comments: Option<Vec<serde_json::Value>> = match known(pr) {
            Some(cached) => Some(cached),
            None if reads < max_reads => {
                reads += 1;
                read(pr)
            }
            None => None,
        };
        let Some(comments) = comments else { continue };
        let names: Vec<&str> = labels.iter().map(String::as_str).collect();
        if crate::judge_backstop::hold_from_comments(&comments, head, &names, now).is_some() {
            item.verdict = Verdict::Pass(PassReason::BackstopHeld);
            held += 1;
        }
    }
    held
}

/// Whether a head's snapshot check summary holds a Judge step (#12317): the
/// same rule as `ci_pending_at_sha` (pending, and started inside the 6-hour
/// window of #12003), evaluated on the summary's newest run time. A
/// `success` or `failure` summary never holds; a pending one with no usable
/// start stamp counts as stuck, as the live read does. Pure.
#[must_use]
pub fn summary_pending(checks: &crate::discovery::Checks, now: DateTime<Utc>) -> bool {
    checks.state.eq_ignore_ascii_case("pending")
        && crate::judge_backstop::pending_exempts(
            std::slice::from_ref(&checks.started_at.clone().unwrap_or_default()),
            now,
        )
}

/// Each PR's head → whether its snapshot check summary holds a Judge step.
/// A head the snapshot carries no summary for is absent (the caller falls
/// back to a conditional read). Pure.
#[must_use]
pub fn summary_verdicts(
    heads: &HashMap<u32, String>,
    extras: &std::collections::BTreeMap<u32, crate::discovery::ItemExtras>,
    now: DateTime<Utc>,
) -> HashMap<String, bool> {
    heads
        .iter()
        .filter_map(|(n, sha)| {
            let checks = extras.get(n)?.checks.as_ref()?;
            Some((sha.clone(), summary_pending(checks, now)))
        })
        .collect()
}

/// What the draw read of one PR, for [`step_fingerprint`] (#16722).
#[derive(Debug, Clone, Default)]
pub struct PrReads<'a> {
    /// The PR's head, from the open-PR listing.
    pub head: Option<&'a str>,
    /// The snapshot's check summary at the head (a worklist repo only).
    pub summary: Option<&'a crate::discovery::Checks>,
    /// The PR's trusted comments with the listing's total comment count, from
    /// the cache for the row's `updated_at`.
    pub listing: Option<(Vec<serde_json::Value>, u32)>,
    /// The base branch's tip, for the kinds that read it
    /// ([`super::input_fingerprint::needs_base`]).
    pub base: Option<&'a str>,
    /// The PR's trusted formal reviews.
    pub reviews: Option<Vec<serde_json::Value>>,
    pub now: DateTime<Utc>,
}

/// The input fingerprint of a `kind` step on the PR whose issue-listing
/// `row` this is (#16722, [`super::input_fingerprint`]), from what the draw
/// read ([`PrReads`]), or `None` when any input is missing: the PR's `head`
/// from the open-PR listing, the row (labels, comment count), the snapshot's
/// check `summary` at the head (a worklist repo only), the trusted comment
/// `listing` (and the listing's total count), the trusted formal `reviews`,
/// and the `base` tip for the kinds that read it. The listing counts only
/// when its total equals the row's own comment count: a listing read before
/// a comment the row already counts (a 30 s read cache, a lagging gateway)
/// is stale, and a stale input must never compare equal. A summary whose
/// state is `none` (no deciding check rows at the head, e.g. every run ended
/// `startup_failure`) or empty sends nothing either: the step's answer there
/// turns on the head's age (`judge.md` §"Pending is not always running"),
/// which no input records, so equal inputs would hold it past the point
/// where it re-triggers or parks. No forge read. Pure.
#[must_use]
pub fn step_fingerprint(
    kind: &str,
    row: &RestIssue,
    reads: PrReads<'_>,
) -> Option<super::input_fingerprint::InputFingerprint> {
    use super::input_fingerprint::{
        checks_field, labels_field, needs_base, trusted_from_comments, trusted_from_reviews,
    };
    let head = reads.head.filter(|h| !h.is_empty())?;
    let summary = reads.summary.filter(|s| {
        let state = s.state.trim();
        !state.is_empty() && !state.eq_ignore_ascii_case("none")
    })?;
    let (comments, _) = reads.listing.filter(|(_, total)| *total == row.comments)?;
    let base = if needs_base(kind) {
        Some(reads.base.filter(|b| !b.is_empty())?.to_string())
    } else {
        None
    };
    let fingerprint = super::input_fingerprint::InputFingerprint {
        head: Some(head.to_string()),
        base,
        labels: Some(labels_field(row.labels.iter().map(String::as_str))),
        checks: Some(checks_field(
            &summary.state,
            summary_pending(summary, reads.now),
            summary.started_at.as_deref(),
        )),
        trusted: Some(trusted_from_comments(&comments)?),
        reviews: Some(trusted_from_reviews(&reads.reviews?)?),
    };
    fingerprint.is_complete_for(kind).then_some(fingerprint)
}

/// A PR's trusted comments with the listing's total comment count.
pub type CommentListing = (Vec<serde_json::Value>, u32);

/// Where [`fill_step_inputs`] reads each scoped step's PR (#16722): the
/// draw's own reads, and the two listings it may still fetch.
pub struct InputSource<'a> {
    pub heads: &'a HashMap<u32, String>,
    /// The snapshot's per-PR check summaries (`None` off the worklist).
    pub summaries: Option<&'a std::collections::BTreeMap<u32, crate::discovery::ItemExtras>>,
    /// Each PR's base branch tip, for the kinds that read it.
    pub bases: &'a HashMap<u32, String>,
    pub now: DateTime<Utc>,
    /// The PR's trusted comments and the listing's total, for its row.
    pub listing: &'a mut dyn FnMut(&RestIssue) -> Option<CommentListing>,
    /// The PR's trusted formal reviews.
    pub reviews: &'a mut dyn FnMut(u32) -> Option<Vec<serde_json::Value>>,
}

/// Set [`Item::inputs`] on every drawn step the captain compares by input
/// whose inputs were read whole ([`step_fingerprint`]), and return how many
/// it set. `rows` are the issue-listing rows. The two listings are asked for
/// only a step whose head, row and check summary are in hand, in that order,
/// so a step that cannot complete costs no read. A step passed for this tick
/// is not asked at all, and every step of another kind keeps `None` and its
/// captain hold stays time-only. So does a Judge step drawn as an independent
/// second review (#16709, [`Item::second_review`]): at the head the first
/// Judge approved, with nothing else moved, its inputs would equal the first
/// review's, and an input-equal captain hold would suppress the very review
/// the second-runtime proof waits for. Pure.
pub fn fill_step_inputs(
    items: &mut [Item],
    rows: &[RestIssue],
    source: &mut InputSource<'_>,
) -> usize {
    use super::input_fingerprint::{is_scoped, needs_base};
    let Some(summaries) = source.summaries else {
        return 0;
    };
    let by_number: HashMap<u32, &RestIssue> = rows
        .iter()
        .filter(|r| r.is_pull_request)
        .map(|r| (r.number, r))
        .collect();
    let mut set = 0usize;
    for item in items.iter_mut() {
        let Some(kind) = item.step().map(|s| s.as_str()) else {
            continue;
        };
        if !is_scoped(kind) || item.second_review.is_some() {
            continue;
        }
        let Some(pr) = item.target() else { continue };
        let Some(row) = by_number.get(&pr).copied() else {
            continue;
        };
        let summary = summaries.get(&pr).and_then(|e| e.checks.as_ref());
        if summary.is_none() || !source.heads.contains_key(&pr) {
            continue;
        }
        // Nothing below is asked for a step that could not complete.
        if needs_base(kind) && !source.bases.contains_key(&pr) {
            continue;
        }
        let Some(listing) = (source.listing)(row) else {
            continue;
        };
        // A listing older than a comment the row counts is stale
        // ([`step_fingerprint`]): it can complete nothing, so nothing else
        // is read for the step.
        if listing.1 != row.comments {
            continue;
        }
        let Some(reviews) = (source.reviews)(pr) else {
            continue;
        };
        item.inputs = step_fingerprint(
            kind,
            row,
            PrReads {
                head: source.heads.get(&pr).map(String::as_str),
                summary,
                listing: Some(listing),
                base: source.bases.get(&pr).map(String::as_str),
                reviews: Some(reviews),
                now: source.now,
            },
        );
        set += usize::from(item.inputs.is_some());
    }
    set
}

/// #16709: a Judge step drawn as an independent second review
/// ([`Item::second_review`]) stands only while the PR's live head is the head
/// the first approval approved. Otherwise (the head moved, or is unknown:
/// fail closed) the item goes back to [`Step::ChampionHoldReevaluate`], which
/// it would have been without the second-review row, and asks for nothing.
/// Returns how many it turned back. Pure.
pub fn second_review_at_head(items: &mut [Item], heads: &HashMap<u32, String>) -> usize {
    let mut turned = 0usize;
    for item in items.iter_mut() {
        let Some(review) = item.second_review.as_ref() else {
            continue;
        };
        let at_head = item
            .pr
            .and_then(|pr| heads.get(&pr))
            .is_some_and(|live| crate::verdict_gate::same_sha(live, &review.head));
        if !at_head {
            item.second_review = None;
            item.verdict = Verdict::Step(Step::ChampionHoldReevaluate);
            turned += 1;
        }
    }
    turned
}

/// Turn every [`Step::ChampionHoldReevaluate`] whose PR is still at the head
/// its hold recorded into a [`PassReason::HeldAtHead`] pass (#12900), and
/// return how many it held. Such a run re-reads the same head and ends
/// `held`, a no-op that occupies the repo's `champion_merge` slot.
/// `hold_heads` maps a PR to [`PullMarkers::hold_head`] (already `None` once a
/// release comment followed); `released` names the PRs carrying
/// `loom:auto-merge-ok`. Fails open: a PR with no recorded or current head is
/// drawn. A recorded SHA may be abbreviated, so heads match on prefix.
///
/// A change in the repo's standing authorizations is a release signal too
/// (#12933): `hold_auths` maps a PR to the digest its hold recorded
/// ([`PullMarkers::hold_auth`]) and `current_auth` is the repo's digest now.
/// A hold whose recorded digest differs is drawn once; its re-hold records
/// the current digest. A hold that recorded none (every merge-risk hold, and
/// a legacy critical-file one) keeps the head-only rule (#13008): nothing
/// re-records a digest on the merge-risk path, so drawing it would redraw it
/// on every tick. `current_auth` of `None` (no digest available) keeps the
/// head-only rule too.
///
/// A newer trusted input is a release signal as well (#16722): `newer` names
/// the PRs with a trusted comment after their hold's record that is neither
/// the dispatch's own bookkeeping nor Champion's own output
/// ([`PullMarkers::newer_hold_input`]), or a trusted formal review submitted
/// after it. The head-only pass would otherwise skip a hold forever while a
/// person's comment, or a review, waits to be read; drawn once, the
/// re-evaluation ends `held` again and the captain compares its inputs.
/// Pure.
pub fn hold_at_recorded_head(
    items: &mut [Item],
    heads: &HashMap<u32, String>,
    hold_heads: &HashMap<u32, String>,
    hold_auths: &HashMap<u32, String>,
    current_auth: Option<&str>,
    released: &HashSet<u32>,
    newer: &HashSet<u32>,
) -> usize {
    let mut held = 0usize;
    for item in items.iter_mut() {
        if item.step() != Some(Step::ChampionHoldReevaluate) {
            continue;
        }
        let Some(pr) = item.target() else { continue };
        if released.contains(&pr) || newer.contains(&pr) {
            continue;
        }
        let (Some(head), Some(recorded)) = (heads.get(&pr), hold_heads.get(&pr)) else {
            continue;
        };
        let moved = current_auth.is_some_and(|cur| {
            hold_auths
                .get(&pr)
                .is_some_and(|recorded| recorded.as_str() != cur)
        });
        if moved {
            continue;
        }
        if !recorded.is_empty() && (head.starts_with(recorded) || recorded.starts_with(head)) {
            item.verdict = Verdict::Pass(PassReason::HeldAtHead);
            held += 1;
        }
    }
    held
}

/// Turn every [`Step::ChampionPromote`] whose issue the promotion author gate
/// already holds into a [`PassReason::AuthorGateHeld`] pass (#13142), and
/// return how many it held. Such a draw is a full Champion session that finds
/// the issue still gated and changes nothing. `gates` maps an issue to the
/// [`Stamp`]s of its trusted gate comments; `revs` to the revision of its
/// current title and body. The issue is held while one stamp names that
/// revision and the current trust digest: an edit, a trust change, or a
/// legacy (unstamped) notice makes it drawn once, and its re-gate posts a
/// notice with the new stamp. A trusted `loom:issue` leaves the
/// `ChampionPromote` queue by itself. Fails open: an issue with no readable
/// stamp, revision or trust digest is drawn. Pure.
pub fn hold_author_gated(
    items: &mut [Item],
    gates: &HashMap<u32, Vec<crate::promotion_author::Stamp>>,
    revs: &HashMap<u32, String>,
    trust: Option<&str>,
) -> usize {
    let Some(trust) = trust else { return 0 };
    let mut held = 0usize;
    for item in items.iter_mut() {
        if item.step() != Some(Step::ChampionPromote) {
            continue;
        }
        let Some(n) = item.target() else { continue };
        let (Some(stamps), Some(rev)) = (gates.get(&n), revs.get(&n)) else {
            continue;
        };
        if stamps.iter().any(|s| s.rev == *rev && s.trust == trust) {
            item.verdict = Verdict::Pass(PassReason::AuthorGateHeld);
            held += 1;
        }
    }
    held
}

// ---------------------------------------------------------------------------
// The forge half
// ---------------------------------------------------------------------------

type MarkerCache = HashMap<(String, u32), (Option<String>, PullMarkers)>;

fn marker_cache() -> &'static Mutex<MarkerCache> {
    static CACHE: OnceLock<Mutex<MarkerCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The hold markers of the `loom:blocked` PRs among `rows`, from their
/// trusted comments, cached per `updated_at`, and how many comment reads that
/// took (`loom.discovery.live_reads.markers`, #12317).
fn pull_markers(slug: &str, root: &Path, rows: &[RestIssue]) -> (HashMap<u32, PullMarkers>, u64) {
    let mut out = HashMap::new();
    let mut reads = 0usize;
    let cache = || {
        marker_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let policy = crate::comment_trust::TrustPolicy::for_root(root);
    // #12310: the hold-marker comment reads are discovery.
    let _discovery = crate::gh_invocation::purpose::discovery();
    for row in rows
        .iter()
        .filter(|r| r.is_pull_request && crate::work_finder::is_blocked_hold(&r.labels))
    {
        let key = (slug.to_string(), row.number);
        // The lock is held only for the lookup and the insert, never across
        // the comment read: several repos are gathered at once (#12256).
        let cached = cache()
            .get(&key)
            .filter(|(at, _)| *at == row.updated_at)
            .map(|(_, m)| m.clone());
        if let Some(markers) = cached {
            out.insert(row.number, markers);
            continue;
        }
        if reads >= MAX_MARKER_READS {
            continue;
        }
        reads += 1;
        // The one read the input fingerprint's comment listing takes too
        // (#16722): it fills both caches, so a held PR's comments are read
        // once per `updated_at`.
        let Some(trusted) = backstop_comments_read(slug, root, row.number, &row.updated_at) else {
            continue;
        };
        let markers = PullMarkers::from_trusted(&TrustedComments::filtered(&policy, trusted));
        cache().insert(key, (row.updated_at.clone(), markers.clone()));
        out.insert(row.number, markers);
    }
    (out, reads as u64)
}

type GateCache = HashMap<(String, u32), (Option<String>, Vec<crate::promotion_author::Stamp>)>;

fn gate_cache() -> &'static Mutex<GateCache> {
    static CACHE: OnceLock<Mutex<GateCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The gate stamps of the trusted comments on the curated issues among
/// `numbers` (the `ChampionPromote` candidates), cached per `updated_at`, at
/// most [`MAX_MARKER_READS`] reads per tick. An issue whose comments cannot
/// be read, or are past the budget, is absent: it is drawn.
fn gate_stamps(
    slug: &str,
    root: &Path,
    rows: &[RestIssue],
    numbers: &[u32],
) -> HashMap<u32, Vec<crate::promotion_author::Stamp>> {
    let mut out = HashMap::new();
    let mut reads = 0usize;
    let cache = || {
        gate_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let policy = crate::comment_trust::TrustPolicy::for_root(root);
    // #12310: the gate-marker comment reads are discovery.
    let _discovery = crate::gh_invocation::purpose::discovery();
    for row in rows
        .iter()
        .filter(|r| numbers.contains(&r.number) && r.comments > 0)
    {
        let key = (slug.to_string(), row.number);
        let cached = cache()
            .get(&key)
            .filter(|(at, _)| *at == row.updated_at)
            .map(|(_, s)| s.clone());
        if let Some(stamps) = cached {
            out.insert(row.number, stamps);
            continue;
        }
        if reads >= MAX_MARKER_READS {
            continue;
        }
        reads += 1;
        let Some(trusted) = crate::comment_trust::records::fetch_trusted_comments(
            slug,
            &row.number.to_string(),
            root,
            true,
        ) else {
            continue;
        };
        let stamps: Vec<_> = TrustedComments::filtered(&policy, trusted)
            .bodies()
            .iter()
            .filter_map(|b| crate::promotion_author::Stamp::parse(b))
            .collect();
        cache().insert(key, (row.updated_at.clone(), stamps.clone()));
        out.insert(row.number, stamps);
    }
    out
}

/// A PR's trusted comments cached for its row's `updated_at`, with the
/// listing's total comment count (every author), when it parsed (#16722).
type BackstopCache = HashMap<(String, u32), (Option<String>, Vec<serde_json::Value>, Option<u32>)>;

fn backstop_cache() -> &'static Mutex<BackstopCache> {
    static CACHE: OnceLock<Mutex<BackstopCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The trusted comments of PR `pr` of `slug` cached for its row's
/// `updated_at` ([`pull_markers`]' cache rule), for the backstop check
/// (#15097); `None` when not cached. The lock is held for the lookup only.
pub(super) fn backstop_comments_cached(
    slug: &str,
    pr: u32,
    updated_at: &Option<String>,
) -> Option<Vec<serde_json::Value>> {
    backstop_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(slug.to_string(), pr))
        .filter(|(at, _, _)| at == updated_at)
        .map(|(_, comments, _)| comments.clone())
}

/// [`backstop_comments_cached`] with the listing's total comment count, for
/// the step's input fingerprint (#16722). `None` when nothing is cached for
/// this `updated_at`, or the count is unknown. The lock is held for the
/// lookup only.
pub(super) fn backstop_listing_cached(
    slug: &str,
    pr: u32,
    updated_at: &Option<String>,
) -> Option<(Vec<serde_json::Value>, u32)> {
    backstop_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(slug.to_string(), pr))
        .filter(|(at, _, _)| at == updated_at)
        .and_then(|(_, comments, total)| Some((comments.clone(), (*total)?)))
}

/// The trusted comments of PR `pr` of `slug`, read from the forge and cached
/// for its row's `updated_at` (#15097); `None` when they cannot be read (the
/// step is drawn). The lock is held for the insert only, never across the
/// comment read.
pub(super) fn backstop_comments_read(
    slug: &str,
    root: &Path,
    pr: u32,
    updated_at: &Option<String>,
) -> Option<Vec<serde_json::Value>> {
    // #12310: the backstop comment reads are discovery.
    let _discovery = crate::gh_invocation::purpose::discovery();
    // The same read `fetch_trusted_comments` makes, kept whole long enough
    // to count every comment (#16722: the fingerprint's completeness check).
    let listing =
        crate::comment_trust::records::fetch_comment_listing(slug, &pr.to_string(), root, true)?;
    let comments = crate::comment_trust::TrustPolicy::for_root(root).trusted_listing(&listing)?;
    let total =
        crate::comment_trust::parse_listing(&listing).and_then(|all| u32::try_from(all.len()).ok());
    backstop_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert((slug.to_string(), pr), (updated_at.clone(), comments.clone(), total));
    Some(comments)
}

/// Spend one of a tick's [`MAX_INPUT_READS`] on a scoped step's inputs
/// (#16722); `None` when none is left, so the step carries none this tick.
fn take_input_read(budget: &std::cell::Cell<usize>) -> Option<()> {
    (budget.get() > 0).then(|| budget.set(budget.get() - 1))
}

/// A PR's formal reviews as last read (#16722): the row's `updated_at` they
/// were read for, when, and the trusted reviews (`None` is never stored: a
/// failed read is not kept).
type ReviewCache =
    HashMap<(String, u32), (Option<String>, Instant, Option<Vec<serde_json::Value>>)>;

fn review_cache() -> &'static Mutex<ReviewCache> {
    static CACHE: OnceLock<Mutex<ReviewCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The trusted formal reviews of PR `pr` of `slug` when a listing is cached
/// for its row's `updated_at` and no older than [`REVIEWS_TTL`]; `None`
/// otherwise. The lock is held for the lookup only.
fn reviews_cached(
    slug: &str,
    pr: u32,
    updated_at: &Option<String>,
) -> Option<Vec<serde_json::Value>> {
    review_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(slug.to_string(), pr))
        .filter(|(at_row, at, _)| at_row == updated_at && at.elapsed() < REVIEWS_TTL)
        .and_then(|(_, _, reviews)| reviews.clone())
}

/// The trusted formal reviews of PR `pr` of `slug`, read from the forge and
/// cached for its row's `updated_at` (#16722); `None` when they cannot be
/// read, and then not cached, so the next tick may try again. An uncached
/// read: the 30 s read cache could hand back a listing older than a review
/// the row already counts. The lock is held for the insert only.
fn reviews_read(
    slug: &str,
    root: &Path,
    pr: u32,
    updated_at: &Option<String>,
) -> Option<Vec<serde_json::Value>> {
    // #12310: the review reads are discovery.
    let _discovery = crate::gh_invocation::purpose::discovery();
    let stdout =
        crate::comment_trust::records::fetch_review_listing(slug, &pr.to_string(), root, false)?;
    let reviews = crate::comment_trust::TrustPolicy::for_root(root).trusted_records(&stdout)?;
    review_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            (slug.to_string(), pr),
            (updated_at.clone(), Instant::now(), Some(reviews.clone())),
        );
    Some(reviews)
}

/// Whether a trusted review in `reviews` was submitted after
/// `recorded_at` (#16722): both RFC 3339 stamps as the forge sends them (a
/// review's `submitted_at`, the hold record comment's `created_at`). A stamp
/// that does not parse proves nothing: the answer is `false`. Pure.
#[must_use]
pub fn review_after(reviews: &[serde_json::Value], recorded_at: &str) -> bool {
    let Some(recorded) = parse_time(Some(recorded_at)) else {
        return false;
    };
    reviews.iter().any(|r| {
        r.get("submitted_at")
            .and_then(serde_json::Value::as_str)
            .and_then(|s| parse_time(Some(s)))
            .is_some_and(|submitted| submitted > recorded)
    })
}

/// A base branch's tip as last read for a repository (#16722): when it was
/// read, and the tip (`None`: the read failed, kept as long as a good one,
/// so a base the forge will not answer is not asked every tick).
type BaseTipCache = HashMap<(String, String), (Instant, Option<String>)>;

fn base_tip_cache() -> &'static Mutex<BaseTipCache> {
    static CACHE: OnceLock<Mutex<BaseTipCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The tip of branch `base` of `slug`, as last read inside [`BASE_TIP_TTL`],
/// else read now when `budget` has a read to spare (it spends one), else
/// `None`. The lock is held for the lookup and for the insert, never across
/// the read.
fn base_tip_cached(
    slug: &str,
    root: &Path,
    base: &str,
    budget: &std::cell::Cell<usize>,
) -> Option<String> {
    let key = (slug.to_string(), base.to_string());
    let cached = base_tip_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
        .filter(|(at, _)| at.elapsed() < BASE_TIP_TTL)
        .map(|(_, tip)| tip.clone());
    if let Some(tip) = cached {
        return tip;
    }
    if budget.get() == 0 {
        return None;
    }
    budget.set(budget.get() - 1);
    let tip = base_tip_read(slug, root, base);
    base_tip_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key, (Instant::now(), tip.clone()));
    tip
}

/// `GET repos/{slug}/git/ref/heads/{base}`: the commit the branch points at,
/// lowercased; `None` when the read fails or names anything else.
fn base_tip_read(slug: &str, root: &Path, base: &str) -> Option<String> {
    // #12310: the base-tip read is discovery.
    let _discovery = crate::gh_invocation::purpose::discovery();
    let path = format!("repos/{slug}/git/ref/heads/{base}");
    let outcome = crate::script_helpers::gh_read("step.base_tip", &["api", &path], root, true);
    let out = outcome.ok_output()?;
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let object = value.get("object")?;
    if object.get("type").and_then(serde_json::Value::as_str) != Some("commit") {
        return None;
    }
    object
        .get("sha")
        .and_then(serde_json::Value::as_str)
        .filter(|sha| !sha.is_empty())
        .map(str::to_ascii_lowercase)
}

/// One workspace's items, read from the forge (module docs). `Ok(None)` when
/// the workspace has no forge target (a hermetic fixture). `main_red` gets
/// the repo's red-main-fix issues (trusted or promoted) and answers whether
/// `main` counts as red (`work_finder::main_red_fix::evaluate`, which also
/// runs the fix escalation and the auto-filed fix).
///
/// # Errors
/// The listing's: the set is all-or-nothing.
pub fn gather(
    root: &Path,
    registry: &Arc<Mutex<SweepRegistry>>,
    snapshot: &TickSnapshot,
    main_red: impl FnOnce(Vec<crate::work_finder::WorkItem>) -> bool,
    held_capabilities: &BTreeSet<String>,
    provider: &mut StageEntryProvider,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<Gathered>> {
    Ok(list(root, registry, snapshot, main_red, held_capabilities)?
        .map(|l| finish(l, root, provider, now)))
}

/// Update the approved PRs from one tick's live queue entries, after the
/// full-pull / issue-row join so both sources use the same lookup. Return
/// the PRs still unknown: only a Champion merge needs to wait for proof of
/// absence. Other work (including revocation) can proceed.
fn read_queue_membership(
    mode: Result<MergeMode, MergeModeError>,
    gh: &Path,
    slug: &str,
    pulls: &mut [PullInput],
) -> HashSet<u32> {
    if matches!(mode, Ok(MergeMode::Direct)) {
        return HashSet::new();
    }
    let approved_labels = crate::label_registry::embedded_aliases("loom:pr");
    let approved: Vec<_> = pulls
        .iter_mut()
        .filter(|p| {
            p.labels
                .iter()
                .any(|l| approved_labels.contains(&l.as_str()))
        })
        .collect();
    if approved.is_empty() {
        return HashSet::new();
    }
    let numbers: Vec<_> = approved.iter().map(|p| p.number).collect();
    let known = mode
        .map_err(|e| e.to_string())
        .and_then(|_| GhQueueApi::new(&gh.to_string_lossy(), slug).map_err(|e| e.to_string()))
        .map(|api| api.membership(&numbers))
        .unwrap_or_else(|e| {
            log::warn!("work_finder: {slug}: cannot read merge queue membership: {e}");
            HashMap::new()
        });
    let mut unknown = HashSet::new();
    for p in approved {
        if let Some(&queued) = known.get(&p.number) {
            p.queued = queued;
        } else {
            unknown.insert(p.number);
        }
    }
    unknown
}

/// One workspace's forge half of [`gather`] (#12256): the listings, the
/// facts and the classification, everything but the stage-entry lookups.
/// It touches no state shared across repos but the process caches (each
/// behind its own lock), so the driver runs it for several repos at once.
#[derive(Debug, Clone)]
pub struct Listed {
    queue_mode: bool,
    pub slug: String,
    rows: Vec<RestIssue>,
    items: Vec<Item>,
    pulls_complete: bool,
    stale_listing: bool,
    parked: Option<super::review_lane_park::Cause>,
}

/// [`gather`]'s forge half (module docs, [`Listed`]).
///
/// # Errors
/// The listing's: the set is all-or-nothing.
pub fn list(
    root: &Path,
    registry: &Arc<Mutex<SweepRegistry>>,
    snapshot: &TickSnapshot,
    main_red: impl FnOnce(Vec<crate::work_finder::WorkItem>) -> bool,
    held_capabilities: &BTreeSet<String>,
) -> anyhow::Result<Option<Listed>> {
    let target = registry
        .lock()
        .ok()
        .and_then(|reg| reg.open_pr_listing_target());
    let Some((gh_bin, root_dir, slug)) = target else {
        return Ok(None);
    };
    // The tick's one snapshot is the only place the items come from (#12306).
    // #12310: the open-PR listing is discovery.
    let repo_snapshot = {
        let _discovery = crate::gh_invocation::purpose::discovery();
        snapshot.repo(&Target {
            slug: slug.clone(),
            gh_bin: gh_bin.clone(),
            root_dir: root_dir.clone(),
        })
    };
    let (rows, stale_listing) = listing_or_last_good(
        &slug,
        repo_snapshot
            .as_ref()
            .map(|r| r.rows.clone())
            .map_err(|e| anyhow::anyhow!("{e:#}")),
    )?;
    let policy = crate::comment_trust::TrustPolicy::for_root(root);
    // #12317: a worklist repo's per-PR check summaries.
    let summaries = repo_snapshot
        .as_ref()
        .ok()
        .filter(|r| r.source == crate::discovery::Source::Worklist)
        .map(|r| r.extras.clone());
    let pull_listing = repo_snapshot
        .ok()
        .and_then(|r| r.pulls.clone())
        .ok_or_else(|| anyhow::anyhow!("open-PR listing unavailable"));
    let (pulls, pulls_complete) = pulls_or_last_good(&slug, pull_listing);
    let full: HashMap<u32, RestPull> = pulls.into_iter().map(|p| (p.number, p)).collect();
    let (markers, marker_reads) = pull_markers(&slug, root, &rows);
    let mut pulls: Vec<PullInput> = rows
        .iter()
        .filter(|r| r.is_pull_request)
        .map(|r| {
            let m = markers.get(&r.number).cloned().unwrap_or_default();
            match full.get(&r.number) {
                Some(p) => {
                    let mut pull = PullInput::from_rest(p, &slug, &policy, false, m);
                    pull.linkage_unverified |= !pulls_complete || stale_listing;
                    pull
                }
                None => pull_from_row(r, m),
            }
        })
        .collect();
    let mode = resolve_merge_mode(root).map(|m| m.mode);
    let queue_mode = matches!(mode, Ok(MergeMode::Queue));
    let queue_unknown = read_queue_membership(mode, &gh_bin, &slug, &mut pulls);
    let hold_heads: HashMap<u32, String> = pulls
        .iter()
        .filter_map(|p| p.markers.hold_head.clone().map(|h| (p.number, h)))
        .collect();
    let hold_auths: HashMap<u32, String> = pulls
        .iter()
        .filter_map(|p| p.markers.hold_auth.clone().map(|a| (p.number, a)))
        .collect();
    let hold_ats: HashMap<u32, String> = pulls
        .iter()
        .filter_map(|p| p.markers.hold_at.clone().map(|h| (p.number, h)))
        .collect();
    let newer_inputs: HashSet<u32> = pulls
        .iter()
        .filter(|p| p.markers.newer_hold_input)
        .map(|p| p.number)
        .collect();
    let base_refs: HashMap<u32, String> = full
        .iter()
        .filter_map(|(n, p)| {
            p.base_ref
                .clone()
                .filter(|b| !b.is_empty())
                .map(|b| (*n, b))
        })
        .collect();
    let linked_by_pr: Vec<u32> = pulls
        .iter()
        .flat_map(|p| {
            linked_issues(p.body.as_deref(), p.head_ref.as_deref(), p.same_repo, p.author_untrusted)
                .into_keys()
        })
        .collect();
    let ready: Vec<u32> = rows
        .iter()
        .filter(|r| !r.is_pull_request && has(&r.labels, ISSUE))
        .map(|r| r.number)
        .collect();
    let (landed, landed_reads) =
        crate::work_finder::landed_prefilter::landed_in_counted(registry, &ready, &linked_by_pr);
    let facts = IssueFacts {
        landed: landed.into_iter().collect(),
        red_fix: rows
            .iter()
            .filter(|r| !r.is_pull_request && has_red_fix_marker(r.body.as_deref()))
            .filter(|r| {
                has(&r.labels, ISSUE)
                    || policy.trusts(&crate::comment_trust::Author::new(
                        r.author.as_deref(),
                        r.author_association.as_deref(),
                    ))
            })
            .map(|r| r.number)
            .collect(),
    };
    let fixes = rows
        .iter()
        .filter(|r| facts.red_fix.contains(&r.number))
        .map(|r| {
            let mut item = crate::work_finder::WorkItem::with_created_at(
                r.number,
                r.labels.clone(),
                r.created_at.clone(),
            );
            item.body.clone_from(&r.body);
            item
        })
        .collect();
    let main_red = main_red(fixes);
    let inputs = build_inputs(
        &rows,
        pulls,
        &facts,
        RepoInput { main_red },
        HostInput {
            held_capabilities: held_capabilities.clone(),
            extra_skip_labels: crate::work_finder::resolve_extra_skip_labels_with_config(
                &crate::work_finder::read_work_finder_config(root),
            ),
        },
    );
    let mut items = step_item::classify(&inputs);
    for item in &mut items {
        if item.step() == Some(Step::ChampionMerge)
            && item.pr.is_some_and(|pr| queue_unknown.contains(&pr))
        {
            item.verdict = Verdict::Pass(PassReason::QueueMembershipUnknown);
        }
    }
    let heads: HashMap<u32, String> = full
        .iter()
        .filter_map(|(n, p)| p.head_sha.clone().map(|sha| (*n, sha)))
        .collect();
    let off_head = second_review_at_head(&mut items, &heads);
    if off_head > 0 {
        log::debug!(
            "work_finder: {slug}: {off_head} second-review Judge step(s) back to Champion: the \
             head moved off the approved one"
        );
    }
    // #12317: on a worklist repo the snapshot's check summary answers; a
    // head with none is read once (conditionally) and counted.
    let verdicts = summaries
        .as_ref()
        .map(|extras| summary_verdicts(&heads, extras, Utc::now()));
    let ci_fallbacks = std::cell::Cell::new(0u64);
    let held = hold_ci_pending(
        &mut items,
        &heads,
        MAX_CI_READS,
        |sha| {
            verdicts
                .as_ref()
                .and_then(|v| v.get(sha).copied())
                .or_else(|| crate::pr_planning::ci_pending_cached(&root_dir, sha))
        },
        |sha| {
            if verdicts.is_some() {
                ci_fallbacks.set(ci_fallbacks.get() + 1);
            }
            crate::pr_planning::ci_pending_at_sha(&root_dir, &gh_bin, sha)
        },
    );
    if held > 0 {
        log::debug!("work_finder: {slug}: {held} Judge step(s) held while CI runs at the head");
    }
    // #15097: the no-verdict backstop at the draw itself — the step path's
    // copy of `pr_planning::listing`'s rule, so a held PR's Judge step stops
    // spending a draw and a pre-claim only to be refused `EXIT_BACKSTOP`.
    let judge_prs: Vec<u32> = items
        .iter()
        .filter(|i| i.step() == Some(Step::Judge))
        .filter_map(Item::target)
        .collect();
    let backstop_reads = std::cell::Cell::new(0u64);
    if !judge_prs.is_empty() && crate::judge_backstop::enabled() {
        let rows_of: HashMap<u32, &RestIssue> = rows
            .iter()
            .filter(|r| judge_prs.contains(&r.number))
            .map(|r| (r.number, r))
            .collect();
        let labels: HashMap<u32, Vec<String>> = rows_of
            .values()
            .map(|r| (r.number, r.labels.clone()))
            .collect();
        let backstop = hold_judge_backstop(
            &mut items,
            &heads,
            &labels,
            MAX_MARKER_READS,
            Utc::now(),
            |pr| {
                rows_of
                    .get(&pr)
                    .and_then(|r| backstop_comments_cached(&slug, pr, &r.updated_at))
            },
            |pr| {
                backstop_reads.set(backstop_reads.get() + 1);
                rows_of
                    .get(&pr)
                    .and_then(|r| backstop_comments_read(&slug, root, pr, &r.updated_at))
            },
        );
        if backstop > 0 {
            log::debug!(
                "work_finder: {slug}: {backstop} Judge step(s) held by the no-verdict backstop"
            );
        }
    }
    // #15967: the per-head bound's own `loom:operator` hold lifts on a new
    // head or a change in the head's CI state — exactly one more look.
    let (holds_lifted, hold_reads) = super::hold_release::release_holds(
        &slug,
        root,
        &rows,
        &heads,
        Path::new(&gh_bin),
        Instant::now(),
    );
    if holds_lifted > 0 {
        log::debug!(
            "work_finder: {slug}: {holds_lifted} no-change hold(s) released for one more look"
        );
    }
    // #15971: the repo-level breaker over those holds — once one cause holds
    // enough of the repo's PRs, its Judge and Doctor steps are parked and one
    // operator item names the cause.
    let parked = super::review_lane_park::tick(
        &slug,
        root,
        Path::new(&gh_bin),
        &rows,
        main_red,
        stale_listing,
    );
    let released: HashSet<u32> = rows
        .iter()
        .filter(|r| r.is_pull_request && has(&r.labels, "loom:auto-merge-ok"))
        .map(|r| r.number)
        .collect();
    // #16722: a trusted review submitted after a held PR's record is a
    // release signal for its re-evaluation, beside a newer trusted comment.
    let pr_rows: HashMap<u32, &RestIssue> = rows
        .iter()
        .filter(|r| r.is_pull_request)
        .map(|r| (r.number, r))
        .collect();
    let input_budget = std::cell::Cell::new(MAX_INPUT_READS);
    let mut newer: HashSet<u32> = newer_inputs;
    for pr in items
        .iter()
        .filter(|i| i.step() == Some(Step::ChampionHoldReevaluate))
        .filter_map(Item::target)
    {
        // A hold with no recorded head, or one already released, is drawn
        // anyway: it needs no read.
        let (Some(recorded), Some(_)) = (hold_ats.get(&pr), hold_heads.get(&pr)) else {
            continue;
        };
        let Some(row) = pr_rows.get(&pr).copied() else {
            continue;
        };
        let reviews = reviews_cached(&slug, pr, &row.updated_at).or_else(|| {
            take_input_read(&input_budget)?;
            reviews_read(&slug, root, pr, &row.updated_at)
        });
        if reviews.is_some_and(|r| review_after(&r, recorded)) {
            newer.insert(pr);
        }
    }
    let at_head = hold_at_recorded_head(
        &mut items,
        &heads,
        &hold_heads,
        &hold_auths,
        Some(crate::champion_hold::standing_auth_digest(root).as_str()),
        &released,
        &newer,
    );
    if at_head > 0 {
        log::debug!("work_finder: {slug}: {at_head} held PR(s) unchanged since their hold");
    }
    // #16722: what each drawn scoped step's PR looks like, for the captain
    // to compare. The base tips come first (one read per base), then each
    // step's own listings, asked only for a step the other inputs could
    // complete; a step already passed for this tick is not asked at all.
    let mut bases: HashMap<u32, String> = HashMap::new();
    let on_worklist = summaries.is_some();
    if on_worklist {
        let mut tips: HashMap<&str, Option<String>> = HashMap::new();
        for item in items.iter().filter(|i| {
            i.step()
                .is_some_and(|s| super::input_fingerprint::needs_base(s.as_str()))
        }) {
            let Some(pr) = item.target() else { continue };
            let Some(base) = base_refs.get(&pr) else {
                continue;
            };
            let tip = match tips.get(base.as_str()) {
                Some(tip) => tip.clone(),
                None => {
                    let tip = base_tip_cached(&slug, root, base, &input_budget);
                    tips.insert(base.as_str(), tip.clone());
                    tip
                }
            };
            if let Some(sha) = tip {
                bases.insert(pr, sha);
            }
        }
    }
    let fingerprinted = if on_worklist {
        let mut listing = |row: &RestIssue| {
            backstop_listing_cached(&slug, row.number, &row.updated_at).or_else(|| {
                take_input_read(&input_budget)?;
                backstop_comments_read(&slug, root, row.number, &row.updated_at)?;
                backstop_listing_cached(&slug, row.number, &row.updated_at)
            })
        };
        let mut reviews = |pr: u32| {
            let row = pr_rows.get(&pr).copied()?;
            reviews_cached(&slug, pr, &row.updated_at).or_else(|| {
                take_input_read(&input_budget)?;
                reviews_read(&slug, root, pr, &row.updated_at)
            })
        };
        fill_step_inputs(
            &mut items,
            &rows,
            &mut InputSource {
                heads: &heads,
                summaries: summaries.as_ref(),
                bases: &bases,
                now: Utc::now(),
                listing: &mut listing,
                reviews: &mut reviews,
            },
        )
    } else {
        0
    };
    if fingerprinted > 0 {
        log::debug!("work_finder: {slug}: {fingerprinted} step(s) carry their inputs");
    }
    snapshot.note_live_reads(
        landed_reads,
        marker_reads
            + backstop_reads.get()
            + u64::try_from(hold_reads).unwrap_or(u64::MAX)
            + u64::try_from(MAX_INPUT_READS - input_budget.get()).unwrap_or(u64::MAX),
        ci_fallbacks.get(),
    );
    let promote: Vec<u32> = items
        .iter()
        .filter(|i| i.step() == Some(Step::ChampionPromote))
        .filter_map(Item::target)
        .collect();
    if !promote.is_empty() {
        let revs: HashMap<u32, String> = rows
            .iter()
            .filter(|r| promote.contains(&r.number))
            .map(|r| {
                let rev = crate::promotion_author::revision(
                    r.title.as_deref().unwrap_or_default(),
                    r.body.as_deref().unwrap_or_default(),
                );
                (r.number, rev)
            })
            .collect();
        let gated = hold_author_gated(
            &mut items,
            &gate_stamps(&slug, root, &rows, &promote),
            &revs,
            Some(policy.digest().as_str()),
        );
        if gated > 0 {
            log::debug!("work_finder: {slug}: {gated} curated issue(s) held by the author gate");
        }
    }
    Ok(Some(Listed {
        queue_mode,
        slug,
        rows,
        items,
        pulls_complete,
        stale_listing,
        parked,
    }))
}

/// [`gather`]'s serial half: the stage-entry lookups (one provider, one
/// per-tick events budget, spent in the driver's walk order so it is
/// deterministic) and the draw inputs. Its events reads are bounded by the
/// provider's budget.
pub fn finish(
    listed: Listed,
    root: &Path,
    provider: &mut StageEntryProvider,
    now: DateTime<Utc>,
) -> Gathered {
    let Listed {
        queue_mode,
        slug,
        rows,
        items,
        pulls_complete,
        stale_listing,
        parked,
    } = listed;
    let mut events = GhEventsReader;
    let draw = draw_inputs(items, &rows, |row, label| {
        provider.entry(&mut events, root, &slug, row, label, now)
    });
    if !stale_listing {
        provider.retain_present(&slug, &rows);
    }
    Gathered {
        queue_mode,
        ladder: ladder_due(&rows, now),
        reevals: ladder_state(&rows, now),
        created_at: rows
            .iter()
            .filter_map(|r| r.created_at.clone().map(|c| (r.number, c)))
            .collect(),
        slug,
        inputs: draw,
        pulls_complete,
        stale_listing,
        parked,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "gather_tests.rs"]
mod tests;
