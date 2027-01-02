//! The step engine's item model and its state → step classifier (#11895;
//! design: #11894, `docs/design/work-finder-step-dispatch.md` §4.1).
//!
//! # What an item is
//!
//! An **item** is an open issue joined to its linked open PR. The link rules
//! are the open-PR guard's ([`crate::worktree_ops::linked_pr_listing`]): a
//! `Closes` / `Part of` phrase in the PR body, or the Builder branch
//! `feature/issue-N` in this same repo, with a fork PR by a known-untrusted
//! author never linking.
//!
//! A PR joins the issue it **closes**: its lowest-numbered closing link (a
//! closing keyword, or the Builder branch), and only when it has none, its
//! lowest link of any kind for grouping. Only a closing link can carry
//! operator authority to a PR; a non-closing fallback does not. So a phase PR (`Closes #child`, `Part of #epic`)
//! joins the child even when the epic has the lower number. An issue joins
//! the lowest-numbered PR that joined it. A PR that joins no listed issue, or
//! a second PR joining an issue that already has one, is its own item. An
//! issue a PR links without joining it (the epic above, or the second issue of
//! a PR closing two) has an open PR that is another item's:
//! [`PassReason::SharedPr`], so one PR is never two items and the issue never
//! gets a Builder.
//!
//! A **step** is one role session that advances one item by one stage. This
//! module answers, for every item, which step its state calls for, or why it
//! has none ([`Verdict::Pass`]). A pass is weight 0 in the draw.
//!
//! # Pure
//!
//! No forge call, no environment read, no clock. Everything the classifier
//! reads arrives in [`Inputs`]; the facts that need the forge (which merged
//! PRs close an issue, whether a PR sits in the merge queue, trusted comment markers) are computed
//! by the caller. The adapters at the bottom of this file derive the
//! body-borne facts with the parsers that already own them, so a caller never
//! re-implements one. The fixture `loom-daemon/tests/fixtures/
//! step-item-classifier.json` pins the table for a later TypeScript twin.
//!
//! Each item also carries its story points ([`Item::story_points`], #12957),
//! read from the issue labels already in [`Inputs`] through
//! [`crate::story_points`]: a telemetry fact the verdict never reads.
//!
//! # The table (design §4.1)
//!
//! Checked in this order; the first rule that matches decides.
//!
//! | Item state | Verdict |
//! |---|---|
//! | `loom:frozen` (the PR or **any** open issue it links) | pass `frozen` |
//! | `loom:operator` on the artifact itself | pass `operator` |
//! | `loom:operator` on an open issue a PR closes or builds | the Judge and Doctor rows below; every other step passes `operator` (#18005) |
//! | a linked operator hold whose PR branch could not be verified | the Judge and Doctor rows below; every other step passes `operator_link_unverified` |
//! | another hard exclusion (`external`) | pass `hard_exclusion` |
//! | a label in this host's `extraSkipLabels` (the PR or any open issue it links; #13891) | pass `host_skip_label` |
//! | a claim label (see below), on the PR or any open issue it links | pass `claimed` |
//! | PR in GitHub's merge queue | pass `queued` |
//! | issue's linked PR is another item's | pass `shared_pr` |
//! | PR `loom:sequenced` without both `loom:changes-requested` and `loom:merge-conflict` | pass `sequenced` |
//! | PR `loom:pr` + `loom:blocked` + a waiting protected hold, no newer park record in the body, Doctor cycle not capped, the newest verdict an approval one runtime short of the two-runtime proof (#16709, #17365) | Judge (independent second review, on another runtime) |
//! | PR `loom:pr` + `loom:blocked` + trusted Champion hold marker, no newer park record in the body | Champion hold re-evaluation |
//! | PR `loom:changes-requested` + `loom:blocked` + hold marker, Doctor cycle not capped, no newer park record in the body | Doctor |
//! | the same, Doctor cycle capped (either cap), with an operator's one-cycle grant for the PR's live head (#17447) | Doctor, under the grant: the spawn consumes it |
//! | PR `loom:review-requested` + `loom:blocked` + hold marker | Judge |
//! | any other blocked PR | pass `blocked` |
//! | PR `loom:changes-requested` | Doctor |
//! | PR `loom:review-requested` | Judge |
//! | PR `loom:pr` | Champion merge |
//! | PR with none of those | Champion triage; a draft passes `draft` |
//! | issue `loom:epic` | pass `epic` |
//! | issue whose body carries the `<!-- loom:tracker -->` marker | pass `tracker` |
//! | Champion's merge-risk hold digest (its title or leading marker, from a trusted author; #17660), whatever its labels | pass `digest` |
//! | a proposal label (`loom:architect`, `loom:hermit`, `loom:auditor`) without `loom:curated` or `loom:issue` | pass `proposal` |
//! | issue `loom:issue` + `loom:blocked`, capability-only park, every capability held | Builder (capability lane) |
//! | the same, a capability not held | pass `capability_missing` |
//! | `loom:curated` (not `loom:issue`) + `loom:blocked`, **dependency park** | Champion re-evaluate |
//! | any other blocked issue | pass `blocked` |
//! | landed: a merged **closing** PR (or one built on the issue's `feature/issue-N` branch into the default branch, #12251), issue still open | Curator keep-or-close |
//! | `loom:decision-malformed` | Curator |
//! | `loom:triage`, whatever other stage label it carries (#12713) | Curator |
//! | `loom:issue` whose body declares a capability, every declared one held by the host or by a seat on it (#17963) | Builder; the spawn lands it on a runtime whose execution environment holds them |
//! | the same, a declared capability held nowhere on this host, or a value outside the vocabulary | pass `capability_missing` |
//! | `loom:issue` | Builder |
//! | `loom:curated` | Champion promote |
//!
//! Applied after the table: either Builder row above whose issue has an open
//! native sub-issue passes `tracking_parent` (#11483), and is drawn again, with
//! no label change, once every child is closed.
//! | no stage label | Curator |
//!
//! The design's "cooling down" row is not here: cooldowns are local draw
//! state (the outcome ledger), applied by the draw (#11896), not by this
//! classifier.
//!
//! Notes on the rules that are easy to get wrong:
//!
//! - **A linked operator hold.** A hold on the issue a PR closes or builds
//!   waits for a person, and only a review needs no decision from them
//!   (#18005): a Judge or Doctor step is drawn, every other step the table
//!   gives the PR passes `operator` until the hold lifts. Nothing a review
//!   can do merges, and the rows an approval leads to (Champion merge, hold
//!   re-evaluation, triage) stay passed. The gates around the hold still pass
//!   a review step: the PR's own hold, `loom:frozen` on any linked issue, the
//!   hard exclusion, the host skip and claims. A verified `Part of` /
//!   `Contributes to` mention alone binds nothing (#14808), so a PR that only
//!   names a held issue is reviewed *and* merged as before. The pass orders
//!   as it did for a non-review step: the linked hold still wins over the
//!   gates below it.
//! - **Proposals.** `loom:architect`, `loom:hermit` and `loom:auditor`
//!   proposals stay on Champion's non-item interval run (design #11894 §6),
//!   so they pass here like `loom:epic`. A proposal that also carries
//!   `loom:curated` is curated work and gets Champion promote: the non-item
//!   run must not act on curated issues.
//! - **Landed.** Only a merged PR that *closes* the issue lands it. A merged
//!   `Part of #N` PR is a phase of unfinished work, so the issue keeps its
//!   stage (the same rule as [`super::landed_prefilter`]). A landing Curator
//!   already saw and kept (the trusted route marker naming that PR) does not
//!   route it again.
//! - **Park kinds.** Only a *dependency* park — a park record naming a blocker
//!   — is re-evaluable. Champion re-checks its blockers on every draw and
//!   lifts the park or leaves it (#12078); the classifier does not ask the
//!   forge first, and the Champion re-evaluation ladder
//!   (`step_dispatch::reeval_ladder`) spaces the draws of a park that stays.
//!   A quarantine (and the
//!   fast-fail park, which parks through the quarantine, #11854), the PR-less
//!   hold, a Champion hold record and an unstated park name no blocker, so
//!   Champion `--issue`'s "every blocker closed" check would be vacuously true
//!   for them (`champion-targeted.md`, `--issue` step 1). A hold record beside
//!   a dependency record keeps the hold's kind: fail closed.
//! - **A superseded hold.** A reason-only park record newer than the
//!   Champion hold in the PR body — an operator's `by=human` park over a
//!   held PR — makes the held approval and the Doctor repair pass `blocked`.
//!   A trusted release acknowledgement followed by a re-armed critical-file
//!   hold retires parks dated before the release (#17037, #17365).
//! - **A cycle grant.** An operator's grant (#17447, `champion_hold::doctor_grant`)
//!   is read from the PR's trusted comments and bound to the PR's live head
//!   by the gather. It lifts one thing: the cap (the Doctor-cycle cap or the
//!   thrash bound) that keeps a held PR in Doctor shape out of the Doctor
//!   draw, and the recovery pass's `loom:operator` routing that goes with
//!   it. A frozen PR, a superseding park record, a linked issue's hold and
//!   an operator label with no recommendation on record pass as before; the
//!   grant never yields Judge or Champion merge, and an uncapped PR's
//!   ordinary Doctor step carries none.
//! - **Triage.** An unlabelled PR (hand-opened, or a role stopped before
//!   labelling it) is Champion's, not Judge's (#12499): Champion adds
//!   `loom:review-requested`, or blocks it with a reason, or asks the
//!   operator. Each of those is a row above this one, so a triaged PR is
//!   never triaged again. A draft is the author's and passes `draft`.
//! - **Claims.** The registry's `claim` labels. On an item with an open PR the
//!   issue's `loom:building` is **not** a claim: it stays on the issue until
//!   the closing merge (#6199), so reading it as one would pass every PR.
//! - **Markers** come from trusted comments only ([`crate::comment_trust`], as
//!   #11885 reads the revise and verdict markers): [`IssueMarkers`] and
//!   [`PullMarkers`] are built from a [`TrustedComments`], which only a trust
//!   policy can produce, never from raw comments.
//!   Champion's promotion verdict marker is deliberately not an input: a
//!   promotion verdict is terminal (#11860), and Champion `--issue` reads the
//!   marker itself to go straight to Step 4's bound. Passing a curated issue
//!   for carrying one would keep it from ever reaching that bound (#4967).
//! - **Retired labels** are read as their replacement through the registry
//!   (`defaults/labels.json`), so an unmigrated `loom:operator-only` item
//!   passes and an unmigrated revise label reads as `loom:triage`.
//! - **Lanes.** A red-main fix keeps its lane ([`Lane::RedMain`], the draw's
//!   priority boost and backoff exemption, [`super::main_red_fix`]); a
//!   capability-only park is [`Lane::Capability`] (propose mode, #6893) and
//!   weight 0 on a host without the capability.
//! - **Capabilities are held per execution environment** (#17963). A marker
//!   on an unblocked `loom:issue` is no park: the item is drawn wherever
//!   some environment on the host — its own, or a seat configured to hold
//!   the capability — holds every declared value, and the spawn's runtime
//!   walk refuses a runtime whose seat does not (`capability_missing`, no
//!   label, no comment, drawn again later). An unmarked item is routed as
//!   before.
//!
//! Nothing calls this yet: the step engine is dark until a later child of
//! #11894 wires the draw (`#[allow(dead_code)]` is not needed: the items are
//! `pub` in the library crate).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::label_registry::Registry;
use crate::worktree_ops::gh::LinkageKind;
use crate::worktree_ops::linked_pr_listing::linked_issues;

