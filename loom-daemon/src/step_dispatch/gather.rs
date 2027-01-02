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
//!   guard. When the PRs cannot be read, a PR row links by its body alone.
//!   The rows also give the build back-off its debt (#17748,
//!   `work_finder::build_backoff`): `review + changes + merge` open PRs,
//!   counted here and recorded for the work finder's next tick — no read of
//!   its own, and none from a stale listing;
//! - **hold and replacement markers** on blocked PRs and stacked conflict
//!   repairs: their trusted comments, cached
//!   per `(repo, PR, updated_at, comment count)`, at most [`MAX_MARKER_READS`] per tick;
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
//! - **a scoped step's inputs** (#16722, `fill_step_inputs`): for every
//!   drawn step the captain compares by input (Judge, Doctor, Champion merge
//!   and hold re-evaluation), the
//!   [`super::input_fingerprint::InputFingerprint`] its claim sends, from the
//!   reads above plus three budgeted ones of its own, each only for a step
//!   the other inputs could complete: the PR's trusted comments when they
//!   were not read above, its trusted formal reviews, and for the kinds that
//!   read the base (the Doctor and the ordinary merge; a hold re-evaluation
//!   does not, #17692), the base branch's tip (one read per base, reused for
//!   [`BASE_TIP_TTL`]). At most [`MAX_INPUT_READS`] fresh reads per repo per
//!   tick; anything missing or stale sends none, and the captain decides by
//!   time. A step already passed for this tick reads nothing.
//! - **a held PR's newer input** (#16722): a trusted review submitted after
//!   the hold's record, read from the same review cache, is a release signal
//!   for `hold_at_recorded_head` beside `loom:auto-merge-ok`, the standing
//!   authorization and a trusted comment after the record.
//!
//! - **the cycle grant** (#17447, [`super::doctor_grant`]): read with the
//!   hold markers of every blocked PR and bound to the PR's vouched head
//!   (a grant for another head, or an unverified listing, admits nothing).
//!   The gather emits the grant's lifecycle spans and closes a granted
//!   cycle that ended in a blocking review: the cap record when the thrash
//!   bound posts none, and the operator routing the consumption took off.
//!
//! - **the Champion ladder's head scope** (#16798, [`ladder_due`]): no
//!   read of its own. A PR's rung, parsed from the
//!   body the listing carries, is compared with the head the open-PR listing
//!   already gave; one written at another head does not hold the PR.
//!
//! - **Champion issue steps** (#18137, [`blockers`]): read each distinct
//!   named blocker once under the tick deadline, using the open listing
//!   where possible. Resolution advances the draw only. Champion still
//!   re-checks the blockers itself (#12078, `champion-targeted.md`).
//!
//! A read that fails or runs out of budget leaves its fact at the value that
//! passes the item (a held PR without its marker reads as `blocked`): never a
//! step the forge did not vouch for.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use super::input_fingerprint::StepInputSkip;
use super::item_draw::DrawInput;
use super::stage_entry::{GhEventsOn, GhEventsReader, StageEntry, StageEntryProvider};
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
    PassReason, PullInput, PullMarkers, RepoInput, Step, TrustedComments, Verdict,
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
/// refused merge or a Doctor step by at most this, never holds it. Each host
/// keeps its own copy, so for the window after a merge two hosts can name
/// different tips for one base; a kind that does not read the base
/// (a hold re-evaluation, #17692) is not affected.
///
/// [`BASE_KINDS`]: super::input_fingerprint::BASE_KINDS
pub const BASE_TIP_TTL: Duration = Duration::from_secs(10 * 60);
/// Bound the age of thread data when the row cannot signal every change,
/// e.g. a review dismissal or a comment added with no count in the worklist.
const THREAD_TTL: Duration = Duration::from_secs(10 * 60);

const ISSUE: &str = concat!("loom", ":issue");
const CURATED: &str = concat!("loom", ":curated");

/// The per-issue facts read from the forge.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IssueFacts {
    /// [`trusted_declarations`] of the rows. Absent: the issue declares none.
    pub declarations: std::collections::HashMap<u32, crate::capability::CapabilityDeclaration>,
    /// Issue → its merged closing PR (landed, not yet kept by Curator).
    pub landed: HashMap<u32, u32>,
    /// Issues whose red-main-fix marker counts: promoted, or filed by a
    /// trusted author.
    pub red_fix: HashSet<u32>,
    /// Champion's merge-risk hold digest, when a trusted author wrote it
    /// ([`crate::stale_blocked::digest::trusted_digests`], #17660): never
    /// drawn, whatever its labels.
    pub digests: HashSet<u32>,
}