// ============================================================================
// Labels the table names
// ============================================================================

const TRIAGE: &str = "loom:triage";
const CURATED: &str = "loom:curated";
const READY: &str = "loom:issue";
const BUILDING: &str = super::BUILDING_LABEL;
const REVIEW_REQUESTED: &str = "loom:review-requested";
const CHANGES_REQUESTED: &str = "loom:changes-requested";
const APPROVED: &str = "loom:pr";
const SEQUENCED: &str = "loom:sequenced";
const MERGE_CONFLICT: &str = "loom:merge-conflict";
const FROZEN: &str = "loom:frozen";
const DECISION_MALFORMED: &str = "loom:decision-malformed";

// ============================================================================
// Inputs
// ============================================================================

/// Everything one classification reads, for one repository.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inputs {
    /// The open issues.
    #[serde(default)]
    pub issues: Vec<IssueInput>,
    /// The open pull requests.
    #[serde(default)]
    pub pulls: Vec<PullInput>,
    /// This repository's lanes.
    #[serde(default)]
    pub repo: RepoInput,
    /// The host the draw runs on.
    #[serde(default)]
    pub host: HostInput,
}

/// One open issue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueInput {
    pub number: u32,
    /// The labels as listed; retired names are folded here, not by the caller.
    #[serde(default)]
    pub labels: Vec<String>,
    /// The kind of `loom:blocked` park the body declares ([`park_kind`]).
    #[serde(default)]
    pub park: ParkKind,
    /// The known capabilities the body declares ([`declared_capabilities`]),
    /// on a parked or an unblocked issue alike (#17963). ANDed.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Marker values outside the closed vocabulary (#17963): nothing can
    /// hold one, so a declaration carrying any is never drawable.
    #[serde(default)]
    pub unknown_capabilities: Vec<String>,
    /// Merged PRs that reference this issue, and how.
    #[serde(default)]
    pub merged_links: Vec<MergedLink>,
    /// Markers read from the issue's trusted comments.
    #[serde(default)]
    pub markers: IssueMarkers,
    /// The issue is a red-main fix the lane admits: it carries the
    /// `loom:main-red-fix` marker, filed by a trusted author when it is not
    /// yet `loom:issue` ([`super::main_red_fix`], #10118).
    #[serde(default)]
    pub red_fix: bool,
    /// The body carries the `<!-- loom:tracker -->` marker (#10886, #13244):
    /// a living tracker with no finite deliverable, never drawn as work.
    #[serde(default)]
    pub tracker: bool,
    /// The issue is Champion's merge-risk hold digest, written by a trusted
    /// author ([`crate::stale_blocked::digest::is_trusted_digest`], #17660):
    /// an informational issue Champion overwrites every pass, never drawn as
    /// work, with or without the `loom:blocked` it was created with.
    #[serde(default)]
    pub digest: bool,
    /// Open native sub-issues, when the listing carries the summary (#11483,
    /// #17750): a parent with at least one open child gets no Builder step
    /// ([`PassReason::TrackingParent`]). `None` (Gitea, an older payload) or
    /// `0` keeps the issue drawable.
    #[serde(default)]
    pub open_sub_issues: Option<u32>,
}

impl IssueInput {
    /// The open native sub-issues that make this a tracking parent no Builder
    /// step is drawn for this tick, or `None` when it may be built (#11483).
    #[must_use]
    pub fn open_sub_issues_blocking(&self) -> Option<u32> {
        self.open_sub_issues.filter(|&open| open > 0)
    }
}

/// A merged PR that references an issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedLink {
    pub pr: u32,
    pub kind: LinkKind,
}

/// How a merged PR references an issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    /// In the issue's closes-graph (a closing keyword or a Development-sidebar
    /// link), or built on the issue's Builder branch `feature/issue-N` into
    /// the default branch (#12251), merged after the issue was last reopened.
    Closes,
    /// A partial-increment reference (`Part of #N`, `Contributes to #N`), or a
    /// closing merge older than the issue's last reopen.
    PartOf,
}

/// Facts from an issue's **trusted** comments ([`crate::comment_trust`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueMarkers {
    /// Champion's revise marker for the current body stands unanswered
    /// (#11860): a send-back Curator answers at its Priority 0. Carried on
    /// the item for the draw; it does not change the step.
    #[serde(default)]
    pub send_back: bool,
    /// Merged PRs whose landed route marker Curator already kept
    /// ([`super::landed_prefilter::route_marker`]): their landing is not
    /// routed again.
    #[serde(default)]
    pub landed_kept: Vec<u32>,
}

/// The kind of `loom:blocked` park an issue carries, from its body park
/// records ([`crate::park_record`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParkKind {
    /// No park record (or not blocked).
    #[default]
    None,
    /// A record naming a blocker: the one kind Champion re-evaluates.
    Dependency,
    /// The insta-crash quarantine, and the fast-fail park that parks through
    /// it with the same record (#3939, #11854).
    Quarantine,
    /// The daemon's PR-less retry hold (#7972).
    PrlessHold,
    /// A Champion merge-risk or critical-file hold record (#11861).
    ChampionHold,
    /// A capability-only park: capability markers, no named blocker, no
    /// decision block (#6893).
    Capability,
    /// A record that names no blocker and no reason the daemon knows.
    Unstated,
}

/// One open pull request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullInput {
    pub number: u32,
    #[serde(default)]
    pub labels: Vec<String>,
    /// The PR description, for its link phrases.
    #[serde(default)]
    pub body: Option<String>,
    /// The head branch name.
    #[serde(default)]
    pub head_ref: Option<String>,
    /// The base branch name (#13737): a Loom stack branch marks a stacked child.
    #[serde(default)]
    pub base_ref: Option<String>,
    /// The head lives in this repository (not a fork).
    #[serde(default)]
    pub same_repo: bool,
    /// The author is known and untrusted (the H14 rule, #9548).
    #[serde(default)]
    pub author_untrusted: bool,
    /// The PR branch was missing from the current complete listing. A
    /// non-closing reference to a held issue may still be the Builder join.
    #[serde(default)]
    pub linkage_unverified: bool,
    /// The listing did not say which repository the head lives in, so
    /// `same_repo: false` does not confirm a fork.
    #[serde(default)]
    pub head_repo_unknown: bool,
    /// The PR is in GitHub's merge queue: it is never drawn again for merge.
    #[serde(default)]
    pub queued: bool,
    /// The PR is a draft (#12499): an unlabelled one is not drawn for review.
    #[serde(default)]
    pub draft: bool,
    /// Markers read from the PR's trusted comments.
    #[serde(default)]
    pub markers: PullMarkers,
}

/// Facts from a PR's **trusted** comments ([`PullMarkers::from_trusted`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullMarkers {
    /// A Champion hold stands ([`crate::champion_hold::standing_hold`]).
    #[serde(default)]
    pub champion_hold: bool,
    /// Latest trusted critical-file acknowledgement of the operator removing `loom:blocked`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_release_at: Option<chrono::DateTime<chrono::Utc>>,
    /// When the trusted thread last ended each kind of Champion hold (#17778,
    /// [`crate::champion_hold::HoldReleases`]): a hold's park record left in
    /// the PR body is a leftover only once a release of its kind postdates it.
    #[serde(
        default,
        skip_serializing_if = "crate::champion_hold::HoldReleases::is_empty"
    )]
    pub hold_releases: crate::champion_hold::HoldReleases,
    /// Champion must inspect a legacy hold or retry its same-head safeguards.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retry_protected: bool,
    /// The head a binding protected assessment named
    /// (`champion_hold::ProtectedHold::Bound`). It suppresses
    /// Champion only while the live head is still that head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_bound_head: Option<String>,
    /// The head a waiting protected assessment named
    /// (`champion_hold::ProtectedHold::Waiting`): a protected merge, whose
    /// Champion step needs a host checkout while the live head is still
    /// that head (#16710, [`Item::host_checkout`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_waiting_head: Option<String>,
    /// The standing ratification hold's Doctor handoff is still pending
    /// ([`crate::champion_hold::ratification_handoff_pending`]): Champion
    /// retries it, and no PR input records whether the retry can succeed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retry_ratification: bool,
    /// Doctor must not be drawn for this held PR: the Doctor-cycle cap was
    /// hit after the latest hold ([`crate::champion_hold::doctor_cycle_capped`]),
    /// or the multi-reviewer thrash bound fired on the same comments
    /// (#17167, [`crate::champion_hold::doctor_stopped`]).
    #[serde(default)]
    pub doctor_cycle_capped: bool,
    /// The thrash bound fired and no cap record stands for that streak
    /// (#17167, [`crate::champion_hold::review_thrash::read`]): the gather's
    /// park pass owes the PR the record
    /// (`crate::step_dispatch::review_thrash`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thrash_record_due: Option<crate::champion_hold::review_thrash::Thrash>,
    /// The head SHA the standing hold recorded
    /// ([`crate::champion_hold::unreleased_hold_head`]); `None` when there is
    /// no parseable record, or a release signal followed it (fail open).
    #[serde(default)]
    pub hold_head: Option<String>,
    /// The standing-authorization digest that hold recorded beside its head
    /// (#12933); `None` for a legacy hold, which is redrawn once.
    #[serde(default)]
    pub hold_auth: Option<String>,
    /// A trusted comment after the newest hold notice requests another look.
    /// Dispatch bookkeeping and Champion's own notices do not count.
    #[serde(default)]
    pub newer_hold_input: bool,
    /// Trusted thread identity for a release at the same head, excluding leases.
    #[serde(skip)]
    pub hold_thread: Option<String>,
    /// The last known markers identify the hold after a failed thread refresh.
    #[serde(skip)]
    pub hold_thread_stale: bool,
    /// Creation time of that notice, used to order formal reviews against it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The independent second review the verdict record still asks for
    /// (#16709, [`crate::verdict_gate::independent::second_review_wanted`]):
    /// the approved head and the runtimes that already approved it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_review: Option<SecondReview>,
    /// Whether the trusted thread records an orphan-stack replacement (#12767).
    /// `None` means the thread was not read this tick. The original can
    /// retain both Doctor labels while it remains open for descendants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orphan_stack_replaced: Option<bool>,
    /// An explicit Doctor-cycle cap record stands (no review-thrash bound).
    /// Stacked conflict repairs honor only this, so the thrash streak a
    /// recovery flag completes cannot cancel its own Doctor handoff.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit_cycle_cap: bool,
    /// The Capped-PR Recovery Pass routed this held PR to the operator
    /// (#11905, [`crate::champion_hold::capped_hold_routed`]): its
    /// `loom:operator` is the cap's routing, which a cycle grant supersedes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub capped_routed: bool,
    /// An operator's one-cycle grant stands on a capped PR (#17447,
    /// [`crate::champion_hold::doctor_grant`]): authorized and not yet
    /// consumed. Whether its head is the PR's is checked against the
    /// listing ([`PullMarkers::bind_cycle_grant`]); the cap alone then
    /// admits one Doctor pass. `None` after a failed thread refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle_grant: Option<crate::champion_hold::doctor_grant::Grant>,
    /// Earlier unspent grants displaced by a later operator grant. Only
    /// the gather's transition telemetry needs these, never the draw.
    #[serde(skip)]
    pub superseded_grants: Vec<crate::champion_hold::doctor_grant::Grant>,
    /// Current head is the exact repair submitted by the granted Doctor.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub grant_review: bool,
    /// The latest grant was consumed (#17447): what the thread says about
    /// its cycle, for the gather's close pass
    /// (`crate::step_dispatch::doctor_grant`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_cycle: Option<crate::champion_hold::doctor_grant::Consumed>,
}

pub use crate::verdict_gate::independent::SecondReview;

/// Repository facts used to classify a tick.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoInput {
    /// The base repository's `owner/repo` for qualified issue links. An
    /// omitted slug allows bare local references only.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub slug: String,
    /// Whether this repository is on GitHub.com, where full issue URLs can link it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub github_issue_urls: bool,
    /// `main` counts as red ([`super::RedMainLane::is_red`]).
    #[serde(default)]
    pub main_red: bool,
}

/// The host the draw runs on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInput {
    /// The capabilities this host's own environment holds
    /// ([`crate::capability::held_capabilities`]).
    #[serde(default)]
    pub held_capabilities: BTreeSet<String>,
    /// What each seat container on this host declares
    /// ([`crate::capability::seat_held_sets`], #17963). With the host's own,
    /// the environments a launch on this host can run in.
    #[serde(default)]
    pub held_in_seats: Vec<BTreeSet<String>>,
    /// This host's resolved `autonomous.workFinder.extraSkipLabels` (#13891,
    /// [`crate::work_finder::resolve_extra_skip_labels_with_config`]): an item
    /// carrying one is never drawn here, the step path's copy of the role-tick
    /// finder's `is_skipped_with_capabilities` veto. Empty (the default) leaves
    /// the table byte-identical.
    #[serde(default)]
    pub extra_skip_labels: Vec<String>,
    /// The caller places no launch (the fleet captain, #17963): a ready item's
    /// declaration is left to the worker that takes it.
    #[serde(default)]
    pub placed_by_worker: bool,
}

// ============================================================================
// Output
// ============================================================================

/// One item and its verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// The issue, when the item has one.
    pub issue: Option<u32>,
    /// The linked open PR, when the item has one.
    pub pr: Option<u32>,
    pub state: ItemState,
    pub verdict: Verdict,
    pub lane: Lane,
    /// [`IssueMarkers::send_back`].
    pub send_back: bool,
    /// The item's story points (#12957), a telemetry fact and never a draw
    /// term: its issue's single legal `points:*` label, or for an item with
    /// a PR, the label of the open issue the PR closes (its lowest closing
    /// link, the one it joins). `None` when unsized or the label is a defect
    /// ([`crate::story_points`]): absent, never `0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub story_points: Option<u32>,
    /// The listed open issue the item's PR closes (its lowest closing link),
    /// set on the item that owns the PR; telemetry only. A mere mention is not
    /// a link: `None` then, and on an item without a PR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closes_issue: Option<u32>,
    /// The standing-authorization digest the PR's hold recorded
    /// ([`PullMarkers::hold_auth`]); telemetry only (#13029), never a draw term.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_auth: Option<String>,
    /// Release evidence read by gather for a Champion hold re-evaluation.
    #[serde(skip)]
    pub hold_observation: Option<crate::step_dispatch::reeval_ladder::HoldObservation>,
    /// This item's PR is in the Judge or Doctor lane, even if it passes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pr_review: bool,
    /// The open issue that supplied the linked operator hold this item passed
    /// on (`operator`, or `operator_link_unverified` when the PR's branch
    /// metadata could not confirm the join). Absent when the label is on the
    /// PR itself, and on a review step the linked hold admits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator_hold_issue: Option<u32>,
    /// What the draw saw of the step's PR (#16722): set by the step tick's
    /// gather from reads it already made and sent with the captain claim.
    /// A verified Champion release can carry just the head and release evidence.
    #[serde(skip)]
    pub inputs: Option<crate::step_dispatch::input_fingerprint::InputFingerprint>,
    /// #16709: set on a Judge step drawn as an independent second review;
    /// the spawn refuses the runtimes it names. The step path re-checks its
    /// head against the PR's live head (`step_dispatch::gather`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_review: Option<SecondReview>,
    /// #16710: set on a Champion merge step whose PR is a protected merge at
    /// its live head (`step_dispatch::gather::protected_merges_at_head`): the
    /// spawn places it on a host checkout, which can register the revert watch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub host_checkout: bool,
    /// #17447: set on a Doctor step the cap alone would have refused, drawn
    /// under an operator's one-cycle grant at the PR's current head; the
    /// spawn consumes the grant before the session launches and carries its
    /// scope to Doctor. `None` on every other step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle_grant: Option<crate::champion_hold::doctor_grant::Grant>,
    /// #17963: the host capabilities a Builder step's issue declares, sorted.
    /// The spawn lands the step only on a runtime whose execution
    /// environment holds every one. Empty for every other step and item.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_capabilities: Vec<String>,
}

impl Item {
    /// The step, or `None` for a pass.
    #[must_use]
    pub fn step(&self) -> Option<Step> {
        match self.verdict {
            Verdict::Step(step) => Some(step),
            Verdict::Pass(_) => None,
        }
    }

    /// The number the step's role is invoked on (`/loom:<role> N`): the PR for
    /// a PR step, else the issue. `None` for a pass.
    #[must_use]
    pub fn target(&self) -> Option<u32> {
        let step = self.step()?;
        if step.acts_on_pr() {
            self.pr
        } else {
            self.issue
        }
    }
}

/// What the item's labels say it is, before the verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemState {
    Unlabeled,
    Triage,
    DecisionMalformed,
    Curated,
    Ready,
    Landed,
    Blocked,
    Epic,
    Tracker,
    /// A parent whose native sub-issues are still open (#11483): its
    /// children are the work.
    TrackingParent,
    Digest,
    Proposal,
    ReviewRequested,
    ChangesRequested,
    Approved,
    Held,
    Sequenced,
    Queued,
    Claimed,
    Operator,
    Frozen,
    Excluded,
    SharedPr,
    NoStage,
}

/// A step, or why there is none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Step(Step),
    Pass(PassReason),
}

/// One role session that advances an item by one stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Curator,
    CuratorKeepOrClose,
    ChampionPromote,
    ChampionReevaluate,
    Builder,
    Judge,
    Doctor,
    ChampionMerge,
    ChampionHoldReevaluate,
    /// An open, non-draft PR with no stage label and no hold (#12499):
    /// Champion sends it to review, blocks it or asks the operator, one label
    /// transition, so it never comes back here.
    ChampionTriage,
}

impl Step {
    /// The snake_case wire name (identical to the serde form).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Step::Curator => "curator",
            Step::CuratorKeepOrClose => "curator_keep_or_close",
            Step::ChampionPromote => "champion_promote",
            Step::ChampionReevaluate => "champion_reevaluate",
            Step::Builder => "builder",
            Step::Judge => "judge",
            Step::Doctor => "doctor",
            Step::ChampionMerge => "champion_merge",
            Step::ChampionHoldReevaluate => "champion_hold_reevaluate",
            Step::ChampionTriage => "champion_triage",
        }
    }

    /// The role that runs the step.
    #[must_use]
    pub fn role(self) -> &'static str {
        match self {
            Step::Curator | Step::CuratorKeepOrClose => "curator",
            Step::ChampionPromote
            | Step::ChampionReevaluate
            | Step::ChampionMerge
            | Step::ChampionHoldReevaluate
            | Step::ChampionTriage => "champion",
            Step::Builder => "builder",
            Step::Judge => "judge",
            Step::Doctor => "doctor",
        }
    }

    /// The step works the item's PR rather than its issue.
    #[must_use]
    pub fn acts_on_pr(self) -> bool {
        matches!(
            self,
            Step::Judge
                | Step::Doctor
                | Step::ChampionMerge
                | Step::ChampionHoldReevaluate
                | Step::ChampionTriage
        )
    }
}