/// One workspace's draw inputs, and what else the tick reads from it.
#[derive(Debug, Clone, Default)]
pub struct Gathered {
    /// The merge mode used to gather this tick, also used to size the merge lane.
    pub queue_mode: bool,
    /// The forge slug.
    pub slug: String,
    pub inputs: Vec<DrawInput>,
    /// Each PR's current head, as the open-PR listing gave it.
    pub heads: HashMap<u32, String>,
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

impl Gathered {
    /// Weigh each candidate against the local gates and the forge rung at
    /// the observation it will send on its claim.
    pub(crate) fn cooldowns(
        &self,
        ledger: &super::outcome_ledger::OutcomeLedger,
        now: DateTime<Utc>,
    ) -> super::outcome_ledger::StepCooldowns {
        use super::outcome_ledger::{CooldownCause, Gate};
        let mut windows = super::outcome_ledger::StepCooldowns::default();
        for input in &self.inputs {
            let item = &input.item;
            let (Some(target), Some(step)) = (item.target(), item.step()) else {
                continue;
            };
            let role = StepRole::from(step);
            let head = self.heads.get(&target).map(String::as_str);
            let revision = item
                .inputs
                .as_ref()
                .and_then(|fp| fp.claim_revision(step.as_str()));
            if let Some(gate) = ledger
                .draw_window(target, role, head, item.hold_observation, revision)
                .filter(|gate| gate.until > now)
            {
                windows.insert_gate(target, role, gate);
            }
            if let Some(rung) = self
                .reevals
                .get(&target)
                .filter(|r| r.step == role && r.binds_for_draw(head, item.hold_observation))
            {
                windows.insert_gate(
                    target,
                    role,
                    Gate::new(rung.due_at(now), CooldownCause::ForgeLadder),
                );
            }
        }
        windows
    }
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

/// Each PR's head, as its listing names it.
fn heads_of(pulls: &[RestPull]) -> HashMap<u32, String> {
    pulls
        .iter()
        .filter_map(|p| {
            p.head_sha
                .as_ref()
                .filter(|sha| !sha.is_empty())
                .map(|sha| (p.number, sha.clone()))
        })
        .collect()
}

/// Keep the last good rows for discovery after a failed listing. Only a
/// successful listing supplies verified heads, including a valid empty map.
fn pulls_or_last_good(
    slug: &str,
    listing: Option<Vec<RestPull>>,
) -> (Vec<RestPull>, Option<HashMap<u32, String>>) {
    let mut cache = last_good_pulls()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match listing {
        Some(pulls) => {
            let heads = heads_of(&pulls);
            cache.insert(slug.to_string(), (Instant::now(), pulls.clone()));
            (pulls, Some(heads))
        }
        None => match cache.get(slug) {
            Some((at, pulls)) if at.elapsed() < LAST_GOOD_TTL => (pulls.clone(), None),
            _ => (Vec::new(), None),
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

/// Join the issue and pull listings for the draw. Bind grants only to the
/// head vouched for by the open-pull listing.
pub(super) fn pulls_for_draw(
    rows: &[RestIssue],
    full: &HashMap<u32, RestPull>,
    markers: &HashMap<u32, PullMarkers>,
    heads: &HashMap<u32, String>,
    slug: &str,
    policy: &crate::comment_trust::TrustPolicy,
    linkage_unverified: bool,
) -> Vec<PullInput> {
    rows.iter()
        .filter(|row| row.is_pull_request)
        .map(|row| {
            let mut markers = markers.get(&row.number).cloned().unwrap_or_default();
            markers.bind_cycle_grant(heads.get(&row.number).map(String::as_str));
            match full.get(&row.number) {
                Some(pull) => {
                    let mut input = PullInput::from_rest(pull, slug, policy, false, markers);
                    input.linkage_unverified |= linkage_unverified;
                    input
                }
                None => pull_from_row(row, markers),
            }
        })
        .collect()
}

/// Comment pages one gather may spend on externally opened ready issues.
const EXTERNAL_THREAD_READS: usize = 20;

/// What each issue body declares it needs (#17963), for authors `policy`
/// trusts (#9548); an untrusted body declares nothing, as on the sweep path.
#[must_use]
pub fn trusted_declarations(
    rows: &[RestIssue],
    policy: &crate::comment_trust::TrustPolicy,
) -> std::collections::HashMap<u32, crate::capability::CapabilityDeclaration> {
    rows.iter()
        .filter(|r| {
            let author = crate::comment_trust::Author::new(
                r.author.as_deref(),
                r.author_association.as_deref(),
            );
            policy.trusts(&author)
        })
        .map(|r| {
            // An omitted body is not an empty one: it defers the item.
            let declaration = match r.body.as_deref() {
                Some(body) => step_item::declared_capability_set(body),
                None => unread_declaration(),
            };
            (r.number, declaration)
        })
        .collect()
}

/// The declaration of an item whose body or thread was not read: an unknown
/// value, which nothing holds, so the item is deferred before any claim.
#[must_use]
pub fn unread_declaration() -> crate::capability::CapabilityDeclaration {
    crate::capability::CapabilityDeclaration {
        unknown: [UNREAD_DECLARATION.to_string()].into(),
        ..Default::default()
    }
}

/// [`unread_declaration`]'s value.
pub const UNREAD_DECLARATION: &str = "unread";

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
            // #17963: the declaration is read on an unblocked issue too; the
            // classifier decides what it means for the item's row.
            // Only a trusted author's body declares (`trusted_declarations`).
            let declaration = facts
                .declarations
                .get(&r.number)
                .cloned()
                .unwrap_or_default();
            IssueInput {
                number: r.number,
                labels: r.labels.clone(),
                park,
                capabilities: declaration.required.into_iter().collect(),
                unknown_capabilities: declaration.unknown.into_iter().collect(),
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
                digest: facts.digests.contains(&r.number),
                open_sub_issues: r.open_sub_issues,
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
                // #6685: the issue's own `loom:recheck-interval` window, from
                // the body and `updatedAt` the listing already carries.
                recheck_until: own.and_then(|r| {
                    crate::work_finder::recheck_interval::recheck_interval_until(
                        r.body.as_deref(),
                        r.updated_at.as_deref(),
                    )
                }),
                // #9781: the issue's `## Affected Files` paths.
                surface: own
                    .and_then(|r| r.body.as_deref())
                    .and_then(crate::work_finder::affected_files::affected_surface),
                stage_entry,
                item,
            }
        })
        .collect()
}

/// The one ladder record a row's body carries for its own step (#11900): a
/// curated issue's for a promote step, a PR's for a merge step, the latest
/// due among the applicable markers. When none applies, keep the latest
/// off-head marker so the draw can explain the lift.
#[must_use]
fn row_ladder(
    row: &RestIssue,
    now: DateTime<Utc>,
    head: Option<&str>,
    observation: Option<super::reeval_ladder::HoldObservation>,
) -> Option<super::reeval_ladder::Reeval> {
    let role = if row.is_pull_request {
        StepRole::ChampionMerge
    } else {
        StepRole::ChampionPromote
    };
    super::reeval_ladder::parse(row.body.as_deref()?)
        .into_iter()
        .filter(|e| e.step == role)
        .max_by_key(|e| (e.binds_for_draw(head, observation), e.binds_at(head), e.due_at(now)))
}

/// The Champion re-evaluation ladder's due times in the rows' bodies: a
/// curated issue's for a promote step, a PR's for a merge step (#11900).
/// Read at `now`: a marker written under the pre-#12513 ladder is due `now`
/// ([`super::reeval_ladder::Reeval::due_at`]). `heads` is each PR's current
/// head: a PR's rung that was written against another head does not hold it
/// and has no entry here (#16798).
#[must_use]
pub fn ladder_due(
    rows: &[RestIssue],
    now: DateTime<Utc>,
    heads: &HashMap<u32, String>,
) -> Vec<(u32, StepRole, DateTime<Utc>)> {
    rows.iter()
        .filter_map(|r| {
            let head = heads.get(&r.number).map(String::as_str);
            let record = row_ladder(r, now, head, None)?;
            if !record.binds_at(head) {
                return None;
            }
            Some((r.number, record.step, record.due_at(now)))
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
    heads: &HashMap<u32, String>,
) -> HashMap<u32, super::reeval_ladder::Reeval> {
    ladder_state_for_draw(rows, now, heads, &[])
}

fn ladder_state_for_draw(
    rows: &[RestIssue],
    now: DateTime<Utc>,
    heads: &HashMap<u32, String>,
    candidates: &[DrawInput],
) -> HashMap<u32, super::reeval_ladder::Reeval> {
    let observations: HashMap<_, _> = candidates
        .iter()
        .filter_map(|c| Some((c.item.target()?, c.item.hold_observation?)))
        .collect();
    rows.iter()
        .filter_map(|r| {
            let head = heads.get(&r.number).map(String::as_str);
            row_ladder(r, now, head, observations.get(&r.number).copied())
                .map(|record| (r.number, record))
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
/// comments. A protected hold's independent second review is held the same
/// way (#17488): its passes record at the head and label digest like any
/// Judge's, and a pre-claim refused `EXIT_BACKSTOP` spawns no session.
/// `heads` maps a PR to its head SHA and `labels` to its label
/// set; `known` asks the cache for a PR's trusted comments (free), `read`
/// asks the forge and is called at most `max_reads` times. Fails open: a PR
/// with no head or labels, past the budget, or whose comments cannot be
/// read is drawn — the pre-claim's own backstop still stands it down. Pure.
pub fn hold_judge_backstop<'a>(
    items: impl IntoIterator<Item = &'a mut Item>,
    heads: &HashMap<u32, String>,
    labels: &HashMap<u32, Vec<String>>,
    max_reads: usize,
    now: DateTime<Utc>,
    mut known: impl FnMut(u32) -> Option<Vec<serde_json::Value>>,
    mut read: impl FnMut(u32) -> Option<Vec<serde_json::Value>>,
) -> usize {
    let mut reads = 0usize;
    let mut held = 0usize;
    for item in items {
        if item.step() != Some(Step::Judge) {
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

/// The `checks` field from a worklist snapshot's check `summary` at the head
/// ([`super::input_fingerprint::checks_field`]). A summary whose state is
/// `none` (no deciding check rows at the head, e.g. every run ended
/// `startup_failure`) or empty is [`StepInputSkip::ChecksUndecided`]: the
/// Judge's answer there turns on the head's age (`judge.md` §"Pending is
/// not always running"), which no input records, so equal inputs would hold
/// it past the point where it re-triggers or parks. Pure.
///
/// # Errors
/// [`StepInputSkip::ChecksUndecided`], as above.
pub fn summary_checks(
    summary: &crate::discovery::Checks,
    now: DateTime<Utc>,
) -> Result<String, StepInputSkip> {
    let state = summary.state.trim();
    if state.is_empty() || state.eq_ignore_ascii_case("none") {
        return Err(StepInputSkip::ChecksUndecided);
    }
    Ok(super::input_fingerprint::checks_field(
        &summary.state,
        summary_pending(summary, now),
        summary.started_at.as_deref(),
    ))
}

/// The `checks` field on the direct backend (#16781) from the CI facts the
/// draw's own Judge CI hold left in the per-head cache
/// ([`crate::pr_planning::ci_gate_cached_facts`]) with their read instant.
/// Only a read made in this gather pass (at or after `since`) and read
/// whole counts: an earlier pass's answer, or one cut short, is
/// [`StepInputSkip::NoChecks`], never a guess that could compare equal.
/// Settled-and-whole facts with no rows, or stuck CI, are
/// [`StepInputSkip::ChecksUndecided`]
/// ([`super::input_fingerprint::checks_field_direct`]). Pure.
///
/// # Errors
/// As above.
pub fn direct_checks(
    facts: Option<(crate::pr_planning::CiGateFacts, Instant)>,
    since: Instant,
) -> Result<String, StepInputSkip> {
    let (facts, at) = facts.ok_or(StepInputSkip::NoChecks)?;
    if at < since || !facts.complete {
        return Err(StepInputSkip::NoChecks);
    }
    super::input_fingerprint::checks_field_direct(&facts).ok_or(StepInputSkip::ChecksUndecided)
}

/// The per-head CI facts on the direct backend, with their read instant.
pub type CiFacts<'a> = &'a dyn Fn(Step, &str) -> Option<(crate::pr_planning::CiGateFacts, Instant)>;

/// Sources for the CI input shared by the four scoped step kinds.
pub struct StepChecks<'a> {
    /// The snapshot's per-PR check summaries (`None` off the worklist).
    pub summaries: Option<&'a std::collections::BTreeMap<u32, crate::discovery::ItemExtras>>,
    /// The draw's own CI facts at a head ([`direct_checks`]), for a PR the
    /// snapshot has no summary for; `None` when there is no such source.
    pub ci_facts: Option<CiFacts<'a>>,
    /// When this gather pass began: a CI read before it is an earlier
    /// pass's.
    pub since: Instant,
    pub now: DateTime<Utc>,
}

/// The comment and formal-review listings, CI facts and base tip available to
/// one gather. The closures spend the tick's budget only after cheaper inputs
/// establish that the step could carry a complete fingerprint.
struct InputSource<'a> {
    heads: &'a HashMap<u32, String>,
    checks: StepChecks<'a>,
    base: &'a mut dyn FnMut(u32) -> Option<String>,
    auth: &'a str,
    time_only_holds: &'a HashSet<u32>,
    listing: &'a mut dyn FnMut(&RestIssue) -> Result<Vec<serde_json::Value>, StepInputSkip>,
    reviews: &'a mut dyn FnMut(&RestIssue) -> Option<ReviewInputs>,
}

fn champion_hold_label_matches(step: Step, row: &RestIssue) -> bool {
    crate::work_finder::is_blocked_hold(&row.labels) == (step == Step::ChampionHoldReevaluate)
}

/// What one read of a scoped step's inputs gave (#16722): its fingerprint,
/// and for an ordinary merge the identity of the trusted thread around the
/// release it would evaluate (#17697) — `None` for every other kind, and
/// when the listing was not read.
#[derive(Debug)]
struct Observed {
    fingerprint: super::input_fingerprint::InputFingerprint,
    release_thread: Option<u64>,
}

impl InputSource<'_> {
    fn fingerprint(&mut self, step: Step, row: &RestIssue) -> Result<Observed, StepInputSkip> {
        use super::input_fingerprint::{
            labels_field, needs_base, trusted_from_comments, CiSeen, InputFingerprint,
        };
        let pr = row.number;
        if step == Step::ChampionHoldReevaluate && self.time_only_holds.contains(&pr) {
            return Err(StepInputSkip::Incomplete);
        }
        // The pull and issue listings can straddle a label edit. A merge
        // transition needs the labels and the classified kind to agree.
        if matches!(step, Step::ChampionMerge | Step::ChampionHoldReevaluate)
            && !champion_hold_label_matches(step, row)
        {
            return Err(StepInputSkip::Incomplete);
        }
        let head = self
            .heads
            .get(&pr)
            .filter(|h| !h.is_empty())
            .ok_or(StepInputSkip::NoHead)?;
        let summary = self
            .checks
            .summaries
            .and_then(|s| s.get(&pr))
            .and_then(|e| e.checks.as_ref());
        // The direct backend yields a value only for settled, whole, green
        // rows ([`super::input_fingerprint::checks_field_direct`]).
        let (checks, ci) = match (summary, self.checks.ci_facts) {
            (Some(summary), _) => (
                summary_checks(summary, self.checks.now)?,
                CiSeen::from_summary_state(&summary.state),
            ),
            (None, Some(facts)) => {
                (direct_checks(facts(step, head), self.checks.since)?, CiSeen::Green)
            }
            (None, None) if self.checks.summaries.is_some() => return Err(StepInputSkip::NoChecks),
            (None, None) => return Err(StepInputSkip::BackendDirect),
        };
        let base = if needs_base(step.as_str()) {
            Some(
                (self.base)(pr)
                    .filter(|b| !b.is_empty())
                    .ok_or(StepInputSkip::Incomplete)?,
            )
        } else {
            None
        };
        let listing = (self.listing)(row)?;
        let comments = match step {
            Step::Doctor => super::input_fingerprint::doctor_comments(&listing),
            Step::ChampionHoldReevaluate => super::input_fingerprint::hold_comments(&listing, None),
            _ => trusted_from_comments(&listing),
        }
        .ok_or(StepInputSkip::UntrustedListing)?;
        // #17697: which release an ordinary merge answers. Read from the
        // listing this fingerprint already read; an unread one supplies none.
        let release_thread = (step == Step::ChampionMerge)
            .then(|| super::input_fingerprint::release_thread(&listing))
            .flatten();
        let reviews = (self.reviews)(row).ok_or(StepInputSkip::Incomplete)?;
        let hold_auth = (step == Step::ChampionHoldReevaluate).then_some(self.auth);
        let trusted =
            super::input_fingerprint::trusted_inputs(&comments, &reviews.fingerprint, hold_auth);
        Ok(Observed {
            fingerprint: InputFingerprint {
                head: Some(head.clone()),
                blockers: None,
                base,
                labels: Some(labels_field(row.labels.iter().map(String::as_str))),
                sequenced: row
                    .labels
                    .iter()
                    .any(|label| label == crate::merge_pr::labels::SEQUENCED),
                checks: Some(checks),
                trusted: Some(trusted),
                released_hold: false,
                hold_observation: None,
                ci,
            },
            release_thread,
        })
    }
}

/// Set the fingerprints of the drawn scoped steps. Each contributes exactly
/// once to its own kind's counters, including independent second reviews
/// which always use the time-only path.
fn fill_step_inputs<'a>(
    items: impl IntoIterator<Item = &'a mut Item>,
    rows: &[RestIssue],
    source: &mut InputSource<'_>,
) -> super::input_fingerprint::InputCounts {
    let rows: HashMap<_, _> = rows
        .iter()
        .filter(|r| r.is_pull_request)
        .map(|r| (r.number, r))
        .collect();
    let mut counts = super::input_fingerprint::InputCounts::default();
    for item in items {
        let Some(step) = item
            .step()
            .filter(|s| super::input_fingerprint::SCOPED_KINDS.contains(&s.as_str()))
        else {
            continue;
        };
        let row = item.target().and_then(|pr| rows.get(&pr).copied());
        if step == Step::ChampionMerge {
            item.hold_observation =
                row.and_then(|r| unblocked_merge_observation(r, source.heads.get(&r.number)?));
        }
        let release_head = row
            .filter(|r| item.hold_observation.is_some() && champion_hold_label_matches(step, r))
            .and_then(|r| source.heads.get(&r.number))
            .filter(|head| !head.is_empty());
        let built = if item.second_review.is_some() {
            Err(StepInputSkip::SecondReview)
        } else {
            row.ok_or(StepInputSkip::NoRow)
                .and_then(|row| source.fingerprint(step, row))
        };
        let stats = counts.entry(step.as_str()).or_default();
        match built {
            Ok(observed) => {
                let mut fp = observed.fingerprint;
                fp.released_hold = release_head.is_some();
                if let Some(seen) = &mut item.hold_observation {
                    seen.inputs = fp.revision(step.as_str());
                    seen.thread = observed.release_thread;
                }
                fp.hold_observation = item.hold_observation;
                item.inputs = Some(fp);
                stats.set += 1;
            }
            Err(reason) => {
                // A new verified release can lift a Champion hold even
                // when CI, a protected safeguard or (for the ordinary merge
                // after a release) the base tip is unread.
                // The partial claim cannot establish input equality, nor
                // which release this is beyond its head (#17697).
                item.inputs = release_head.map(|head| super::input_fingerprint::InputFingerprint {
                    head: Some(head.clone()),
                    released_hold: true,
                    hold_observation: item.hold_observation,
                    ..Default::default()
                });
                stats.note_skip(reason);
            }
        }
    }
    counts
}

/// An approved PR classified for ordinary merge, with the hold label gone
/// and the previous hold's rung still in its body. The rung distinguishes
/// the operator's release from the unblocked draw that first placed the hold.
/// The evidence is the step and the head alone, so it is complete even when
/// nothing else could be read; which of several releases at that head it is
/// ([`HoldObservation::thread`]) joins it from the listing, when one was
/// read (#17697).
fn unblocked_merge_observation(
    row: &RestIssue,
    head: &str,
) -> Option<super::reeval_ladder::HoldObservation> {
    if crate::work_finder::is_blocked_hold(&row.labels)
        || !super::reeval_ladder::parse(row.body.as_deref()?)
            .iter()
            .any(|r| {
                r.step == StepRole::ChampionMerge
                    && r.head
                        .as_deref()
                        .is_some_and(|held| crate::verdict_gate::same_sha(head, held))
            })
    {
        return None;
    }
    Some(super::reeval_ladder::HoldObservation {
        release: super::input_fingerprint::revision(&(Step::ChampionMerge.as_str(), head))?,
        reviews: None,
        inputs: None,
        thread: None,
    })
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

/// #16710: a Champion merge step on a protected merge needs a host checkout
/// ([`Item::host_checkout`]) while the PR's live head is the head its waiting
/// assessment named. At a moved or unknown head the assessment says nothing
/// about the diff, so any seat may take the step: a private one that meets a
/// protected merge refuses by name and leaves the assessment for the next
/// draw. Pure.
pub fn protected_merges_at_head(
    items: &mut [Item],
    markers: &HashMap<u32, PullMarkers>,
    heads: &HashMap<u32, String>,
) {
    for item in items.iter_mut() {
        item.host_checkout = item
            .step()
            .is_some_and(|step| StepRole::from(step) == StepRole::ChampionMerge)
            && item.pr.is_some_and(|pr| {
                let waiting = markers
                    .get(&pr)
                    .and_then(|m| m.protected_waiting_head.as_deref());
                waiting
                    .zip(heads.get(&pr))
                    .is_some_and(|(at, live)| crate::verdict_gate::same_sha(live, at))
            });
    }
}

/// Only positive evidence that the hold still stands can suppress a draw.
/// A hold whose release condition is unobserved remains on the captain's timer.
#[derive(Default)]
struct HoldChecks {
    held: usize,
    time_only: HashSet<u32>,
}

fn hold_at_recorded_head<'a>(
    items: impl IntoIterator<Item = &'a mut Item>,
    heads: &HashMap<u32, String>,
    markers: &HashMap<u32, PullMarkers>,
    current_auth: Option<&str>,
    released: &HashSet<u32>,
    mut reviews: impl FnMut(u32) -> Option<ReviewInputs>,
) -> HoldChecks {
    let mut result = HoldChecks::default();
    for item in items {
        if item.step() != Some(Step::ChampionHoldReevaluate) {
            continue;
        }
        let Some(pr) = item.target() else { continue };
        let (Some(head), Some(marker)) = (heads.get(&pr), markers.get(&pr)) else {
            result.time_only.insert(pr);
            continue;
        };
        // A protected assessment may be waiting on an external safeguard,
        // including registration of the revert watch. No PR input observes it.
        // So may a ratification hold whose Doctor handoff is still pending:
        // a label write that keeps failing leaves every PR input as it was.
        let timed_retry =
            marker.retry_protected || marker.retry_ratification || marker.hold_thread_stale;
        if timed_retry {
            result.time_only.insert(pr);
        }
        let Some(recorded_at) = marker.hold_at else {
            result.time_only.insert(pr);
            continue;
        };
        // A binding assessment holds only at the head Champion assessed:
        // after a rollback past it the notice's head is live again, unassessed.
        let assessed_elsewhere = marker
            .protected_bound_head
            .as_deref()
            .is_some_and(|assessed| !crate::verdict_gate::same_sha(head, assessed));
        let recorded_hold_changed = assessed_elsewhere
            || match marker.hold_head.as_deref() {
                Some(held) => !crate::verdict_gate::same_sha(head, held),
                None => !timed_retry,
            };
        let explicit_release = released.contains(&pr);
        let other_release = (marker.newer_hold_input && !marker.hold_thread_stale)
            || explicit_release
            || recorded_hold_changed
            || marker
                .hold_auth
                .as_deref()
                .zip(current_auth)
                .is_some_and(|(old, now)| old != now);
        let observed = reviews(pr);
        let predates = observed.as_ref().and_then(|r| r.predates(recorded_at));
        if !other_release {
            match predates {
                Some(true) => {
                    if !timed_retry {
                        item.verdict = Verdict::Pass(PassReason::HeldAtHead);
                        result.held += 1;
                    }
                    continue;
                }
                Some(false) => {}
                None => {
                    result.time_only.insert(pr);
                    continue;
                }
            }
        }
        // This evidence is available even if an unrelated fingerprint read
        // fails. A repeated release can only lift the same rung once.
        let release = super::input_fingerprint::revision(&(
            head,
            &marker.hold_thread,
            current_auth,
            explicit_release,
            // Retain the release digest of an existing comment-only rung.
            None::<&str>,
        ));
        item.hold_observation = release.map(|release| super::reeval_ladder::HoldObservation {
            release,
            reviews: observed
                .filter(|_| predates != Some(true))
                .and_then(|r| super::input_fingerprint::revision(&r.fingerprint)),
            inputs: None,
            // The thread here is already part of `release`.
            thread: None,
        });
    }
    result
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

/// Both the raw thread and derived markers must follow the same revision.
/// If the forge omits part of the revision, or its revision does not cover a
/// comment edit ([`ForgeRepo::revision_covers_edits`]), periodically re-read
/// the thread.
/// The value is filtered by who is trusted, so it also follows the trust
/// policy's digest: a commenter added to the allowlist must be read on the
/// next tick, at the same row revision.
struct ThreadEntry<T> {
    updated: Option<String>,
    count: Option<u32>,
    trust: String,
    read_at: Instant,
    value: T,
}

impl<T> ThreadEntry<T> {
    fn new(row: &RestIssue, trust: &str, value: T) -> Self {
        Self {
            updated: row.updated_at.clone(),
            count: row.comments,
            trust: trust.to_owned(),
            read_at: Instant::now(),
            value,
        }
    }

    /// The entry was read at this row revision under this trust policy.
    /// Whether it is still fresh is the caller's question: it depends on
    /// whether the forge's revision covers comment edits.
    fn matches(&self, row: &RestIssue, trust: &str) -> bool {
        self.updated == row.updated_at
            && self.count == row.comments
            && self.trust == trust
            && ((self.updated.is_some() && self.count.is_some())
                || self.read_at.elapsed() < THREAD_TTL)
    }
}

type MarkerCache = HashMap<(ForgeRepo, u32), ThreadEntry<PullMarkers>>;

fn marker_cache() -> &'static Mutex<MarkerCache> {
    static CACHE: OnceLock<Mutex<MarkerCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Read trusted comments for Champion holds and for stacked conflict repairs
/// that may have been replaced (#17368).
pub(crate) fn needs_pull_markers(row: &RestIssue, pull: Option<&RestPull>) -> bool {
    if !row.is_pull_request {
        return false;
    }
    let labels = pull.map_or(row.labels.as_slice(), |pr| &pr.labels);
    if crate::work_finder::is_blocked_hold(labels) {
        return true;
    }
    if crate::work_finder::is_operator_hold(labels)
        || crate::hard_exclusion::is_hard_excluded(labels)
    {
        return false;
    }
    step_item::needs_orphan_stack_markers(labels, pull.and_then(|pr| pr.base_ref.as_deref()))
}

/// The hold and orphan-stack markers of qualifying PRs among `rows`, from their
/// trusted comments, cached per update time, comment count and trust policy
/// digest (`trust`), and how many reads that
/// took (`loom.discovery.live_reads.markers`, #12317). `thrash_heads` is the
/// multi-reviewer thrash bound's streak length (#17167).
fn pull_markers(
    repo: &ForgeRepo,
    rows: &[RestIssue],
    full: &HashMap<u32, RestPull>,
    thrash_heads: usize,
    trust: &str,
    policy: &crate::comment_trust::TrustPolicy,
    mut read_thread: impl FnMut(&RestIssue, &Cell<usize>) -> Option<TrustedComments>,
) -> (HashMap<u32, PullMarkers>, u64) {
    let mut out = HashMap::new();
    let budget = Cell::new(MAX_MARKER_READS);
    let cache = || {
        marker_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    // #12310: the hold-marker comment reads are discovery.
    let _discovery = crate::gh_invocation::purpose::discovery();
    // Fixed row order would let one long thread whose row keeps changing
    // spend every marker read of every tick.
    let wanted = rows
        .iter()
        .filter(|r| needs_pull_markers(r, full.get(&r.number)));
    for row in threads::in_comment_turn_order(repo, wanted, |r| Some(r.number)) {
        let key = (repo.clone(), row.number);
        // The lock is held only for the lookup and the insert, never across
        // the comment read: several repos are gathered at once (#12256).
        let cached = cache()
            .get(&key)
            .filter(|entry| entry.matches(row, trust))
            .map(|entry| entry.value.clone());
        // Where the row revision does not cover a comment edit, the markers
        // are derived again from the thread, which is itself re-read once
        // per [`THREAD_TTL`]: an edit to an earlier comment is seen within
        // that bound. The stored markers only stand in for a failed refresh.
        let covered = repo.revision_covers_edits();
        if let Some(markers) = cached.clone().filter(|_| covered) {
            out.insert(row.number, markers);
            continue;
        }
        // A review and its hold notice can share a timestamp. On a miss read
        // the live thread, so an older TTL-cached listing cannot be memoized
        // under the new comment count.
        let Some(trusted) = read_thread(row, &budget) else {
            // The last notice still identifies a standing hold, which keeps
            // its timed retry. Nothing else the old thread said is carried:
            // the failed read cannot establish a release, a pending second
            // review, or whether a stacked PR has been replaced.
            if let Some(last) = cached.filter(|m| m.champion_hold) {
                out.insert(
                    row.number,
                    PullMarkers {
                        champion_hold: true,
                        hold_head: last.hold_head,
                        hold_auth: last.hold_auth,
                        hold_at: last.hold_at,
                        hold_thread: last.hold_thread,
                        doctor_cycle_capped: last.doctor_cycle_capped,
                        explicit_cycle_cap: last.explicit_cycle_cap,
                        protected_waiting_head: last.protected_waiting_head,
                        hold_thread_stale: true,
                        ..PullMarkers::default()
                    },
                );
            }
            continue;
        };
        let mut markers =
            PullMarkers::from_trusted_bounded(&trusted, &repo.slug, row.number, thrash_heads);
        if repo.supports_pr_leases() {
            markers = markers.with_cycle_grant(
                &trusted,
                policy,
                &format!("{}#{}", repo.slug, row.number),
            );
        } else {
            markers.second_review = None;
        }
        cache().insert(key, ThreadEntry::new(row, trust, markers.clone()));
        out.insert(row.number, markers);
    }
    (out, (MAX_MARKER_READS - budget.get()) as u64)
}

type GateCache = HashMap<(ForgeRepo, u32), (Option<String>, Vec<crate::promotion_author::Stamp>)>;

fn gate_cache() -> &'static Mutex<GateCache> {
    static CACHE: OnceLock<Mutex<GateCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The gate stamps of the trusted comments on the curated issues among
/// `numbers` (the `ChampionPromote` candidates), cached per `updated_at`, at
/// most [`MAX_MARKER_READS`] reads per tick. An issue whose comments cannot
/// be read, or are past the budget, is absent: it is drawn.
fn gate_stamps(
    repo: &ForgeRepo,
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
        .filter(|r| numbers.contains(&r.number) && r.comments != Some(0))
    {
        let key = (repo.clone(), row.number);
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
        use crate::comment_trust::records::{fetch_trusted_comments, fetch_trusted_comments_on};
        let number = row.number.to_string();
        let Some(trusted) = (match repo.elsewhere() {
            Some(host) => fetch_trusted_comments_on(host, &repo.slug, &number, root),
            None => fetch_trusted_comments(&repo.slug, &number, root, true),
        }) else {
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

#[cfg(test)]
thread_local! {
    /// A test's stand-in for the passing of [`THREAD_TTL`].
    static TEST_THREAD_TTL: Cell<Option<Duration>> = const { Cell::new(None) };
}

/// How long a cached thread stands in for a read of it.
fn thread_ttl() -> Duration {
    #[cfg(test)]
    if let Some(ttl) = TEST_THREAD_TTL.with(Cell::get) {
        return ttl;
    }
    THREAD_TTL
}

/// Spend one read from this tick's budget, if any remain.
fn take_input_read(budget: &std::cell::Cell<usize>) -> Option<()> {
    (budget.get() > 0).then(|| budget.set(budget.get() - 1))
}

mod blockers;
mod declarations;
mod reviews;
mod threads;
use reviews::{reviews_for_row, ReviewInputs};
use threads::{ForgeRepo, ThreadReader};

/// A base branch's tip as last read for a repository (#16722): when it was
/// read, and the tip (`None`: the read failed, kept as long as a good one,
/// so a base the forge will not answer is not asked every tick).
type BaseTipCache = HashMap<(ForgeRepo, String), (Instant, Option<String>)>;

fn base_tip_cache() -> &'static Mutex<BaseTipCache> {
    static CACHE: OnceLock<Mutex<BaseTipCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The tip of branch `base` of `slug`, as last read inside [`BASE_TIP_TTL`],
/// else read now when `budget` has a read to spare (it spends one), else
/// `None`. The lock is held for the lookup and for the insert, never across
/// the read.
fn base_tip_cached(
    repo: &ForgeRepo,
    base: &str,
    budget: &std::cell::Cell<usize>,
) -> Option<String> {
    let key = (repo.clone(), base.to_string());
    let cached = base_tip_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
        .filter(|(at, _)| at.elapsed() < BASE_TIP_TTL)
        .map(|(_, tip)| tip.clone());
    if let Some(tip) = cached {
        return tip;
    }
    take_input_read(budget)?;
    let tip = repo.base_tip(base);
    base_tip_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key, (Instant::now(), tip.clone()));
    tip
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
    capabilities: &crate::capability::HostCapabilities,
    provider: &mut StageEntryProvider,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<Gathered>> {
    let target = listing_target(registry, snapshot.kind());
    Ok(list(root, registry, target, snapshot, main_red, capabilities)?
        .map(|l| finish(l, root, provider, now)))
}

/// Update the approved PRs from one tick's live queue entries, after the
/// full-pull / issue-row join so both sources use the same lookup. Return
/// the PRs still unknown: only a Champion merge needs to wait for proof of
/// absence. Other work (including revocation) can proceed.
fn read_queue_membership(
    mode: Result<MergeMode, MergeModeError>,
    gh: &Path,
    repo: &ForgeRepo,
    pulls: &mut [PullInput],
) -> HashSet<u32> {
    if matches!(mode, Ok(MergeMode::Direct)) {
        return HashSet::new();
    }
    let slug = repo.slug.as_str();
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
        .map(|api| api.on_host(repo.elsewhere()).membership(&numbers))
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
    /// Each PR's current head, from the open-PR listing.
    heads: HashMap<u32, String>,
    /// The repo's host, when a bare `gh` call would ask another (#18139).
    pub(super) elsewhere: Option<String>,
    /// Live address for the draw and any spawn that outlasts this tick.
    pub(super) spawn: Option<crate::sweep_registry::step_spawn::ListedRepo>,
}

/// The repo `registry`'s workspace lists, or `None` when it has no forge
/// target. Resolving it can read the forge. On the Mirror backend it also
/// says whether the mirror can hold the repo ([`Target::off_mirror`]).
pub fn listing_target(
    registry: &Arc<Mutex<SweepRegistry>>,
    backend: crate::discovery::BackendKind,
) -> Option<Target> {
    let reg = registry.lock().ok()?;
    let mirror = backend == crate::discovery::BackendKind::Mirror;
    // A remote can change during a verification or a live gh lookup. The
    // name and the host must both come from the same configuration.
    let config = mirror
        .then(|| crate::forge_repo_facts::listing_config(&reg.config().workspace_root))
        .flatten();
    let (gh_bin, root_dir, slug) = if mirror {
        reg.worklist_listing_target()?
    } else {
        reg.open_pr_listing_target()?
    };
    drop(reg);
    let target = Target {
        slug,
        gh_bin,
        root_dir,
        off_mirror: None,
    };
    if !mirror {
        return Some(target);
    }
    let target = target.checked_for_mirror();
    config
        .is_none_or(|fp| fp.still_valid(None))
        .then_some(target)
}

/// [`gather`]'s forge half (module docs, [`Listed`]), for the repo
/// [`listing_target`] resolved.
///
/// # Errors
/// The listing's: the set is all-or-nothing.
pub fn list(
    root: &Path,
    registry: &Arc<Mutex<SweepRegistry>>,
    target: Option<Target>,
    snapshot: &TickSnapshot,
    main_red: impl FnOnce(Vec<crate::work_finder::WorkItem>) -> bool,
    capabilities: &crate::capability::HostCapabilities,
) -> anyhow::Result<Option<Listed>> {
    let Some(target) = target else {
        return Ok(None);
    };
    let key = target.key();
    // #16781: a CI read at a Judge head before this instant is an earlier
    // pass's, never this draw's input.
    let gather_start = Instant::now();
    // The tick's one snapshot is the only place the items come from (#12306).
    // #12310: the open-PR listing is discovery.
    let repo_snapshot = {
        let _discovery = crate::gh_invocation::purpose::discovery();
        snapshot.repo(&target)
    };
    // #18139: every tier of the mirror's chain failed for this repo, so the
    // tick draws nothing from it. The last good rows and pulls below are
    // direct mode's: here they can be an earlier worklist's.
    let on_mirror = snapshot.kind() == crate::discovery::BackendKind::Mirror;
    let repo_snapshot = match repo_snapshot {
        Err(e) if on_mirror => return Err(e),
        other => other,
    };
    let repo = ForgeRepo::listed(root, &target.slug, target.host());
    // A worklist target can change between ticks even for the same root
    // and SHA. Scope both the read and its cache to the listed repo.
    let ci_host = repo.github_host().filter(|_| on_mirror);
    let Target {
        slug,
        gh_bin,
        root_dir,
        ..
    } = target;
    let snapshot_stale = snapshot.stale_listing(&key);
    let (rows, stale_listing) = match &repo_snapshot {
        Ok(r) if snapshot_stale => (r.rows.clone(), true),
        other => listing_or_last_good(
            &key,
            other
                .as_ref()
                .map(|r| r.rows.clone())
                .map_err(|e| anyhow::anyhow!("{e:#}")),
        )?,
    };
    // #17748: the build back-off's debt, from this same listing — the step
    // tick's, since no role-runner role lists these queues any more. A stale
    // listing records nothing, so a repo whose listing keeps failing fails
    // open once its last reading ages out.
    if !stale_listing {
        crate::work_finder::build_backoff::record_debt(
            root,
            crate::role_runner::demand::listing_debt(&rows),
        );
    }
    let policy = crate::comment_trust::TrustPolicy::for_root(root);
    // #12317: a worklist repo's per-PR check summaries.
    let summaries = repo_snapshot
        .as_ref()
        .ok()
        .filter(|r| r.source == crate::discovery::Source::Worklist)
        .map(|r| r.extras.clone());
    let pull_listing = repo_snapshot.ok().and_then(|r| r.pulls.clone());
    let (pulls, verified_heads) = if snapshot_stale {
        (pull_listing.unwrap_or_default(), None)
    } else if on_mirror {
        // #18139: with no pull facts this tick each PR is read from its
        // current issue row. An earlier tick's pull carries earlier labels,
        // which could undo a hold that row shows.
        let heads = pull_listing.as_deref().map(heads_of);
        (pull_listing.unwrap_or_default(), heads)
    } else {
        pulls_or_last_good(&key, pull_listing)
    };
    let pulls_complete = verified_heads.is_some();
    let heads = verified_heads.unwrap_or_default();
    let full: HashMap<u32, RestPull> = pulls.into_iter().map(|p| (p.number, p)).collect();
    // #17167: the thrash bound's streak length, read once per gather.
    let thrash_heads = crate::hyperparams::review_thrash_heads(root);
    let trust = policy.digest();
    let threads = ThreadReader {
        repo: &repo,
        policy: &policy,
        trust: &trust,
        tick: gather_start,
    };
    let (markers, marker_reads) =
        pull_markers(&repo, &rows, &full, thrash_heads, &trust, &policy, |row, budget| {
            let comments = threads.comments(row, budget).ok()?;
            Some(TrustedComments::filtered(&policy, comments))
        });
    let mut pulls = pulls_for_draw(
        &rows,
        &full,
        &markers,
        &heads,
        &slug,
        &policy,
        !pulls_complete || stale_listing,
    );
    let mode = resolve_merge_mode(root).map(|m| m.mode);
    let queue_mode = matches!(mode, Ok(MergeMode::Queue));
    let queue_unknown = read_queue_membership(mode, &gh_bin, &repo, &mut pulls);
    let github_issue_urls = crate::verdict_gate::github_issue_urls(root);
    let linked_by_pr: Vec<u32> = pulls
        .iter()
        .flat_map(|p| {
            linked_issues(
                &slug,
                p.body.as_deref(),
                p.head_ref.as_deref(),
                p.same_repo,
                p.author_untrusted,
                github_issue_urls,
            )
            .into_keys()
        })
        .collect();
    let ready: Vec<u32> = rows
        .iter()
        .filter(|r| !r.is_pull_request && has(&r.labels, ISSUE))
        .map(|r| r.number)
        .collect();
    // #11901: a listed `loom:issue` under this host's landed cooldown whose
    // landing no longer holds (reopened, or kept by Curator) has the cooldown
    // lifted here, before the draw. Asked before the detection pass below:
    // that one refreshes every stale verdict, and a fresh one is not asked
    // about again. Costs a forge read only when a ready issue is under one; a
    // failure-ladder window is never touched.
    // #18139: both ask `gh`'s default host, and the repo may be elsewhere. No
    // answer draws the issue and leaves a cooldown standing.
    let asked: &[u32] = if repo.elsewhere().is_some() {
        &[]
    } else {
        &ready
    };
    let (_, lift_reads) = crate::work_finder::landed_prefilter::lift_in(registry, asked);
    let (landed, landed_reads) =
        crate::work_finder::landed_prefilter::landed_in_counted(registry, asked, &linked_by_pr);
    // #17963: a trusted worker cannot vouch for a body somebody else opened,
    // and a row need not carry a body at all.
    let declarations = declarations::read(&rows, &threads);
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
        digests: crate::stale_blocked::digest::trusted_digests(&rows, &policy),
        declarations,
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
        RepoInput {
            slug: slug.clone(),
            github_issue_urls,
            main_red,
        },
        HostInput {
            placed_by_worker: false,
            held_capabilities: capabilities.host.clone(),
            held_in_seats: capabilities.seats.clone(),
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
    // The existing pending-CI gate can still use last-good heads during
    // an outage. Those heads cannot authorize a hold or a fingerprint.
    let cached_heads;
    let ci_heads = if pulls_complete {
        &heads
    } else {
        cached_heads = full
            .values()
            .filter_map(|p| p.head_sha.clone().map(|sha| (p.number, sha)))
            .collect();
        &cached_heads
    };
    let off_head = second_review_at_head(&mut items, &heads);
    if off_head > 0 {
        log::debug!(
            "work_finder: {slug}: {off_head} second-review Judge step(s) back to Champion: the \
             head moved off the approved one"
        );
    }
    protected_merges_at_head(&mut items, &markers, &heads);
    // #12317: on a worklist repo the snapshot's check summary answers; a
    // head with none is read once (conditionally) and counted.
    let verdicts = summaries
        .as_ref()
        .map(|extras| summary_verdicts(ci_heads, extras, Utc::now()));
    let ci_key = |sha: &str| match ci_host {
        Some(host) => crate::pr_planning::ci_key_on(host, &slug, sha),
        None => sha.to_string(),
    };
    let read_ci_pending = |sha: &str| match ci_host {
        Some(host) => crate::pr_planning::ci_pending_on(&root_dir, &gh_bin, host, &slug, sha),
        None => crate::pr_planning::ci_pending_at_sha(&root_dir, &gh_bin, sha),
    };
    let ci_fallbacks = std::cell::Cell::new(0u64);
    let ci_budget = std::cell::Cell::new(MAX_CI_READS);
    let held = hold_ci_pending(
        &mut items,
        ci_heads,
        MAX_CI_READS,
        |sha| {
            verdicts
                .as_ref()
                .and_then(|v| v.get(sha).copied())
                .or_else(|| crate::pr_planning::ci_pending_cached(&root_dir, &ci_key(sha)))
        },
        |sha| {
            ci_budget.set(ci_budget.get() - 1);
            if verdicts.is_some() {
                ci_fallbacks.set(ci_fallbacks.get() + 1);
            }
            read_ci_pending(sha)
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
    let backstop_budget = Cell::new(MAX_MARKER_READS);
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
            threads::in_comment_turn_order(&repo, &mut items, |i| i.target()),
            &heads,
            &labels,
            MAX_MARKER_READS,
            Utc::now(),
            |pr| rows_of.get(&pr).and_then(|r| threads.cached_comments(r)),
            |pr| {
                rows_of
                    .get(&pr)
                    .and_then(|r| threads.comments(r, &backstop_budget).ok())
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
    let operator_held: Vec<RestIssue> = threads::in_comment_turn_order(
        &repo,
        rows.iter().filter(|r| {
            r.is_pull_request
                && r.labels
                    .iter()
                    .any(|l| l == crate::judge_backstop::OPERATOR_LABEL)
        }),
        |r| Some(r.number),
    )
    .into_iter()
    .cloned()
    .collect();
    let (holds_lifted, hold_reads) = super::hold_release::release_holds(
        &slug,
        root,
        &operator_held,
        &heads,
        Path::new(&gh_bin),
        Instant::now(),
        |row, budget| threads.comments_written_through_gh(row, budget),
    );
    if holds_lifted > 0 {
        log::debug!(
            "work_finder: {slug}: {holds_lifted} no-change hold(s) released for one more look"
        );
    }
    // #15971: the repo-level breaker over those holds — once one cause holds
    // enough of the repo's PRs, its Judge and Doctor steps are parked and one
    // operator item names the cause.
    // #18139: this pass and the two below write through `gh`'s default host,
    // so none runs for a repo on another one.
    let writable = repo.elsewhere().is_none();
    let parked = writable
        .then(|| {
            super::review_lane_park::tick(
                &slug,
                root,
                Path::new(&gh_bin),
                &rows,
                main_red,
                stale_listing,
            )
        })
        .flatten();
    // #17167: the cap record of a held PR at the multi-reviewer thrash
    // bound. The bound itself already kept Doctor out of this tick's
    // classification; the record is what parks the PR for the operator.
    let thrash_records = if writable {
        super::review_thrash::tick(&slug, root, Path::new(&gh_bin), &rows, &markers, stale_listing)
    } else {
        0
    };
    if thrash_records > 0 {
        log::debug!(
            "work_finder: {slug}: {thrash_records} cap record(s) posted at the review thrash bound"
        );
    }
    // #17447: the cycle grants the markers show — their lifecycle spans,
    // and the close of a granted cycle that ended in a blocking review.
    let grant_closes = super::doctor_grant::tick(
        &inputs,
        root,
        Path::new(&gh_bin),
        &rows,
        &markers,
        &heads,
        // A stale listing closes nothing.
        stale_listing || !writable,
    );
    if grant_closes > 0 {
        log::debug!(
            "work_finder: {slug}: {grant_closes} granted cycle(s) closed with a cap record"
        );
    }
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
    let auth = crate::champion_hold::standing_auth_digest(root);
    let read_reviews = |row: &RestIssue| {
        reviews_for_row(&threads, row, &input_budget, |cursor| repo.review_page(row.number, cursor))
    };
    let hold_checks = hold_at_recorded_head(
        reviews::held_in_read_order(&repo, &mut items),
        &heads,
        &markers,
        Some(&auth),
        &released,
        |pr| read_reviews(pr_rows.get(&pr)?),
    );
    if hold_checks.held > 0 {
        log::debug!(
            "work_finder: {slug}: {} held PR(s) unchanged since their hold",
            hold_checks.held
        );
    }
    let ci_facts = |step, sha: &str| {
        let cached = crate::pr_planning::ci_gate_cached_facts(&root_dir, &ci_key(sha));
        if cached.is_some() || step == Step::Judge {
            return cached;
        }
        // Judge has already had first use of the CI budget. Other kinds
        // can read a missing head using the same bounded source.
        take_input_read(&ci_budget)?;
        ci_fallbacks.set(ci_fallbacks.get() + 1);
        read_ci_pending(sha);
        crate::pr_planning::ci_gate_cached_facts(&root_dir, &ci_key(sha))
    };
    let counts = fill_step_inputs(
        threads::in_comment_turn_order(&repo, &mut items, |i| i.target()),
        &rows,
        &mut InputSource {
            heads: &heads,
            checks: StepChecks {
                summaries: summaries.as_ref(),
                ci_facts: Some(&ci_facts),
                since: gather_start,
                now: Utc::now(),
            },
            base: &mut |pr| {
                base_tip_cached(
                    &repo,
                    full.get(&pr)?
                        .base_ref
                        .as_deref()
                        .filter(|b| !b.is_empty())?,
                    &input_budget,
                )
            },
            auth: &auth,
            time_only_holds: &hold_checks.time_only,
            listing: &mut |row| threads.comments(row, &input_budget),
            reviews: &mut |row| read_reviews(row),
        },
    );
    snapshot.note_step_inputs(&counts);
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
            &gate_stamps(&repo, root, &rows, &promote),
            &revs,
            Some(policy.digest().as_str()),
        );
        if gated > 0 {
            log::debug!("work_finder: {slug}: {gated} curated issue(s) held by the author gate");
        }
    }
    let blocker_reads = if stale_listing {
        0
    } else {
        blockers::gather(&mut items, &rows, &repo, &gh_bin)
    };
    snapshot.note_live_reads(
        landed_reads + lift_reads,
        marker_reads
            + blocker_reads
            + (MAX_MARKER_READS - backstop_budget.get()) as u64
            + u64::try_from(hold_reads).unwrap_or(u64::MAX)
            + u64::try_from(MAX_INPUT_READS - input_budget.get()).unwrap_or(u64::MAX),
        ci_fallbacks.get(),
    );
    Ok(Some(Listed {
        spawn: on_mirror.then(|| crate::sweep_registry::step_spawn::ListedRepo {
            target: (gh_bin, root_dir, slug.clone()),
            host: repo.github_host().map(str::to_string),
        }),
        queue_mode,
        slug,
        rows,
        items,
        pulls_complete,
        stale_listing,
        parked,
        heads,
        elsewhere: repo.elsewhere().map(str::to_string),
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
        heads,
        elsewhere,
        ..
    } = listed;
    // #18139: a repo elsewhere has its own events and its own cache entries.
    let entered_as = elsewhere
        .as_ref()
        .map_or_else(|| slug.clone(), |host| format!("{host}/{slug}"));
    let mut elsewhere = elsewhere.map(GhEventsOn);
    let draw = draw_inputs(items, &rows, |row, label| match &mut elsewhere {
        Some(events) => provider.entry(events, root, &entered_as, row, label, now),
        None => provider.entry(&mut GhEventsReader, root, &entered_as, row, label, now),
    });
    if !stale_listing {
        provider.retain_present(&entered_as, &rows);
    }
    Gathered {
        queue_mode,
        reevals: ladder_state_for_draw(&rows, now, &heads, &draw),
        heads,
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