/// Why an item has no step this tick (weight 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PassReason {
    Frozen,
    Operator,
    OperatorLinkUnverified,
    HardExclusion,
    /// A label in this host's `extraSkipLabels` (#13891): the host opted out
    /// of the item, e.g. a pilot issue reserved for another worker.
    HostSkipLabel,
    Claimed,
    Queued,
    /// A merge candidate whose live queue membership could not be verified this tick.
    QueueMembershipUnknown,
    SharedPr,
    Sequenced,
    Blocked,
    CapabilityMissing,
    Epic,
    Tracker,
    /// A parent with at least one open native sub-issue (#11483, #17750):
    /// no Builder step until every child is closed.
    TrackingParent,
    /// Champion's merge-risk hold digest (#17660): informational, not work.
    Digest,
    Proposal,
    NoStage,
    /// An open draft PR with no stage label (#12499): unfinished, never Judged.
    Draft,
    /// A Judge step whose PR head has CI still running (#12042). The
    /// classifier never answers it: the step tick's gather applies it from a
    /// forge read (`step_dispatch::gather::hold_ci_pending`), the step path's
    /// copy of the #12003 Judge gate.
    CiPending,
    /// A Judge step whose PR the no-verdict backstop holds (#11855, #15097):
    /// its passes at this head and label set already ended without a verdict
    /// often enough. The classifier never answers it: the step tick's gather
    /// applies it (`step_dispatch::gather::hold_judge_backstop`), the step
    /// path's copy of `pr_planning`'s `backstop_holds` rule, so the PR stops
    /// spending draw slots only to be refused by the pre-claim.
    BackstopHeld,
    /// A Champion-held PR still at the head its hold recorded, with no
    /// release signal (#12900). The classifier never answers it: the step
    /// tick's gather applies it (`step_dispatch::gather::hold_at_recorded_head`),
    /// because a `PullInput` carries no head SHA.
    HeldAtHead,
    /// A curated issue the promotion author gate holds (#10827) whose verdict
    /// would be the same again (#13142): its trusted gate marker names the
    /// issue's current title and body and the current trust rules, and no
    /// `loom:issue` has been applied. The classifier never answers it: the
    /// step tick's gather applies it
    /// (`step_dispatch::gather::hold_author_gated`).
    AuthorGateHeld,
    /// An approved PR flagged `loom:merge-conflict` (#13367): it cannot be
    /// handed to the merge queue, and Doctor's conflict queue owns the fix, so
    /// a `champion_merge` run would spend its slot on a rejection.
    Conflicting,
    /// An approved, unheld PR whose base is a Loom stack branch (#13737): the
    /// Champion janitor skips it (`stacked-on-loom-branch`, #12761) until the
    /// base is retargeted, so a `champion_merge` run would only be skipped.
    Stacked,
    /// A stacked conflict repair whose trusted thread was not read this tick.
    OrphanStackMarkersUnknown,
}

impl PassReason {
    /// The snake_case wire name (identical to the serde form).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Frozen => "frozen",
            Self::Operator => "operator",
            Self::OperatorLinkUnverified => "operator_link_unverified",
            Self::HardExclusion => "hard_exclusion",
            Self::HostSkipLabel => "host_skip_label",
            Self::Claimed => "claimed",
            Self::Queued => "queued",
            Self::QueueMembershipUnknown => "queue_membership_unknown",
            Self::SharedPr => "shared_pr",
            Self::Sequenced => "sequenced",
            Self::Blocked => "blocked",
            Self::CapabilityMissing => "capability_missing",
            Self::Epic => "epic",
            Self::Tracker => "tracker",
            Self::TrackingParent => "tracking_parent",
            Self::Digest => "digest",
            Self::Proposal => "proposal",
            Self::NoStage => "no_stage",
            Self::Draft => "draft",
            Self::CiPending => "ci_pending",
            Self::BackstopHeld => "backstop_held",
            Self::HeldAtHead => "held_at_head",
            Self::AuthorGateHeld => "author_gate_held",
            Self::Conflicting => "conflicting",
            Self::Stacked => "stacked",
            Self::OrphanStackMarkersUnknown => "orphan_stack_markers_unknown",
        }
    }
}

/// The dispatch lane an item rides in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lane {
    #[default]
    Normal,
    /// A red-main fix on a red repo ([`super::main_red_fix`]).
    RedMain,
    /// A capability-only park worked in propose mode (#6893).
    Capability,
}

// ============================================================================
// Join and classify
// ============================================================================

/// Join `inputs`' PRs to their issues and classify every item: issue items in
/// issue order, then PR-only items in PR order.
#[must_use]
pub fn classify(inputs: &Inputs) -> Vec<Item> {
    let by_number: BTreeMap<u32, &IssueInput> =
        inputs.issues.iter().map(|i| (i.number, i)).collect();
    let mut pulls: Vec<&PullInput> = inputs.pulls.iter().collect();
    pulls.sort_by_key(|p| p.number);
    // Each PR's links to listed open issues.
    let links: BTreeMap<u32, BTreeMap<u32, LinkageKind>> = pulls
        .iter()
        .map(|p| {
            let linked = linked_issues(
                &inputs.repo.slug,
                p.body.as_deref(),
                p.head_ref.as_deref(),
                p.same_repo,
                p.author_untrusted,
                inputs.repo.github_issue_urls,
            );
            let open = linked
                .into_iter()
                .filter(|(n, _)| by_number.contains_key(n))
                .collect();
            (p.number, open)
        })
        .collect();
    // issue -> the lowest PR that joined it; issue -> the lowest PR linking it.
    let mut joined: BTreeMap<u32, u32> = BTreeMap::new();
    let mut linking: BTreeMap<u32, u32> = BTreeMap::new();
    for p in &pulls {
        let l = &links[&p.number];
        if let Some(owner) = join_target(l) {
            joined.entry(owner).or_insert(p.number);
        }
        for &n in l.keys() {
            linking.entry(n).or_insert(p.number);
        }
    }
    let primary: BTreeSet<u32> = joined.values().copied().collect();
    let pr_of = |n: u32| pulls.iter().copied().find(|p| p.number == n);
    // The PR's linked open issues, for the hold and claim passes.
    let linked_of = |pr: &PullInput| -> Vec<&IssueInput> {
        links[&pr.number]
            .keys()
            .filter_map(|n| by_number.get(n).copied())
            .collect()
    };

    // The listed open issue a PR closes (its lowest closing link): whose
    // points a PR step carries (#12957).
    let closes_of = |pr: &PullInput| -> Option<&IssueInput> {
        links[&pr.number]
            .iter()
            .find(|(_, k)| **k == LinkageKind::Closes)
            .and_then(|(n, _)| by_number.get(n).copied())
    };

    let mut items = Vec::with_capacity(by_number.len() + pulls.len());
    for (&n, &issue) in &by_number {
        let (mut item, sized) = if let Some(pr) = joined.get(&n).and_then(|&p| pr_of(p)) {
            let mut linked = linked_of(pr);
            linked.retain(|i| i.number != n);
            linked.insert(0, issue);
            let item = classify_item(
                Some(issue),
                Some(pr),
                false,
                &linked,
                Some(&links[&pr.number]),
                inputs,
            );
            (item, closes_of(pr))
        } else if let Some(pr) = linking.get(&n).and_then(|&p| pr_of(p)) {
            // Another item's PR: this item is still its own issue.
            let item = classify_item(Some(issue), Some(pr), true, &[issue], None, inputs);
            (item, Some(issue))
        } else {
            let item = classify_item(Some(issue), None, false, &[issue], None, inputs);
            (item, Some(issue))
        };
        item.story_points = sized.and_then(story_points);
        item.closes_issue = joined
            .get(&n)
            .and_then(|&p| pr_of(p))
            .and_then(closes_of)
            .map(|i| i.number);
        items.push(item);
    }
    for pr in &pulls {
        if !primary.contains(&pr.number) {
            let mut item = classify_item(
                None,
                Some(pr),
                false,
                &linked_of(pr),
                Some(&links[&pr.number]),
                inputs,
            );
            item.story_points = closes_of(pr).and_then(story_points);
            item.closes_issue = closes_of(pr).map(|i| i.number);
            items.push(item);
        }
    }
    items
}

/// `issue`'s story points ([`Item::story_points`]). A stacked or
/// out-of-vocabulary label is warned about once per process and issue (the
/// classifier runs every tick), then logged at debug.
fn story_points(issue: &IssueInput) -> Option<u32> {
    use crate::story_points::{classify_points_labels, resolve_story_points, PointsLabels};
    use std::sync::{Mutex, OnceLock};
    match classify_points_labels(&issue.labels) {
        PointsLabels::One(points) => Some(points),
        PointsLabels::Absent => None,
        defect => {
            static WARNED: OnceLock<Mutex<BTreeSet<(u32, String)>>> = OnceLock::new();
            let fresh = WARNED
                .get_or_init(Mutex::default)
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert((issue.number, format!("{defect:?}")));
            if fresh {
                resolve_story_points(issue.number, &issue.labels)
            } else {
                log::debug!("issue #{}: story points omitted ({defect:?})", issue.number);
                None
            }
        }
    }
}

/// The issue a PR with links `l` joins: its lowest closing link, else its
/// lowest link of any kind.
fn join_target(l: &BTreeMap<u32, LinkageKind>) -> Option<u32> {
    l.iter()
        .find(|(_, k)| **k == LinkageKind::Closes)
        .or_else(|| l.iter().next())
        .map(|(n, _)| *n)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinkedOperatorHold {
    JoinedIssue(u32),
    /// A held issue named without a closing phrase, on a PR whose Builder
    /// branch could not be verified: possibly a join, so held like one.
    Unverified(u32),
    Mention(u32),
}

impl LinkedOperatorHold {
    /// The held issue this hold comes from.
    #[must_use]
    pub(crate) fn held_issue(self) -> Option<u32> {
        match self {
            Self::JoinedIssue(number) | Self::Unverified(number) => Some(number),
            Self::Mention(_) => None,
        }
    }
}

/// Check every confirmed join, including a second closing link. A mere
/// mention, including when there is no actual join, has no hold authority.
pub(crate) fn linked_operator_hold(
    links: &BTreeMap<u32, LinkageKind>,
    linkage_unverified: bool,
    held: impl Fn(u32) -> bool,
) -> Option<LinkedOperatorHold> {
    let mut mention = None;
    for (&number, &kind) in links {
        if !held(number) {
            continue;
        }
        if kind == LinkageKind::Closes {
            return Some(LinkedOperatorHold::JoinedIssue(number));
        }
        mention.get_or_insert(number);
    }
    mention.map(|number| {
        if linkage_unverified {
            LinkedOperatorHold::Unverified(number)
        } else {
            LinkedOperatorHold::Mention(number)
        }
    })
}

pub(crate) fn is_review_pr(labels: &[String]) -> bool {
    has(labels, CHANGES_REQUESTED) || has(labels, REVIEW_REQUESTED)
}

/// Classify one joined item. `shared`: the PR is another issue's item.
/// `linked` carries the open issues read by the frozen and claim gates.
/// `pr_links` is present only on the item that owns the PR.
fn classify_item(
    issue: Option<&IssueInput>,
    pr: Option<&PullInput>,
    shared: bool,
    linked: &[&IssueInput],
    pr_links: Option<&BTreeMap<u32, LinkageKind>>,
    inputs: &Inputs,
) -> Item {
    let issue_labels = issue
        .map(|i| canonical_labels(&i.labels))
        .unwrap_or_default();
    let pr_labels = pr.map(|p| canonical_labels(&p.labels)).unwrap_or_default();
    let lane = if inputs.repo.main_red && issue.is_some_and(|i| i.red_fix) {
        Lane::RedMain
    } else {
        Lane::Normal
    };
    // Only the item that owns the PR is gated on what the PR might link; an
    // issue that merely shares it keeps its own `shared_pr` row.
    let possible = pr
        .filter(|_| pr_links.is_some())
        .map_or_else(BTreeMap::new, |p| possible_links(p, &inputs.repo));
    let linked_labels = LinkedIssueLabels::new(
        linked.iter().map(|i| (i.number, i.labels.as_slice())),
        pr_links,
        pr.is_some_and(|p| p.linkage_unverified),
    )
    .with_possible(inputs.issues.iter().filter_map(|i| {
        let kind = *possible.get(&i.number)?;
        Some((i.number, kind, i.labels.as_slice()))
    }));
    let operator_on_pr = super::is_operator_hold(&pr_labels);
    let routing_opened = operator_on_pr
        && pr.is_some_and(|p| p.markers.capped_routed && p.granted_doctor(&pr_labels));
    let direct_operator_hold = (operator_on_pr && !routing_opened)
        || (pr_links.is_none() && super::is_operator_hold(&issue_labels));
    // #18005: a linked hold waits for a person, and only a review needs no
    // decision from them. The table's answer says whether this item's step is
    // one, so it runs first; a gate ahead of the linked hold still passes it.
    let decided = decide(issue, pr, &issue_labels, &pr_labels, shared, inputs);
    // The captain offers an unread stacked repair as a provisional Doctor step,
    // so a linked hold must leave that reason in place.
    let review_step = matches!(
        decided.1,
        Verdict::Step(Step::Judge | Step::Doctor)
            | Verdict::Pass(PassReason::OrphanStackMarkersUnknown)
    );
    let (state, verdict) = match linked_labels.label_pass(
        &pr_labels,
        direct_operator_hold,
        pr.is_some(),
        &inputs.host.extra_skip_labels,
        None,
        review_step,
    ) {
        Some((state, reason)) => (state, Verdict::Pass(reason)),
        None => decided,
    };
    // The issue a person has to act on: the one whose rule excluded the step.
    let mut holding_issue = match verdict {
        Verdict::Pass(PassReason::Operator) if !operator_on_pr || routing_opened => linked_labels
            .operator_hold
            .and_then(LinkedOperatorHold::held_issue),
        Verdict::Pass(PassReason::OperatorLinkUnverified) => {
            linked_labels.unverified_issue(&inputs.host.extra_skip_labels, review_step)
        }
        _ => None,
    };
    let unnamed_blocker = match (pr, verdict) {
        (Some(pr), Verdict::Step(_) | Verdict::Pass(PassReason::OrphanStackMarkersUnknown)) => {
            unnamed_join_blocker(pr, &inputs.host.extra_skip_labels, review_step, &inputs.issues)
        }
        _ => None,
    };
    let (state, verdict) = match unnamed_blocker {
        Some(number) => {
            holding_issue = Some(number);
            (ItemState::Operator, Verdict::Pass(PassReason::OperatorLinkUnverified))
        }
        None => (state, verdict),
    };
    let lane = match verdict {
        Verdict::Step(Step::Builder) if state == ItemState::Blocked => Lane::Capability,
        _ => lane,
    };
    Item {
        closes_issue: None,
        issue: issue.map(|i| i.number),
        pr: pr.map(|p| p.number),
        state,
        verdict,
        lane,
        send_back: issue.is_some_and(|i| i.markers.send_back),
        story_points: None,
        hold_observation: None,
        hold_auth: pr.and_then(|p| p.markers.hold_auth.clone()),
        pr_review: !shared && is_review_pr(&pr_labels),
        inputs: None,
        operator_hold_issue: holding_issue,
        second_review: pr
            .filter(|_| {
                state == ItemState::Held
                    && verdict == Verdict::Step(Step::Judge)
                    && has(&pr_labels, APPROVED)
            })
            .and_then(|p| p.markers.second_review.clone()),
        host_checkout: false,
        // #17447: the grant rides only on the Doctor step the cap would
        // have refused, so an uncapped PR's ordinary Doctor step never
        // consumes a grant that happens to stand on it.
        cycle_grant: match verdict {
            Verdict::Step(Step::Doctor) if pr.is_some_and(|p| p.markers.doctor_cycle_capped) => {
                pr.and_then(|p| p.markers.cycle_grant.clone())
            }
            _ => None,
        },
        required_capabilities: match (&verdict, issue) {
            (Verdict::Step(Step::Builder), Some(issue)) => issue.capabilities.clone(),
            _ => Vec::new(),
        },
    }
}

/// The issues `pr` links only if its unreported head repository turns out to
/// be this one: its Builder branch's, and an untrusted author's body links.
fn possible_links(pr: &PullInput, repo: &RepoInput) -> BTreeMap<u32, LinkageKind> {
    if !pr.head_repo_unknown {
        return BTreeMap::new();
    }
    hidden_links(
        &repo.slug,
        pr.body.as_deref(),
        pr.head_ref.as_deref(),
        pr.author_untrusted,
        repo.github_issue_urls,
    )
}

/// The links of a same-repository head that a fork head would not have.
pub(crate) fn hidden_links(
    owner_repo: &str,
    body: Option<&str>,
    head_ref: Option<&str>,
    known_untrusted: bool,
    github_issue_urls: bool,
) -> BTreeMap<u32, LinkageKind> {
    let links = |same_repo| {
        linked_issues(owner_repo, body, head_ref, same_repo, known_untrusted, github_issue_urls)
    };
    let confirmed = links(false);
    links(true)
        .into_iter()
        .filter(|(number, _)| !confirmed.contains_key(number))
        .collect()
}

/// Whether the linked-label rules refuse a step on a PR over an issue it might
/// link. `joins`: that link would be a closing one, the only kind an operator
/// hold binds through, and it binds no review (#18005).
fn refuses_possible_link(labels: &[String], joins: bool, skips: &[String], review: bool) -> bool {
    has(labels, FROZEN)
        || (joins && !review && super::is_operator_hold(labels))
        || crate::hard_exclusion::is_hard_excluded(labels)
        || has_host_skip_label(labels, skips)
        || is_claimed(labels, true, None)
}

/// Without a head branch any open issue may be the Builder join: the lowest
/// one whose labels would refuse the step.
fn unnamed_join_blocker(
    pr: &PullInput,
    skips: &[String],
    review_step: bool,
    issues: &[IssueInput],
) -> Option<u32> {
    if pr.head_ref.is_some() || !(pr.same_repo || pr.head_repo_unknown) {
        return None;
    }
    issues
        .iter()
        .filter(|i| refuses_possible_link(&canonical_labels(&i.labels), true, skips, review_step))
        .map(|i| i.number)
        .min()
}

/// Live labels of the open issues linked to one item. Both step dispatch and
/// a targeted protected Judge apply the same label gates before admitting it.
#[derive(Clone, Default)]
pub(crate) struct LinkedIssueLabels {
    labels: Vec<Vec<String>>,
    operator_hold: Option<LinkedOperatorHold>,
    /// Issues linked only if the PR's head is in this repository
    /// ([`hidden_links`]), with the kind of that link and their labels.
    possible: BTreeMap<u32, (LinkageKind, Vec<String>)>,
}

impl LinkedIssueLabels {
    pub(crate) fn new<'a>(
        issues: impl Iterator<Item = (u32, &'a [String])>,
        links: Option<&BTreeMap<u32, LinkageKind>>,
        linkage_unverified: bool,
    ) -> Self {
        let mut held = BTreeSet::new();
        let labels = issues
            .map(|(number, labels)| {
                if super::is_operator_hold(labels) {
                    held.insert(number);
                }
                canonical_labels(labels)
            })
            .collect();
        let operator_hold = links.and_then(|links| {
            linked_operator_hold(links, linkage_unverified, |n| held.contains(&n))
        });
        Self {
            labels,
            operator_hold,
            possible: BTreeMap::new(),
        }
    }

    /// Add the open issues of [`hidden_links`].
    pub(crate) fn with_possible<'a>(
        mut self,
        issues: impl Iterator<Item = (u32, LinkageKind, &'a [String])>,
    ) -> Self {
        self.possible = issues
            .map(|(number, kind, labels)| (number, (kind, canonical_labels(labels))))
            .collect();
        self
    }

    /// The issue behind an unverified-link pass: a held mention for a step
    /// that is not a review, else the lowest possible link a label rule
    /// refuses the step on.
    fn unverified_issue(&self, skips: &[String], review_step: bool) -> Option<u32> {
        if let Some(LinkedOperatorHold::Unverified(number)) = self.operator_hold {
            if !review_step {
                return Some(number);
            }
        }
        self.possible
            .iter()
            .find(|(_, (kind, l))| {
                refuses_possible_link(l, *kind == LinkageKind::Closes, skips, review_step)
            })
            .map(|(number, _)| *number)
    }

    /// Evaluate the direct and linked labels in dispatcher priority order.
    /// A Judge may reattach to its own PR claim, never to a linked issue's claim.
    /// A linked hold (a closing link to a held issue, or one the PR's branch
    /// metadata could not rule out) passes every step but `review_step`
    /// (#18005): a Judge or Doctor step needs no decision from the operator.
    /// Whichever way an unverified link resolves, a join or a mere mention,
    /// the review is admitted, so it is not waited for; a non-review step
    /// still fails closed on it.
    pub(crate) fn label_pass(
        &self,
        pr: &[String],
        direct_operator_hold: bool,
        pr_open: bool,
        skips: &[String],
        own_pr_claim: Option<&str>,
        review_step: bool,
    ) -> Option<(ItemState, PassReason)> {
        use PassReason as P;
        let any = |f: &dyn Fn(&[String]) -> bool| f(pr) || self.labels.iter().any(|l| f(l));
        if any(&|l| has(l, FROZEN)) {
            return Some((ItemState::Frozen, P::Frozen));
        }
        if direct_operator_hold
            || (!review_step
                && matches!(self.operator_hold, Some(LinkedOperatorHold::JoinedIssue(_))))
        {
            return Some((ItemState::Operator, P::Operator));
        }
        if !review_step && matches!(self.operator_hold, Some(LinkedOperatorHold::Unverified(_))) {
            return Some((ItemState::Operator, P::OperatorLinkUnverified));
        }
        if any(&crate::hard_exclusion::is_hard_excluded) {
            return Some((ItemState::Excluded, P::HardExclusion));
        }
        if any(&|l| has_host_skip_label(l, skips)) {
            return Some((ItemState::Excluded, P::HostSkipLabel));
        }
        if is_claimed(pr, true, own_pr_claim)
            || self.labels.iter().any(|l| is_claimed(l, pr_open, None))
        {
            return Some((ItemState::Claimed, P::Claimed));
        }
        if self.unverified_issue(skips, review_step).is_some() {
            return Some((ItemState::Operator, P::OperatorLinkUnverified));
        }
        None
    }
}

/// The §4.1 table after the shared label gates, in order (module docs).
fn decide(
    issue: Option<&IssueInput>,
    pr: Option<&PullInput>,
    issue_labels: &[String],
    pr_labels: &[String],
    shared: bool,
    inputs: &Inputs,
) -> (ItemState, Verdict) {
    use PassReason as P;
    let pass = |s: ItemState, r: PassReason| (s, Verdict::Pass(r));
    if let Some(pr) = pr {
        if pr.queued {
            return pass(ItemState::Queued, P::Queued);
        }
        if shared {
            return pass(ItemState::SharedPr, P::SharedPr);
        }
        return decide_pr(pr, pr_labels);
    }
    let Some(issue) = issue else {
        return pass(ItemState::NoStage, P::NoStage);
    };
    let (state, verdict) = decide_issue(issue, issue_labels, &inputs.host);
    // #11483: a parent decomposed into native sub-issues keeps `loom:issue`
    // while its slices land as `Part of #N`, so a Builder dispatched on it
    // declines. With a child still open it gets no Builder step, whatever
    // row above gave it one; closed or absent children leave it be.
    if verdict == Verdict::Step(Step::Builder) && issue.open_sub_issues_blocking().is_some() {
        return pass(ItemState::TrackingParent, P::TrackingParent);
    }
    (state, verdict)
}

/// Doctor candidates with a stackable or unknown base need a trusted thread
/// read to rule out an open, already-replaced orphan.
pub(crate) fn needs_orphan_stack_markers(labels: &[String], base: Option<&str>) -> bool {
    // A legacy original can still carry `loom:pr` instead of the verdict label.
    (has(labels, CHANGES_REQUESTED) || has(labels, APPROVED))
        && has(labels, MERGE_CONFLICT)
        && base.is_none_or(crate::merge_pr::stacked_children::is_stackable_parent_branch)
}

/// The PR rows of the table.
pub(crate) fn decide_pr(pr: &PullInput, labels: &[String]) -> (ItemState, Verdict) {
    let step = |s: ItemState, st: Step| (s, Verdict::Step(st));
    let changes_requested = has(labels, CHANGES_REQUESTED);
    let conflict_repair = changes_requested && has(labels, MERGE_CONFLICT);
    // A conflict repair can update the follower against its base while the
    // sequencing label continues to fence the merge (#14812).
    if has(labels, SEQUENCED) && !conflict_repair {
        return (ItemState::Sequenced, Verdict::Pass(PassReason::Sequenced));
    }
    let needs_orphan_markers = needs_orphan_stack_markers(labels, pr.base_ref.as_deref());
    let orphan_markers_unknown = needs_orphan_markers && pr.markers.orphan_stack_replaced.is_none();
    let orphan_replaced = pr.markers.orphan_stack_replaced == Some(true);
    if super::is_blocked_hold(labels) {
        let hold = pr.markers.champion_hold;
        let superseded = crate::champion_hold::superseding_park_since(
            pr.body.as_deref().unwrap_or_default(),
            pr.markers.blocked_release_at,
        );
        if hold && has(labels, APPROVED) && !changes_requested && !superseded {
            // #16709: a protected PR one runtime short of its two-runtime
            // proof gets the independent second Judge first; once that
            // verdict lands (a release signal for the hold), Champion
            // re-evaluates as before. A Doctor-cycle-capped PR is parked for
            // operator disposition, not awaiting another Judge review (#17365).
            if pr.markers.second_review.is_some()
                && !has(labels, REVIEW_REQUESTED)
                && !pr.markers.doctor_cycle_capped
            {
                return step(ItemState::Held, Step::Judge);
            }
            return step(ItemState::Held, Step::ChampionHoldReevaluate);
        }
        // A newer park record in the body (an operator's `by=human` park)
        // supersedes the hold: the PR is parked for a person, not repaired
        // (#17037).
        // #17447: an operator's one-cycle grant admits one Doctor step past
        // either cap (the Doctor-cycle cap or the thrash bound) and past
        // the recovery pass's operator routing; the gather has bound it to
        // the PR's live head, and the spawn consumes it before Doctor runs.
        let ordinary = hold
            && !pr.markers.hold_thread_stale
            && !pr.markers.doctor_cycle_capped
            && !superseded
            && crate::champion_hold::doctor_shape(labels);
        if (ordinary || pr.granted_doctor(labels)) && !orphan_replaced && !orphan_markers_unknown {
            return step(ItemState::Held, Step::Doctor);
        }
        if (hold
            || (pr.markers.grant_review
                && pr
                    .markers
                    .grant_park_allows(pr.body.as_deref().unwrap_or_default())))
            && crate::champion_hold::judge_shape(labels)
        {
            return step(ItemState::Held, Step::Judge);
        }
        return (ItemState::Blocked, Verdict::Pass(PassReason::Blocked));
    }
    let stacked = pr
        .base_ref
        .as_deref()
        .is_some_and(crate::merge_pr::stacked_children::is_stackable_parent_branch);
    // Verdict-label precedence: `loom:pr` always loses to the other verdicts
    // (Champion's Verdict-State Janitor), so a contradictory PR is never merged.
    if changes_requested {
        if orphan_markers_unknown {
            return (
                ItemState::ChangesRequested,
                Verdict::Pass(PassReason::OrphanStackMarkersUnknown),
            );
        }
        if orphan_replaced || (needs_orphan_markers && pr.markers.explicit_cycle_cap) {
            return (ItemState::ChangesRequested, Verdict::Pass(PassReason::Stacked));
        }
        step(ItemState::ChangesRequested, Step::Doctor)
    } else if has(labels, REVIEW_REQUESTED) {
        step(ItemState::ReviewRequested, Step::Judge)
    } else if has(labels, APPROVED) {
        if has(labels, MERGE_CONFLICT) {
            return (ItemState::Approved, Verdict::Pass(PassReason::Conflicting));
        }
        // Same predicate the janitor's classifier uses, so they cannot disagree.
        if stacked {
            return (ItemState::Approved, Verdict::Pass(PassReason::Stacked));
        }
        step(ItemState::Approved, Step::ChampionMerge)
    } else if pr.draft {
        (ItemState::NoStage, Verdict::Pass(PassReason::Draft))
    } else {
        // No stage label and no hold (#12499, operator ruling): Champion
        // triages it once, and its one label transition (review-requested,
        // blocked or operator) takes the PR to a row above for good.
        step(ItemState::NoStage, Step::ChampionTriage)
    }
}

/// The issue rows of the table (no open PR).
fn decide_issue(issue: &IssueInput, labels: &[String], host: &HostInput) -> (ItemState, Verdict) {
    let step = |s: ItemState, st: Step| (s, Verdict::Step(st));
    let pass = |s: ItemState, r: PassReason| (s, Verdict::Pass(r));
    if has(labels, super::EPIC_LABEL) {
        return pass(ItemState::Epic, PassReason::Epic);
    }
    if issue.tracker {
        return pass(ItemState::Tracker, PassReason::Tracker);
    }
    // Ahead of every stage row, the unlabeled one included: a maintainer may
    // remove the digest's creation-time `loom:blocked`, and the issue is no
    // more Curator's work without it (#17660).
    if issue.digest {
        return pass(ItemState::Digest, PassReason::Digest);
    }
    // A proposal that is already promoted (`loom:issue`) or curated is item
    // work; Champion's own proposal query skips those too (`champion.md`
    // Priority 3 excludes `loom:issue` / `loom:building`). A proposal carrying
    // `loom:triage` or `loom:decision-malformed` is a Champion send-back and
    // is Curator's turn (#13623): fall through to the Curator rows below.
    if is_proposal(labels)
        && !has(labels, CURATED)
        && !has(labels, READY)
        && !has(labels, TRIAGE)
        && !has(labels, DECISION_MALFORMED)
    {
        return pass(ItemState::Proposal, PassReason::Proposal);
    }
    if super::is_blocked_hold(labels) {
        if issue.park == ParkKind::Capability && has(labels, READY) {
            // The propose-only lane (#6893): this host's own environment
            // holds every declared capability.
            let held = declares_only_known(issue)
                && !issue.capabilities.is_empty()
                && issue
                    .capabilities
                    .iter()
                    .all(|c| host.held_capabilities.contains(c));
            return if held {
                step(ItemState::Blocked, Step::Builder)
            } else {
                pass(ItemState::Blocked, PassReason::CapabilityMissing)
            };
        }
        if has(labels, CURATED) && !has(labels, READY) && issue.park == ParkKind::Dependency {
            return step(ItemState::Blocked, Step::ChampionReevaluate);
        }
        return pass(ItemState::Blocked, PassReason::Blocked);
    }
    if is_landed(issue) {
        return step(ItemState::Landed, Step::CuratorKeepOrClose);
    }
    if has(labels, DECISION_MALFORMED) {
        step(ItemState::DecisionMalformed, Step::Curator)
    } else if has(labels, TRIAGE) {
        // `loom:triage` beside `loom:curated` or `loom:issue` is still
        // Curator's turn (#12713): every writer of the label (intake, the
        // landed router, a Champion send-back, the past-intake demotion)
        // means exactly that, `check-claim` already refuses a Builder on it
        // (`LabelLeg::AwaitingCurator`), and the landed guard reads its
        // removal as Curator's keep. Ranking the stage labels above it sent
        // a routed issue to Champion promote (`loom:issue` back on, `loom:
        // triage` never off) and froze it: refused `already_landed` at every
        // Builder spawn, invisible to the Curator's queue.
        step(ItemState::Triage, Step::Curator)
    } else if has(labels, READY) {
        // #17963: a marker on an unblocked item is a constraint on where the
        // ordinary Builder run may land, not a park. Some environment on this
        // host must hold every declared capability for the step to be drawn;
        // the spawn then picks the runtime whose environment does.
        // A caller that places nothing omits only a value no host can hold.
        let placed_elsewhere = host.placed_by_worker
            && issue
                .unknown_capabilities
                .iter()
                .all(|c| c == crate::step_dispatch::gather::UNREAD_DECLARATION);
        if !placed_elsewhere
            && (!issue.capabilities.is_empty() || !issue.unknown_capabilities.is_empty())
        {
            // One environment must hold the whole set.
            let holds_all = |held: &std::collections::BTreeSet<String>| {
                issue.capabilities.iter().all(|c| held.contains(c))
            };
            return if declares_only_known(issue)
                && !issue.capabilities.is_empty()
                && (holds_all(&host.held_capabilities) || host.held_in_seats.iter().any(holds_all))
            {
                step(ItemState::Ready, Step::Builder)
            } else {
                log::info!(
                    "issue #{}: capability_missing: no environment on this host holds all of \
                     [{}] (unknown: [{}])",
                    issue.number,
                    issue.capabilities.join(", "),
                    issue.unknown_capabilities.join(", ")
                );
                pass(ItemState::Ready, PassReason::CapabilityMissing)
            };
        }
        step(ItemState::Ready, Step::Builder)
    } else if has(labels, CURATED) {
        step(ItemState::Curated, Step::ChampionPromote)
    } else {
        step(ItemState::Unlabeled, Step::Curator)
    }
}

/// Whether the issue's declaration carries no value outside the closed
/// vocabulary: one it does is held by nothing, however capable the host.
fn declares_only_known(issue: &IssueInput) -> bool {
    issue.unknown_capabilities.is_empty()
}

/// A merged PR closes the issue, and Curator has not already kept that landing.
fn is_landed(issue: &IssueInput) -> bool {
    issue
        .merged_links
        .iter()
        .any(|l| l.kind == LinkKind::Closes && !issue.markers.landed_kept.contains(&l.pr))
}

/// A proposal label (the registry's `champion_path` labels, less the epic
/// container): `loom:architect`, `loom:hermit`, `loom:auditor`.
fn is_proposal(labels: &[String]) -> bool {
    labels.iter().any(|l| {
        l != super::EPIC_LABEL
            && Registry::embedded()
                .get(l)
                .is_some_and(|d| d.property("champion_path") == Some(true))
    })
}

fn has_host_skip_label(labels: &[String], skips: &[String]) -> bool {
    !skips.is_empty() && labels.iter().any(|label| skips.contains(label))
}

/// A registry claim label blocks work, except `loom:building` once a PR is
/// open (it stays until the closing merge) and the caller's own claim label.
fn is_claimed(labels: &[String], pr_open: bool, own_claim_label: Option<&str>) -> bool {
    let claims = Registry::embedded().with_kind("claim");
    labels.iter().any(|l| {
        claims.contains(&l.as_str())
            && !(pr_open && l == BUILDING)
            && Some(l.as_str()) != own_claim_label
    })
}

/// `labels` with every retired name read as its replacement (dropped when it
/// has none), and the replacement's `also_remove` labels dropped (#11795,
/// #11860), through the registry.
pub(crate) fn canonical_labels(labels: &[String]) -> Vec<String> {
    let reg = Registry::embedded();
    let mut out: Vec<String> = Vec::with_capacity(labels.len());
    let mut drop: BTreeSet<String> = BTreeSet::new();
    for l in labels {
        match reg.get_retired(l) {
            Some(r) => {
                drop.extend(r.also_remove.iter().cloned());
                if let Some(to) = &r.replaced_by {
                    out.push(to.clone());
                }
            }
            None => out.push(l.clone()),
        }
    }
    out.retain(|l| !drop.contains(l));
    out.sort();
    out.dedup();
    out
}

fn has(labels: &[String], label: &str) -> bool {
    labels.iter().any(|l| l == label)
}

// ============================================================================
// Adapters: body- and comment-borne facts, from the parsers that own them
// ============================================================================

/// The kind of park `body` declares for an item carrying `labels`.
///
/// A hold record wins over a dependency record or capability markers beside
/// it (fail closed: a quarantined issue with a stale `Blocked by:` line or a
/// capability marker is still quarantined).
#[must_use]
pub fn park_kind(labels: &[String], body: Option<&str>) -> ParkKind {
    use crate::capability::{route_mechanical, MechanicalRouting};
    use crate::sweep_registry::park_hold::{self, PRLESS_HOLD_REASON, QUARANTINE_HOLD_REASON};

    let Some(body) = body else {
        return ParkKind::None;
    };
    let records = crate::park_record::parse(body);
    let reason_is = |want: &str| {
        records
            .iter()
            .any(|r| park_hold::is_daemon_hold(r) && r.reason.as_deref() == Some(want))
    };
    if reason_is(QUARANTINE_HOLD_REASON) {
        ParkKind::Quarantine
    } else if reason_is(PRLESS_HOLD_REASON) {
        ParkKind::PrlessHold
    } else if crate::champion_hold::body_declares_hold(body) {
        ParkKind::ChampionHold
    } else if matches!(
        route_mechanical(labels, Some(body), &BTreeSet::new()),
        MechanicalRouting::MissingCapabilities { .. }
    ) {
        ParkKind::Capability
    } else if records.iter().any(|r| r.blocker.is_some()) {
        ParkKind::Dependency
    } else if records.is_empty() {
        ParkKind::None
    } else {
        ParkKind::Unstated
    }
}

/// The capabilities a capability-only park declares, sorted. Empty when the
/// declaration carries an unknown value: fail closed, nothing can hold it.
#[must_use]
pub fn declared_capabilities(body: &str) -> Vec<String> {
    let decl = crate::capability::extract_capability_markers(body);
    if decl.unknown.is_empty() {
        decl.required.into_iter().collect()
    } else {
        Vec::new()
    }
}

/// The whole declaration a body carries, known and unknown values apart
/// (#17963): the gather's read for every issue, parked or not.
#[must_use]
pub fn declared_capability_set(body: &str) -> crate::capability::CapabilityDeclaration {
    crate::capability::extract_capability_markers(body)
}

/// Comment bodies a trust policy believes, oldest first.
///
/// The only way to build one outside tests is [`TrustedComments::filtered`],
/// which applies [`crate::comment_trust`]'s rules (#9548). The marker
/// constructors take this type, so a marker from an untrusted author (prose,
/// not state) cannot reach the classifier by accident.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustedComments(Vec<String>, Vec<serde_json::Value>);

impl TrustedComments {
    /// The bodies of the comments in `comments` (REST or GraphQL comment
    /// objects, oldest first) that `policy` trusts.
    #[must_use]
    pub fn filtered(
        policy: &crate::comment_trust::TrustPolicy,
        comments: Vec<serde_json::Value>,
    ) -> Self {
        let records = policy.filter(comments);
        Self(crate::comment_trust::records::bodies(&records), records)
    }

    /// The trusted comment objects themselves (ids and authors kept), oldest
    /// first: the two-runtime proof's binding reads them (#16709).
    #[must_use]
    pub fn records(&self) -> &[serde_json::Value] {
        &self.1
    }

    /// The trusted bodies, oldest first.
    #[must_use]
    pub fn bodies(&self) -> &[String] {
        &self.0
    }
}

/// Champion's revise marker for an issue `title` + `body`
/// (`champion-issue-promo.md`: `printf '%s\n%s'` of the two after the shell's
/// `$(...)` strips their trailing newlines, SHA-256, first 16 hex).
#[must_use]
pub fn revise_marker(title: &str, body: &str) -> String {
    let text = format!("{}\n{}", title.trim_end_matches('\n'), body.trim_end_matches('\n'));
    format!("<!-- champion:revise:body-{} -->", crate::short_hash::short_sha16(&text))
}

/// The merged PRs named by landed route markers
/// ([`super::landed_prefilter::route_marker`]) in `text`.
fn landed_route_prs(text: &str) -> Vec<u32> {
    const OPEN: &str = "<!-- loom:landed-route pr=";
    text.match_indices(OPEN)
        .filter_map(|(at, _)| {
            let rest = &text[at + OPEN.len()..];
            let end = rest.find(" -->")?;
            rest[..end].parse().ok()
        })
        .collect()
}

impl IssueMarkers {
    /// From an issue's trusted comments and its current `title` and `body`:
    /// the send-back stands while a revise marker names the current text
    /// (#11860), and every landed route marker is a kept landing.
    #[must_use]
    pub fn from_trusted(trusted: &TrustedComments, title: &str, body: &str) -> Self {
        let marker = revise_marker(title, body);
        let mut landed_kept: Vec<u32> = trusted
            .bodies()
            .iter()
            .flat_map(|c| landed_route_prs(c))
            .collect();
        landed_kept.sort_unstable();
        landed_kept.dedup();
        Self {
            send_back: trusted.bodies().iter().any(|c| c.contains(&marker)),
            landed_kept,
        }
    }
}

impl PullMarkers {
    pub(crate) fn grant_park_allows(&self, body: &str) -> bool {
        self.grant_park_refusal(body).is_none()
    }

    /// What in the PR body's park records keeps a cycle grant from the PR
    /// (#17778, [`crate::champion_hold::park_refusal`]); `None` when nothing does.
    pub(crate) fn grant_park_refusal(
        &self,
        body: &str,
    ) -> Option<crate::champion_hold::ParkRefusal> {
        crate::champion_hold::park_refusal(
            body,
            self.champion_hold,
            self.blocked_release_at,
            &self.hold_releases,
        )
    }

    /// From a PR's trusted comments, the thrash bound at its default length
    /// ([`crate::champion_hold::review_thrash::DEFAULT_HEADS`]).
    #[must_use]
    pub fn from_trusted(trusted: &TrustedComments, nwo: &str, pr: u32) -> Self {
        Self::from_trusted_bounded(
            trusted,
            nwo,
            pr,
            crate::champion_hold::review_thrash::DEFAULT_HEADS,
        )
    }

    /// From a PR's trusted comments, the thrash bound at `thrash_heads`
    /// (#17167; `0` leaves the bound off).
    #[must_use]
    pub fn from_trusted_bounded(
        trusted: &TrustedComments,
        nwo: &str,
        pr: u32,
        thrash_heads: usize,
    ) -> Self {
        use crate::champion_hold;
        let bodies = trusted.bodies();
        use crate::champion_hold::{protected_hold, ProtectedHold};
        let standing = champion_hold::standing_hold(bodies);
        // A standing ratification hold takes precedence and is Bound.
        // Its review stamp wakes Champion on new key evidence, and Champion
        // applies the author/session gate before routing to Doctor.
        let protected =
            standing.map_or(ProtectedHold::Bound(None), |kind| protected_hold(bodies, kind));
        let (hold_head, hold_auth) = champion_hold::unreleased_hold(bodies).unzip();
        let reviews = hold_head.as_deref().and_then(|head| {
            champion_hold::ratification_reviews(bodies, trusted.records(), nwo, pr, head)
        });
        let (hold_at, newer_hold_input) = champion_hold::hold_inputs(trusted.records());
        let thrash = champion_hold::review_thrash::read_for_pr(
            bodies,
            thrash_heads,
            Some(&format!("{nwo}#{pr}")),
        );
        let stopped = thrash.thrash.is_some();
        let record_due = thrash.record_due;
        let explicit_cycle_cap = champion_hold::doctor_cycle_capped(bodies);
        let doctor_cycle_capped = explicit_cycle_cap || stopped;
        Self {
            champion_hold: standing.is_some(),
            blocked_release_at: champion_hold::blocked_release_at(trusted.records()),
            hold_releases: champion_hold::hold_releases(trusted.records()),
            retry_protected: !matches!(protected, ProtectedHold::Bound(_)) && !doctor_cycle_capped,
            protected_bound_head: match &protected {
                ProtectedHold::Bound(head) => head.clone(),
                _ => None,
            },
            protected_waiting_head: match &protected {
                ProtectedHold::Waiting(head) => Some(head.clone()),
                _ => None,
            },
            retry_ratification: champion_hold::ratification_handoff_pending(bodies),
            doctor_cycle_capped,
            explicit_cycle_cap,
            thrash_record_due: thrash.thrash.filter(|_| record_due),
            hold_head,
            hold_auth: hold_auth.flatten(),
            hold_thread_stale: false,
            newer_hold_input: newer_hold_input || reviews.as_ref().is_some_and(|r| r.changed),
            hold_thread: hold_at.and_then(|_| {
                crate::step_dispatch::input_fingerprint::hold_comments(
                    trusted.records(),
                    reviews.as_ref().map(|r| r.stamp.as_str()),
                )
            }),
            hold_at,
            second_review: match protected {
                ProtectedHold::Waiting(head) if !doctor_cycle_capped => {
                    crate::verdict_gate::independent::second_review_wanted(trusted.records(), &head)
                }
                _ => None,
            },
            orphan_stack_replaced: Some(crate::orphan_replace::replaced_by(bodies).is_some()),
            capped_routed: champion_hold::capped_hold_routed(bodies),
            cycle_grant: None,
            superseded_grants: Vec::new(),
            grant_cycle: None,
            grant_review: false,
        }
    }

    /// Read the cycle grant (#17447) off the same trusted comments under
    /// `policy`: a standing grant ([`Self::cycle_grant`]) and the latest
    /// consumption's cycle ([`Self::grant_cycle`]). Only an operator's
    /// grant stands; the head it names is bound by
    /// [`Self::bind_cycle_grant`], against the listing.
    #[must_use]
    pub fn with_cycle_grant(
        mut self,
        trusted: &TrustedComments,
        policy: &crate::comment_trust::TrustPolicy,
        block_id: &str,
    ) -> Self {
        let reading = crate::champion_hold::doctor_grant::read(trusted.records(), policy, block_id);
        // The close or a cancelled launch can reapply inbox routing after
        // the original recommendation. Its edit is the routing acknowledgement.
        self.capped_routed |= trusted.records().iter().any(|r| {
            r["body"]
                .as_str()
                .is_some_and(crate::champion_hold::doctor_grant::restored_routing)
                && r["updated_at"]
                    .as_str()
                    .and_then(|s| s.parse::<chrono::DateTime<chrono::Utc>>().ok())
                    .is_some_and(|updated| self.hold_at.is_none_or(|hold| updated >= hold))
        });
        self.cycle_grant = reading.standing;
        self.superseded_grants = reading.superseded;
        self.grant_cycle = reading.consumed;
        self
    }

    /// Bind the standing grant to the PR's live `head`, as the open-PR
    /// listing gave it: a grant for another head, or an unknown head (fail
    /// closed), admits nothing and is dropped here.
    pub fn bind_cycle_grant(&mut self, head: Option<&str>) {
        if let Some(cycle) = &self.grant_cycle {
            // A failed cap write cannot reopen Doctor on this classification.
            // The consumed head stays spent even if a fresh hold resets the old cap.
            self.doctor_cycle_capped |= cycle.stops_doctor_at(head);
            self.grant_review = cycle.review_at(head);
        }
        if self.cycle_grant.as_ref().is_some_and(|g| !g.is_at(head)) {
            self.cycle_grant = None;
        }
    }
}

/// Without both fields the pull listing cannot confirm or rule out a
/// same-repository Builder branch join.
pub(crate) fn branch_metadata_unverified(row: &crate::forge_pull_listing::RestPull) -> bool {
    row.head_ref.is_none() || row.head_repo.is_none()
}

impl PullInput {
    fn granted_doctor(&self, labels: &[String]) -> bool {
        self.markers.cycle_grant.is_some() && self.grant_refusal(labels).is_none()
    }

    /// Why the cycle grant standing on this PR admits no Doctor step (#17778):
    /// the draw's own conditions, each named for the operator. `None` when
    /// the grant is admitted.
    pub(crate) fn grant_refusal(&self, labels: &[String]) -> Option<&'static str> {
        let body = self.body.as_deref().unwrap_or_default();
        if !self.markers.doctor_cycle_capped {
            return Some("cap_lifted");
        }
        if has(labels, FROZEN) {
            return Some("frozen_label");
        }
        if super::is_operator_hold(labels)
            && !(self.markers.capped_routed
                && !crate::operator_decision::render::has_decision_block(body))
        {
            return Some("operator_hold");
        }
        if !crate::champion_hold::doctor_shape_granted(labels) {
            return Some("labels_not_grantable");
        }
        match self.markers.grant_park_refusal(body) {
            Some(crate::champion_hold::ParkRefusal::IndependentPark) => Some("independent_park"),
            Some(crate::champion_hold::ParkRefusal::UnreleasedHold) => {
                Some("unreleased_hold_record")
            }
            Some(crate::champion_hold::ParkRefusal::NoSweepPark) => Some("no_sweep_park"),
            None => None,
        }
    }

    /// From an open-PR listing row of `owner_repo`, with the trust facts the
    /// open-PR guard reads (`policy`), merge-queue membership and markers.
    #[must_use]
    pub fn from_rest(
        row: &crate::forge_pull_listing::RestPull,
        owner_repo: &str,
        policy: &crate::comment_trust::TrustPolicy,
        queued: bool,
        markers: PullMarkers,
    ) -> Self {
        let (same_repo, author_untrusted) =
            crate::worktree_ops::linked_pr_listing::link_facts(row, owner_repo, policy);
        Self {
            number: row.number,
            labels: row.labels.clone(),
            body: row.body.clone(),
            head_ref: row.head_ref.clone(),
            base_ref: row.base_ref.clone(),
            same_repo,
            author_untrusted,
            linkage_unverified: branch_metadata_unverified(row),
            head_repo_unknown: row.head_repo.is_none(),
            queued,
            draft: row.draft,
            markers,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "step_item_tests.rs"]
mod tests;
