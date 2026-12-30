//! `loom-daemon forge check-claim <issue>` — the aggregated pre-flight
//! claim-CAS probe (issue #9453 Phase 1).
//!
//! # Why this exists
//!
//! `forge check-open-pr` (#8551) answered exactly one of the four questions a
//! claimant must ask before taking an issue. Between 2026-09-29 and
//! 2026-09-30, four cross-lane races (#9430, #9432, #9638, #9586 — a
//! hand-claim lane and the daemon fleet building the same epic at the same
//! time) each burned a duplicate PR because *some* signal was consulted and
//! *another* was not: an open PR, a `loom:building` label, a fresh
//! `loom:lease` comment, or a remote `feature/issue-N` branch. This
//! subcommand aggregates all four into one "may I claim issue N **right
//! now**?" probe, cheapest-first, short-circuiting on the first blocker, so
//! every lane — hand-claim, in-session sweep, spawn script — asks the same
//! four questions through the same code.
//!
//! # One code path per leg, not a second query
//!
//! - Leg 1 (open linked PR) is [`crate::worktree_ops::gh::probe_open_linked_pr`]
//!   — the same closes-graph ∪ timeline union `forge check-open-pr`, the
//!   registry dispatch guard, and orphan recovery use (#4123/#8551/#8940).
//! - Leg 2 (claim label) is the same `gh issue view --json labels` read the
//!   dispatch-side collision guard takes, classified by
//!   [`crate::sweep_registry::preflip_labels`]'s `CLAIM_LABELS` (#4085/#7873)
//!   — with `url` requested alongside `labels`, which costs no extra call and
//!   is what answers the target-kind question below (#9929).
//! - Leg 3 (fresh lease) reads the same `<!-- loom:lease … -->` comments
//!   [`crate::claim_reconciliation::forge::fetch_freshest_lease_updated_at`]
//!   reads, against the same `LOOM_LEASE_TTL_MINUTES` TTL (#6179/#6286), with
//!   the same trust filter (#9548) and the same yield exclusion the publish
//!   path applies (#5331/#6485). It re-walks the raw rows rather than calling
//!   that function because the `LEASE_ALREADY_HELD` token must name the
//!   holder's `<host> <sweep-id>` and skip already-yielded claimants —
//!   facts that function's `LeaseProbe` timestamp-only answer does not carry.
//! - Leg 4 (remote branch) is one `git ls-remote --heads origin
//!   feature/issue-N` — zero forge calls (#9447's `-install-merge` suffix
//!   improvisation happened precisely because nothing probed this).
//!
//! # Exit-code contract (the whole public surface)
//!
//! | Exit | Meaning | stdout | What the caller must do |
//! |---|---|---|---|
//! | `0` | BLOCKED — reason token: `OPEN_PR #X` / `TARGET_IS_PR #N` / `CLOSED` / `FROZEN` / `OPERATOR` / `TRACKER` / `BUILDING` / `LEASE_ALREADY_HELD <host> <sweep-id>` / `BRANCH_EXISTS feature/issue-N` / `MERGED_PR #X` / `TRIAGE` | the token | **Hard-abort the claim.** |
//! | [`EX_SAFE_TO_CLAIM`] (1) | verified safe to claim | empty | Claim. |
//! | [`EX_PROBE_FAILED`] (5) | no verdict — any leg's read failed, or the current directory could not be resolved | empty | **Fail closed.** Treat as blocked; check by hand. |
//!
//! `0` is the blocked state on purpose (mirroring `check-open-pr`'s
//! 0-is-captured convention): the *unsafe* state is the one a bare `if` fires
//! on. Every non-zero code other than exactly `1` means **the question was
//! not answered**, which a caller must treat as blocked — never as an
//! all-clear.
//!
//! An unresolvable cwd takes that same `5` (#15671). The four legs cannot
//! even start without a root to run against — a shell parked in a
//! since-reaped worktree is the usual way here — and [`handle`] turns the
//! failed read into the verdict itself instead of returning an `Err`, because
//! the caller's generic error exit is `1`, which in this verb is the
//! all-clear. See [`cwd_verdict`].
//!
//! `MERGED_PR #X` (#12615) is leg 1b, one REST read beside `OPEN_PR`: a PR
//! already **merged** from `feature/issue-N` whose body neither closes nor
//! partially references (`Part of` / `Contributes to`) the issue — the work
//! shipped but the issue stayed open (PR #12512 / issue #12509). Never
//! overridable by `--force-claim`; an unreadable answer exits
//! [`EX_PROBE_FAILED`]. A PR with a closing keyword is not a blocker: GitHub
//! closed the issue, so an open one was reopened on purpose. Re-promotion
//! exception (#13053): a PR that merged **before** the issue's newest
//! `loom:issue` labeling does not block — a Curator revision plus Champion
//! re-promotion states that scope remains, and `worktree.sh` already claims on
//! a fresh branch. An unreadable events answer exits [`EX_PROBE_FAILED`].
//!
//! Saturated feed (#17946): the events feed stops growing at about 310 events
//! per issue, so on an old, much-relabeled issue its newest `loom:issue`
//! labeling can predate a PR that a later re-promotion in fact cleared. There
//! the labeling is only a lower bound on the promotion time — raised by Loom's
//! own trusted `## Partial Increment Merged` record — and a candidate the
//! bound does not clear exits [`EX_PROBE_FAILED`] instead of `MERGED_PR`: the
//! "close the issue" remedy needs a promotion history known to be complete.
//! A prose partial declaration (`Partial increment toward #N`) counts as a
//! partial reference only from a trusted author.
//!
//! `TRIAGE` (#12713) is read off the same snapshot: the issue still carries
//! `loom:triage`, so Curator has not yet decided it (the landed-route
//! pre-filter parks a merged-PR issue there). A Builder claim on it is the
//! no-op loop of #12509. Overridable by `--force-claim`, like a claim label.
//!
//! `FROZEN` (#11743) is read off leg 2's label snapshot: the issue carries
//! `loom:frozen`, which only a human removes. Like `OPEN_PR` it is never
//! overridable.
//!
//! `OPERATOR` (#11861) is read off the same snapshot: the issue carries the
//! operator hold (`loom:operator`, or a retired name that folds into it). It
//! is a no-op for every role and only a human removes it, so like `FROZEN` it
//! is never overridable. `FROZEN` wins when both are present.
//!
//! `TRACKER` (#10886, #16137) is read off the same snapshot: the issue body
//! carries `<!-- loom:tracker -->` alone on a line, outside a code fence — a
//! living tracker or governance hub, never a Builder deliverable (#13244
//! taught the step classifier that; this leg closes the hand-claim and
//! finding-work paths, which both gate here). The body rides beside `labels`
//! on the one read leg 2 already makes, and is matched by the classifier's
//! own [`crate::step_dispatch::gather::has_tracker_marker`], so a quoted,
//! inline or fenced mention does not count. A response with no readable
//! `body` is an incomplete answer (`LabelLeg::Unknown`), never evidence
//! that the marker is absent. Like `FROZEN` it is never overridable, and
//! `FROZEN`/`OPERATOR` win when both are present.
//!
//! `CLOSED` (#11863) comes off the same read (`state` rides beside `labels`
//! and `url`, zero extra calls): a closed issue has no work left to claim,
//! and a targeted `/loom:builder <N>` on one would build a PR whose
//! `Closes #N` closes nothing. Never overridable, so `worktree.sh`'s
//! `--force-claim` create path refuses it too.
//!
//! `--force-claim` overrides legs 2–4 ONLY. It must **never** override the
//! `OPEN_PR` leg: an open linked PR is someone's *submitted work*, not a
//! claim race — and a leg-1 read failure under `--force-claim` still exits
//! [`EX_PROBE_FAILED`], because the one leg that cannot be overridden was
//! never verified. Overridden blockers (and overridden read failures) are
//! reported on stderr as warnings while the probe still answers "safe".
//!
//! # An owned claim is not a blocker (`LOOM_SWEEP_CLAIM_OWNED`)
//!
//! A dispatcher that pre-claims an issue (a daemon sweep or Builder step, an
//! attended sweep's `worker run`) flips `loom:building`, publishes the lease
//! and exports `LOOM_SWEEP_CLAIM_OWNED=<N>` into the session it spawns
//! (`targeted-role-invocation.md`). When that variable names the issue being
//! probed, the claim this probe finds is the invoker's own, so three blockers
//! pass with a stderr note instead of exiting `0`: `BUILDING`,
//! `LEASE_ALREADY_HELD` **when the lease's host is this host's published
//! lease host** (another host's fresh lease is a real cross-host race and
//! still blocks), and `BRANCH_EXISTS`. Nothing else is touched: `OPEN_PR`,
//! `MERGED_PR`, `TARGET_IS_PR`, `CLOSED`, `FROZEN`, `OPERATOR`, `TRACKER` and
//! `TRIAGE` refuse whoever claimed (`TRIAGE` is read ahead of the claim label
//! for an owned claim, so the label cannot hide it), and an unreadable leg
//! still fails closed. The exception used to live only in the Builder prompt's
//! prose, which a low-effort session did not apply and so refused its own
//! dispatcher's claim on every step; see [`OwnedClaim`].
//!
//! `TARGET_IS_PR` is the second never-overridable blocker (Issue #9929). It
//! is not a claim race at all but a **category error**: the target number is
//! a pull request, so there is no issue here to claim and `--force-claim`
//! cannot make one exist. It falls out of leg 2 for free — `gh issue view
//! <n> --json labels,url` serves a PR as happily as an issue (issues and PRs
//! share one number namespace and the `/issues/{n}` resource), and the `url`
//! it returns is the only thing in the whole claim walk that says which kind
//! the target actually is. Without this leg, every downstream step accepts a
//! PR number silently: `gh issue edit <pr> --add-label loom:building`
//! succeeds, and the issue lifecycle proceeds on something that can never
//! close. That matches the #9929 incident's signature — a pull request
//! carrying `loom:curating` → `loom:curated` — but the route by which it got
//! there is unconfirmed; this leg guards Builder-style `check-claim` callers,
//! and Curator is covered separately by its own kind probe in `curator.md`.
//!
//! # Cost
//!
//! GitHub: a constant ceiling — no leg walks the repository's pull or issue
//! history. Leg 1 reads the ETag-cached open-PR listing (a `304` on an
//! unchanged repo, at most 10 pages otherwise, with the GraphQL closes-graph
//! and REST timeline as the fallback); leg 1b is one server-side-filtered
//! REST read (`pulls?state=closed&head=<owner>:feature/issue-N`), plus one
//! events read when a merged candidate exists, plus one comments read when
//! that feed is saturated (#17946); legs 2 and 3 are one read each
//! (leg 3 paginates only over the target issue's own comments); leg 4 is one
//! `git ls-remote`. That is 4 forge reads + 1 `git ls-remote` on the all-clear
//! path with a warm listing — the 3-read budget #9453's design fixed, plus
//! leg 1b (#12615) — short-circuited on the first blocker.
//!
//! Gitea: no constant bound (#15162). No server-side filter narrows a listing
//! to what a leg needs, so a leg that needs the repository's PRs walks the
//! whole listing, `limit=50` per page to an empty page, and the cost scales
//! with repository size:
//!
//! - one `pulls?state=all` walk — one request per 50 PRs plus the empty page
//!   that ends the walk, more if the server caps `limit` — supplying both PR
//!   legs;
//! - one unpaged `issues/{N}/timeline` read, only when an unlinked merged PR
//!   from `feature/issue-N` exists (the re-promotion exception, #13053);
//! - one `collaborators/{login}/permission` read per distinct author outside
//!   the trust allowlist who needs a trust decision (a linked open PR from
//!   another repository, or a lease or lease-yield marker), cached for the
//!   invocation;
//! - one read each for legs 2 and 3 (`issues/{N}`, `issues/{N}/comments`) and
//!   the same single `git ls-remote` for leg 4 — these do not scale.
//!
//! The split-parent probe Builder gate 0 runs beside this one (`forge parent
//! split-state`) makes the same kind of walk over
//! `issues?state=all&type=issues`. A repository with tens of thousands of rows
//! costs hundreds of requests per walk, against a handful on GitHub. Accepted
//! for now: today's Gitea targets are the small #14850 qualification
//! repositories. Filtering stays out because a missed row would turn this
//! fail-closed probe into a false all-clear — Gitea's pulls listing has no
//! `head=` filter, and `issues?q=` is a keyword search whose completeness
//! depends on the server's indexer (read from the endpoint shapes, not
//! measured against a live Gitea 1.24).
//!
//! Both forges use the same label, lease, branch and verdict rules.

use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Utc};

use crate::comment_trust::{records::AUTHOR_JQ, TrustPolicy};
use crate::forge_cmd::{detect_forge, ForgeType};
use crate::sweep_registry::preflip_labels::claim_labels_in;
use crate::sweep_registry::{SweepRegistry, LEASE_MARKER_PREFIX};
use crate::worktree_ops::gh::{
    probe_merged_branch_pr, probe_open_linked_pr, MergedBranchPrProbe, OpenPrProbe,
};

/// Exit code for a **verified** "safe to claim" — the only all-clear.
/// Deliberately the same value `forge check-open-pr` uses for its verified
/// absence, so a caller migrating between the two keeps its `if` arms.
pub const EX_SAFE_TO_CLAIM: i32 = 1;

/// Exit code for "some leg's read could not be answered" — fail CLOSED.
/// Same value and meaning as `crate::forge_check_open_pr::EX_PROBE_FAILED`.
pub const EX_PROBE_FAILED: i32 = 5;

/// First-line prefix of a `loom:lease-yield` stand-down record (#6287) —
/// a claimant whose `(host, sweep)` posted one has already stood down, so
/// its still-"fresh" lease must not block leg 3 (#5331/#6485, mirroring
/// `sweep-lease-publish.sh`'s publish-side exclusion).
pub(crate) const YIELD_MARKER_PREFIX: &str = "<!-- loom:lease-yield host=";

/// Leg 2's reading: the issue's current label snapshot, classified by the
/// same `CLAIM_LABELS` predicate (`loom:building`/`loom:reviewing`/
/// `loom:treating`) the dispatch collision guard uses (#4085/#7873) — plus
/// the one answer only this leg's read can give: whether the target number
/// is an **issue at all** ([`Self::IsPullRequest`], #9929).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LabelLeg {
    /// The target number is a **pull request**, not an issue — the `url` the
    /// same read returns points at `/pull/<n>`. A category error, not a
    /// claim race: never overridable by `--force-claim` (#9929).
    IsPullRequest,
    /// The issue is closed (#11863): nothing left to claim. A category
    /// error like [`Self::IsPullRequest`], never overridable.
    Closed,
    /// A claim label (`loom:building`/`loom:reviewing`/`loom:treating`) is
    /// present — someone already took this issue. Carries the observed
    /// claim label(s) for the refusal text.
    Claimed(Vec<String>),
    /// Read succeeded and the issue carries `loom:frozen` (#11743): a human
    /// took it out of every lane. Never overridable.
    Frozen,
    /// Read succeeded and the issue carries the operator hold (#11861): a
    /// human must act, and no role does. Never overridable.
    OperatorHold,
    /// Read succeeded and the issue body carries the tracker marker
    /// (#10886): a living tracker, never Builder work. Never overridable.
    Tracker,
    /// Read succeeded and the issue carries `loom:triage` (#12713): Curator
    /// has not decided it yet, so no Builder may claim it.
    AwaitingCurator,
    /// Read succeeded; no claim label present.
    Clean,
    /// The label read failed (gh missing/failed/unparseable) — NOT evidence
    /// of a clean snapshot.
    Unknown,
}

/// Leg 3's reading: the freshest live (fresh, non-yielded, trusted) lease
/// record on the issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LeaseLeg {
    /// A fresh, non-yielded lease exists — a live worker holds this claim.
    Held { host: String, sweep_id: String },
    /// Read succeeded; no fresh non-yielded lease (absent, stale, or all
    /// yielded).
    NoneFresh,
    /// The comments read failed — NOT evidence of an absent lease (#7591's
    /// distinction, mirrored from `LeaseProbe::ReadFailed`).
    ReadFailed,
}

/// Leg 4's reading: does `feature/issue-N` exist on `origin`?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BranchLeg {
    /// `git ls-remote` answered and printed the ref.
    Exists,
    /// `git ls-remote` answered with no matching ref.
    Absent,
    /// The `git ls-remote` call itself failed (no network, no remote) — NOT
    /// a verified absence.
    ProbeFailed,
}

/// Environment variable a dispatcher exports into the session it spawns to
/// say "the claim on issue `<N>` is mine" (#3823, #11863).
pub(crate) const CLAIM_OWNED_ENV: &str = "LOOM_SWEEP_CLAIM_OWNED";

/// The invoker's own claim on the probed issue: `LOOM_SWEEP_CLAIM_OWNED`
/// names it. Carries what the lease leg needs to tell the invoker's lease
/// from a peer's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnedClaim {
    /// This host's id as lease comments publish it
    /// ([`crate::cli::pr_lease::published_host`]). `None` when it cannot be
    /// resolved, in which case no lease is recognised as the invoker's.
    pub(crate) lease_host: Option<String>,
}

impl OwnedClaim {
    /// `Some` only when `marker` (the raw `LOOM_SWEEP_CLAIM_OWNED` value) is
    /// exactly `issue`. A marker naming another issue, a blank one, or
    /// anything that is not a number owns nothing. Pure.
    #[must_use]
    pub(crate) fn from_marker(
        marker: Option<&str>,
        issue: u32,
        lease_host: Option<String>,
    ) -> Option<Self> {
        let named: u32 = marker?.trim().parse().ok()?;
        let lease_host = lease_host
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty() && h != crate::host_identity::UNKNOWN_HOST);
        (named == issue).then_some(Self { lease_host })
    }

    /// Read the marker and this host's published lease host from the process
    /// environment.
    fn from_env(issue: u32) -> Option<Self> {
        // Resolved only for an owned claim: the host chain can shell out.
        // The RAW identity decides usability — `published_host` hashes the
        // raw value, so an unresolved chain would turn into an ordinary
        // looking `host-<hex>` that every unresolved host publishes alike,
        // and `from_marker`'s filter could no longer catch it (#13998).
        Self::from_parts(
            std::env::var(CLAIM_OWNED_ENV).ok(),
            crate::host_identity::lease_host_identity(),
            issue,
        )
    }

    /// [`Self::from_env`] with the environment pre-resolved, so tests
    /// exercise this exact path instead of the live process env. A raw chain
    /// that ended at [`crate::host_identity::UNKNOWN_HOST`] yields
    /// `lease_host: None` under either publishing mode, because nothing is
    /// derived from an unusable raw value — two hosts that both fail to
    /// resolve publish the same id, and neither could tell its own lease
    /// from a peer's (#13998).
    fn from_parts(marker: Option<String>, raw_host: String, issue: u32) -> Option<Self> {
        let mut owned = Self::from_marker(marker.as_deref(), issue, None)?;
        // Derived from `raw_host` itself, never re-resolved: the gate and the
        // published id must be one resolution (#14069).
        owned.lease_host = (raw_host != crate::host_identity::UNKNOWN_HOST)
            .then(|| crate::cli::pr_lease::published_host_from_raw(&raw_host));
        Some(owned)
    }

    /// The claim of an ATTENDED Builder that has just written its own claim
    /// label (`--attended-claim`, #14376). Same admission as a dispatcher's
    /// marker for the label leg, but it recognises NO lease: the caller has not
    /// published one yet (and its own `LOOM_SWEEP_ID` lease is already filtered
    /// out of the reading), so any fresh lease, same host or not, belongs to a
    /// peer and blocks before a worktree is allocated. The label carries no
    /// owner, so this only stops the caller's own label from refusing it:
    /// ownership is then established by `lease ensure --require-ownership`.
    pub(crate) fn attended(issue: u32, _raw_host: String) -> Option<Self> {
        Self::from_marker(Some(&issue.to_string()), issue, None)
    }

    /// Is a fresh lease published from `host` this invoker's host's own?
    fn holds_lease_from(&self, host: &str) -> bool {
        self.lease_host.as_deref() == Some(host)
    }
}

/// Does `owned` let the walk continue past this label reading? Only a claim
/// label is the invoker's to pass.
fn owned_passes_labels(owned: Option<&OwnedClaim>, labels: Option<&LabelLeg>) -> bool {
    owned.is_some() && matches!(labels, Some(LabelLeg::Claimed(_)))
}

/// Does `owned` let the walk continue past this lease reading? Only a lease
/// published from this host.
fn owned_passes_lease(owned: Option<&OwnedClaim>, lease: Option<&LeaseLeg>) -> bool {
    match (owned, lease) {
        (Some(owned), Some(LeaseLeg::Held { host, .. })) => owned.holds_lease_from(host),
        _ => false,
    }
}

/// The four legs' evidence. Legs are collected cheapest-first and only up to
/// the first leg that ends the walk (a blocker, or an unreadable leg when
/// `--force-claim` was not passed), so `None` means "not consulted" —
/// [`decide`] never reads past the leg that already decided the verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClaimEvidence {
    pub(crate) open_pr: OpenPrProbe,
    /// `None` = not consulted (an open PR already decided the walk).
    pub(crate) merged_pr: Option<MergedBranchPrProbe>,
    pub(crate) labels: Option<LabelLeg>,
    pub(crate) lease: Option<LeaseLeg>,
    pub(crate) branch: Option<BranchLeg>,
}

/// What the CLI prints and exits with for one probe verdict. Split out from
/// [`handle`] so the contract is unit-testable without a live `gh` — the
/// same seam `crate::forge_check_open_pr::Verdict` provides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// Process exit status.
    pub code: i32,
    /// Machine-readable stdout (the reason token, or empty).
    pub stdout: String,
    /// Human-readable explanation, always non-empty.
    pub stderr: String,
}

/// A blocked verdict's helper: exit `0`, the reason token on stdout, the
/// human explanation on stderr.
fn blocked(issue: u32, token: &str, detail: String) -> Verdict {
    Verdict {
        code: 0,
        stdout: token.to_string(),
        stderr: format!("issue #{issue} is NOT safe to claim: {detail} Hard-abort the claim."),
    }
}

/// A fail-closed verdict's helper: exit [`EX_PROBE_FAILED`], nothing on
/// stdout. The wording must never read as an absence — the failure mode this
/// command exists to prevent is exactly an agent concluding "nothing in
/// flight" from a question that was never answered.
fn unanswered(issue: u32, detail: &str) -> Verdict {
    Verdict {
        code: EX_PROBE_FAILED,
        stdout: String::new(),
        stderr: format!(
            "could not answer the claim question for issue #{issue}: {detail}. This is NOT \
             an all-clear — fail closed and treat the issue as possibly already claimed; \
             check it by hand."
        ),
    }
}

/// Resolve the cwd into the root the legs run against, or turn an
/// unresolvable cwd into the no-verdict [`Verdict`] — exit
/// [`EX_PROBE_FAILED`], empty stdout.
///
/// The failure must not travel as an `Err`: [`handle`]'s caller lets a
/// returned `Err` reach `main`, whose generic error exit is `1` — in this
/// verb [`EX_SAFE_TO_CLAIM`], the *verified* "Claim." answer, reported with
/// nothing probed. Split out of [`handle`], like [`decide_for`], so the mapping
/// is unit-testable without `std::process::exit`.
pub(crate) fn cwd_verdict(issue: u32, cwd: std::io::Result<PathBuf>) -> Result<PathBuf, Verdict> {
    cwd.map_err(|err| {
        unanswered(
            issue,
            &format!(
                "the current directory could not be resolved ({err}); run it from inside the \
                 repository whose issue you are about to claim"
            ),
        )
    })
}

/// Render the aggregated verdict. Pure: every forge read stays in the leg
/// readers below, and the walk order (open PR → label → lease → branch,
/// first blocker wins) is the order the design fixes.
///
/// `--force-claim` overrides legs 2–4 only: their blockers and read
/// failures become stderr warnings and the walk continues, but the `OPEN_PR`
/// leg blocks unconditionally, and an unreadable leg 1 fails closed even
/// when forced (the never-overridable leg was never verified).
///
/// This is the verdict for an invoker that owns no claim; [`handle`] calls
/// [`decide_for`], and the tests pin the unowned contract through this.
#[cfg(test)]
#[must_use]
pub(crate) fn decide(issue: u32, evidence: &ClaimEvidence, force_claim: bool) -> Verdict {
    decide_for(issue, evidence, force_claim, None)
}

/// [`decide`] for an invoker that may hold the claim itself. With `owned`
/// set, a claim label, a fresh lease from this host and an existing remote
/// branch are the invoker's own and pass with a stderr note; every other
/// blocker and every unreadable leg is decided exactly as without it.
#[must_use]
pub(crate) fn decide_for(
    issue: u32,
    evidence: &ClaimEvidence,
    force_claim: bool,
    owned: Option<&OwnedClaim>,
) -> Verdict {
    // Leg 1 — open linked PR. Never overridable (#9453: an open PR is
    // someone's submitted work, not a claim race).
    match evidence.open_pr {
        OpenPrProbe::Open(pr) => {
            return blocked(
                issue,
                &format!("OPEN_PR #{pr}"),
                format!(
                    "an open linked PR (#{pr}) already exists — the work is already in \
                     flight (#4123), and --force-claim never overrides this leg."
                ),
            );
        }
        OpenPrProbe::ProbeFailed => {
            return unanswered(
                issue,
                "the open-linked-PR leg could not read the forge — and --force-claim \
                 cannot override a leg it is forbidden to override",
            );
        }
        OpenPrProbe::NoneOpen => {}
    }

    // Leg 1b — merged `feature/issue-N` PR that never closed the issue
    // (#12615). Finished work, not a claim race: never overridable, and an
    // unreadable answer fails closed like leg 1.
    match evidence.merged_pr {
        Some(MergedBranchPrProbe::Merged(pr)) => {
            return blocked(
                issue,
                &format!("MERGED_PR #{pr}"),
                format!(
                    "PR #{pr} already merged from feature/issue-{issue} without closing or \
                     partially referencing the issue — the work shipped (#12615), and \
                     --force-claim never overrides this leg. Close the issue instead."
                ),
            );
        }
        Some(MergedBranchPrProbe::ProbeFailed) => {
            return unanswered(
                issue,
                "the merged-branch-PR leg could not read the forge — and --force-claim \
                 cannot override a leg it is forbidden to override",
            );
        }
        Some(MergedBranchPrProbe::NoneMerged) | None => {}
    }

    // Legs 2–4 — overridable by --force-claim, each blocker/unreadable leg
    // recorded as a warning when overridden so the caller sees exactly what
    // it forced past.
    let mut forced_past: Vec<String> = Vec::new();
    // Blockers passed because the claim is the invoker's own (`owned`).
    let mut owned_past: Vec<String> = Vec::new();
    let mut stop: Option<Verdict> = None;
    let overridable = |detail: String, token: Option<&str>, forced_past: &mut Vec<String>| {
        if force_claim {
            forced_past.push(match token {
                Some(t) => t.to_string(),
                None => detail.clone(),
            });
            None
        } else if let Some(token) = token {
            Some(blocked(issue, token, detail))
        } else {
            Some(unanswered(issue, &detail))
        }
    };

    if stop.is_none() {
        if let Some(labels) = &evidence.labels {
            match labels {
                // Never overridable (#9929): a PR number is not a claimable
                // issue under any flag. Returned directly rather than through
                // `overridable`, which is reserved for legs --force-claim may
                // buy past.
                LabelLeg::IsPullRequest => {
                    return blocked(
                        issue,
                        &format!("TARGET_IS_PR #{issue}"),
                        "that number is a pull request, not an issue — issues and PRs share one \
                         number namespace, so `gh issue view`/`gh issue edit` accept it \
                         silently and the issue lifecycle would proceed on something that \
                         can never close (#9929). --force-claim never overrides this leg: \
                         there is no issue here to claim."
                            .to_string(),
                    );
                }
                LabelLeg::Closed => {
                    return blocked(
                        issue,
                        "CLOSED",
                        "the issue is closed (#11863): there is no work left to claim, and \
                         --force-claim never overrides this leg."
                            .to_string(),
                    );
                }
                LabelLeg::Frozen => {
                    return blocked(
                        issue,
                        "FROZEN",
                        "the issue is `loom:frozen` (#11743): not now, don't touch. Only a \
                         human removes the label, and --force-claim never overrides it."
                            .to_string(),
                    );
                }
                LabelLeg::OperatorHold => {
                    return blocked(
                        issue,
                        "OPERATOR",
                        "the issue carries `loom:operator` (#11861): a human must act or decide, \
                         and no role acts on it. Only a human removes the label, and \
                         --force-claim never overrides it."
                            .to_string(),
                    );
                }
                LabelLeg::Tracker => {
                    return blocked(
                        issue,
                        "TRACKER",
                        "the issue body carries `<!-- loom:tracker -->` alone on a line (#10886): \
                         a living tracker or governance hub, never a Builder deliverable. \
                         --force-claim never overrides it."
                            .to_string(),
                    );
                }
                LabelLeg::AwaitingCurator => {
                    stop = overridable(
                        "the issue carries `loom:triage` (#12713): Curator has not decided it \
                         yet (e.g. a merged `Part of` PR routed it back), so a Builder claim \
                         would be a no-op build"
                            .to_string(),
                        Some("TRIAGE"),
                        &mut forced_past,
                    );
                }
                LabelLeg::Claimed(claims) if owned.is_some() => {
                    owned_past.push(format!("BUILDING [{}]", claims.join(", ")));
                }
                LabelLeg::Claimed(claims) => {
                    stop = overridable(
                        format!(
                            "claim label(s) [{}] already on the issue — another agent took it \
                             (the same labels the dispatch collision guard refuses on)",
                            claims.join(", ")
                        ),
                        Some("BUILDING"),
                        &mut forced_past,
                    );
                }
                LabelLeg::Unknown => {
                    stop = overridable(
                        "the label read failed or was unparseable".to_string(),
                        None,
                        &mut forced_past,
                    );
                }
                LabelLeg::Clean => {}
            }
        }
    }

    if stop.is_none() {
        if let Some(lease) = &evidence.lease {
            match lease {
                LeaseLeg::Held { host, sweep_id }
                    if owned.is_some_and(|o| o.holds_lease_from(host)) =>
                {
                    owned_past.push(format!("LEASE_ALREADY_HELD {host} {sweep_id}"));
                }
                LeaseLeg::Held { host, sweep_id } => {
                    stop = overridable(
                        format!(
                            "a fresh lease record from host={host} sweep={sweep_id} is being \
                             renewed within the TTL — a live worker holds this claim \
                             (#6179/#6286)"
                        ),
                        Some(&format!("LEASE_ALREADY_HELD {host} {sweep_id}")),
                        &mut forced_past,
                    );
                }
                LeaseLeg::ReadFailed => {
                    stop = overridable(
                        "the lease-comment read failed (gh missing, failed, or unparseable) — \
                         unverifiable is not absent (#7591)"
                            .to_string(),
                        None,
                        &mut forced_past,
                    );
                }
                LeaseLeg::NoneFresh => {}
            }
        }
    }

    if stop.is_none() {
        if let Some(branch) = evidence.branch {
            match branch {
                BranchLeg::Exists if owned.is_some() => {
                    owned_past.push(format!("BRANCH_EXISTS feature/issue-{issue}"));
                }
                BranchLeg::Exists => {
                    let branch_name = format!("feature/issue-{issue}");
                    stop = overridable(
                        format!(
                            "the remote branch {branch_name} already exists on origin — a \
                             prior or racing claimant pushed it; never create a suffix branch \
                             past it (#9447)"
                        ),
                        Some(&format!("BRANCH_EXISTS {branch_name}")),
                        &mut forced_past,
                    );
                }
                BranchLeg::ProbeFailed => {
                    stop = overridable(
                        "git ls-remote could not answer whether the remote branch exists \
                         (network, credentials, or no origin remote)"
                            .to_string(),
                        None,
                        &mut forced_past,
                    );
                }
                BranchLeg::Absent => {}
            }
        }
    }

    if let Some(v) = stop {
        return v;
    }

    let mut stderr = if forced_past.is_empty() {
        String::new()
    } else {
        format!("--force-claim overriding: {}; ", forced_past.join("; "))
    };
    if owned_past.is_empty() {
        stderr.push_str(&format!(
            "issue #{issue} is safe to claim: no open linked PR, no claim label, no fresh lease, \
             and no remote feature/issue-{issue} branch."
        ));
    } else {
        stderr.push_str(&format!(
            "issue #{issue} is safe to claim: {CLAIM_OWNED_ENV}={issue} says the claim is owned \
             by your invoker, so these are its own and not a peer's: {}. Proceed; do not refuse.",
            owned_past.join("; ")
        ));
    }
    Verdict {
        code: EX_SAFE_TO_CLAIM,
        stdout: String::new(),
        stderr,
    }
}

/// Does a forge item URL name a **pull request** rather than an issue (#9929)?
///
/// Matches GitHub web (`…/owner/repo/pull/306`), GitHub REST
/// (`…/repos/owner/repo/pulls/306`) and Gitea (`…/owner/repo/pulls/306`), by
/// requiring the *path segment immediately before the number* to be
/// `pull`/`pulls` — not a bare substring search, which would misread a
/// repository literally named `pull` (`…/me/pull/issues/5`) as a PR.
#[must_use]
pub(crate) fn url_is_pull_request(url: &str) -> bool {
    let path = url.split_once("://").map_or(url, |(_, rest)| rest);
    let mut segments = path.split('/').filter(|s| !s.is_empty()).rev();
    let Some(number) = segments.next() else {
        return false;
    };
    if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    matches!(segments.next(), Some("pull" | "pulls"))
}

// ---------------------------------------------------------------------------
// Leg readers (all I/O; every decision above them is pure)
// ---------------------------------------------------------------------------

/// Leg 2: read the issue's current labels and classify them by the same
/// [`CLAIM_LABELS`] predicate the dispatch collision guard uses
/// (`SweepRegistry::classify_preflip_labels` — same `gh issue view --json
/// labels` call, same fail-closed `Unknown` on any unreadable answer).
///
/// Also answers leg 2's second question (#9929): `url` is requested alongside
/// `labels` — one field on the read that was already being made, zero extra
/// forge calls — and a `/pull/` path means the target is a pull request, not
/// an issue ([`LabelLeg::IsPullRequest`]). `gh issue view` serves a PR number
/// without complaint, so this is the only point in the claim walk where the
/// target's *kind* is observable at all.
///
/// The body rides on the same read for the third question (#10886): a body
/// carrying the tracker marker is [`LabelLeg::Tracker`]. An absent or
/// non-string `body` is an incomplete answer ([`LabelLeg::Unknown`]), never
/// evidence that the marker is absent.
///
/// The unowned read; [`handle`] calls [`read_claim_labels_for`].
#[cfg(test)]
pub(crate) fn read_claim_labels(gh_bin: &Path, root: &Path, issue: u32) -> LabelLeg {
    read_claim_labels_for(gh_bin, root, issue, false)
}

/// [`read_claim_labels`] for an invoker that may hold the claim itself.
/// `claim_owned` reads `loom:triage` ahead of the claim labels: an owned
/// claim passes `BUILDING`, and `TRIAGE` must still refuse whoever claimed.
pub(crate) fn read_claim_labels_for(
    gh_bin: &Path,
    root: &Path,
    issue: u32,
    claim_owned: bool,
) -> LabelLeg {
    // #10089: counted via the facade (`claim.labels`); it supplies the #5401
    // cross-owner GH_CONFIG_DIR from `root`. `gh issue view` takes --repo
    // (unlike `gh api`, #8263).
    // #12555: a reader or the gateway answers, never the writer (#12394).
    // The labels a claim check gates on are a peer's as often as the
    // caller's own, and the writer reads a peer's write no fresher.
    let inv = crate::claim_reconciliation::gh_call::read("claim.labels", gh_bin, root)
        .args([
            "issue",
            "view",
            &issue.to_string(),
            "--json",
            "labels,state,url,body",
        ])
        .args(crate::claim_reconciliation::gh_call::loom_repo_flag());
    let out = match crate::claim_reconciliation::gh_call::graphql_output(inv) {
        Ok(Some(out)) if out.status.success() => out,
        Ok(None) => {
            return read_claim_labels_rest(gh_bin, root, issue, claim_owned)
                .unwrap_or(LabelLeg::Unknown);
        }
        _ => return LabelLeg::Unknown,
    };
    // `gh issue view --json labels,state,url,body` emits
    // `{"labels":[{"name":"..."},…],"state":"OPEN","url":"https://…/issues/42","body":"…"}`.
    let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return LabelLeg::Unknown;
    };
    // Kind before claim state (#9929): on a PR, the label snapshot is a true
    // read of the wrong object, so there is nothing to classify.
    if let Some(url) = parsed.get("url").and_then(|u| u.as_str()) {
        if url_is_pull_request(url) {
            return LabelLeg::IsPullRequest;
        }
    }
    // Closed before labels (#11863): a closed issue is not claimable whatever
    // it is labelled. An absent `state` (a stub) is not evidence of closed.
    if parsed.get("state").and_then(|v| v.as_str()) == Some("CLOSED") {
        return LabelLeg::Closed;
    }
    // An absent/non-string `url` is NOT evidence of a PR, and does not make
    // the *label* question unanswerable either — `gh` always returns a
    // requested field, so this only arises against a stub, where the
    // pre-#9929 label-only behavior is the right fallback.
    let Some(arr) = parsed.get("labels").and_then(|l| l.as_array()) else {
        return LabelLeg::Unknown;
    };
    let labels: Vec<String> = arr
        .iter()
        .filter_map(|l| l.get("name").and_then(|n| n.as_str()).map(String::from))
        .collect();
    let Some(body) = readable_body(&parsed) else {
        return LabelLeg::Unknown;
    };
    classify_claim_labels_with_body(&labels, claim_owned, body)
}

/// The `body` field of an issue snapshot as the tracker leg reads it
/// (#10886): a string is the body, `null` is an empty one, and anything else
/// — the field absent, or not a string — is `None`: an incomplete answer,
/// not evidence that no marker is there.
fn readable_body(snapshot: &serde_json::Value) -> Option<Option<&str>> {
    match snapshot.get("body") {
        Some(serde_json::Value::String(body)) => Some(Some(body.as_str())),
        Some(serde_json::Value::Null) => Some(None),
        _ => None,
    }
}

fn read_claim_labels_rest(
    gh_bin: &Path,
    root: &Path,
    issue: u32,
    claim_owned: bool,
) -> Option<LabelLeg> {
    use crate::claim_reconciliation::gh_call;
    // The facade applies LOOM_REPO as GH_REPO for the REST placeholders,
    // just as the GraphQL call above applies it through --repo.
    let path = format!("repos/{{owner}}/{{repo}}/issues/{issue}");
    let read = gh_call::read("claim.labels_rest", gh_bin, root).args(["api", &path]);
    let json: serde_json::Value = serde_json::from_slice(&gh_call::ok_stdout(read)?).ok()?;
    if json.get("number")?.as_u64()? != u64::from(issue) {
        return None;
    }
    let pull_request = json.get("pull_request");
    if let Some(pr) = pull_request {
        if pr.is_object() {
            return Some(LabelLeg::IsPullRequest);
        }
        return None;
    }
    match json.get("state")?.as_str()? {
        "closed" => return Some(LabelLeg::Closed),
        "open" => {}
        _ => return None,
    }
    let labels: Vec<String> = json
        .get("labels")?
        .as_array()?
        .iter()
        .map(|label| {
            let name = label.get("name")?.as_str()?;
            (!name.is_empty()).then(|| name.to_owned())
        })
        .collect::<Option<_>>()?;
    let body = readable_body(&json)?;
    Some(classify_claim_labels_with_body(&labels, claim_owned, body))
}

pub(crate) fn classify_claim_labels(labels: &[String], claim_owned: bool) -> LabelLeg {
    if crate::work_finder::is_frozen(labels) {
        return LabelLeg::Frozen;
    }
    if crate::work_finder::is_operator_hold(labels) {
        return LabelLeg::OperatorHold;
    }
    let claims = claim_labels_in(labels);
    let triage = labels
        .iter()
        .any(|l| l == crate::intake_reconcile::TRIAGE_LABEL);
    if triage && claim_owned {
        LabelLeg::AwaitingCurator
    } else if !claims.is_empty() {
        LabelLeg::Claimed(claims)
    } else if triage {
        LabelLeg::AwaitingCurator
    } else {
        LabelLeg::Clean
    }
}

/// [`classify_claim_labels`] with the one question only the body can answer
/// (#10886): a body carrying the tracker marker — alone on a line, outside a
/// code fence, by the step classifier's own matcher, #13244 — is
/// [`LabelLeg::Tracker`], ahead of any claim label so an owned claim cannot
/// hide it. A label that refuses harder (`Frozen`, `OperatorHold`) still wins.
pub(crate) fn classify_claim_labels_with_body(
    labels: &[String],
    claim_owned: bool,
    body: Option<&str>,
) -> LabelLeg {
    let leg = classify_claim_labels(labels, claim_owned);
    match leg {
        LabelLeg::Frozen | LabelLeg::OperatorHold => leg,
        _ if crate::step_dispatch::gather::has_tracker_marker(body) => LabelLeg::Tracker,
        _ => leg,
    }
}

/// One lease or lease-yield comment row as read off the forge (NDJSON).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRow {
    pub updated_at: DateTime<Utc>,
    pub body: String,
}

impl LeaseRow {
    /// The row of one comment object that carries `updated_at` and `body`;
    /// `None` when either is missing or malformed — the row [`parse_lease_rows`]
    /// drops rather than failing the batch.
    #[must_use]
    pub(crate) fn from_json(v: &serde_json::Value) -> Option<Self> {
        let updated_at = DateTime::parse_from_rfc3339(v.get("updated_at")?.as_str()?)
            .ok()?
            .with_timezone(&Utc);
        let body = v.get("body")?.as_str()?.to_string();
        Some(Self { updated_at, body })
    }
}

/// Parse the `gh api --paginate --jq` NDJSON of leg 3's read (one
/// `{updated_at, body}` object per line — never a `[...]` array, which
/// `--paginate` would corrupt, #4637). Malformed lines are dropped rather
/// than failing the batch, mirroring `SweepRegistry::parse_lease_comments_json`.
#[must_use]
pub fn parse_lease_rows(ndjson: &str) -> Vec<LeaseRow> {
    ndjson
        .lines()
        .filter_map(|line| LeaseRow::from_json(&serde_json::from_str(line.trim()).ok()?))
        .collect()
}

/// Whether a comment body is a lease or lease-yield record: the marker
/// pre-filter of [`issue_lease_comments_jq`], in Rust, for a reader that pages
/// the unfiltered listing instead of projecting it through `--jq`
/// (`cli::lease_co_occupancy::read_rows`, #17520).
#[must_use]
pub(crate) fn is_lease_record(body: &str) -> bool {
    body.starts_with(LEASE_MARKER_PREFIX) || body.starts_with(YIELD_MARKER_PREFIX)
}

/// `(host, sweep)` from a yield record's first line:
/// `<!-- loom:lease-yield host=H sweep=S earliest_host=EH earliest_sweep=ES -->`.
/// Same shape as the publish/fence scripts' parser, and shared with
/// `cli/lease_co_occupancy` (#14580) — only the first line is inspected, and
/// never the free-form prose after the closing `-->` (`lease-record.md`).
pub(crate) fn parse_yield_marker_line(body: &str) -> Option<(String, String)> {
    let rest = body.lines().next()?.strip_prefix(YIELD_MARKER_PREFIX)?;
    let (host, rest) = rest.split_once(" sweep=")?;
    let sweep = rest.split_whitespace().next()?;
    if host.is_empty() || sweep.is_empty() || sweep == "-->" {
        return None;
    }
    Some((host.to_string(), sweep.to_string()))
}

/// The freshest live lease among `rows`: within `ttl_minutes` of `now`
/// ([`crate::claim_reconciliation::lease_is_fresh`]'s TTL semantics —
/// `LOOM_LEASE_TTL_MINUTES`, default 15), trusted (the caller already
/// filtered), and not excluded by a matching `loom:lease-yield` (#5331/
/// #6485: a yielded claimant already stood down) and not published by the
/// caller's own sweep (`own_sweep`, #11635: the sweep pre-flight publishes the
/// lease before its Builder runs this guard, so it is not a peer's claim).
/// Pure.
#[must_use]
pub(crate) fn freshest_live_lease(
    rows: &[LeaseRow],
    now: DateTime<Utc>,
    ttl_minutes: f64,
    own_sweep: Option<&str>,
) -> Option<(String, String)> {
    live_leases_by_freshness(rows, now, ttl_minutes)
        .into_iter()
        .find(|(_, sweep)| own_sweep != Some(sweep.as_str()))
}

/// Every distinct live `(host, sweep)` among `rows`, freshest first: the
/// same freshness and yield rules as [`freshest_live_lease`], for a reader
/// that has to set its own claimant aside before asking whether anyone else
/// holds one (the Doctor's activity guard, #12105). Pure.
#[must_use]
pub fn live_leases_by_freshness(
    rows: &[LeaseRow],
    now: DateTime<Utc>,
    ttl_minutes: f64,
) -> Vec<(String, String)> {
    let yielded: std::collections::BTreeSet<(String, String)> = rows
        .iter()
        .filter_map(|r| parse_yield_marker_line(&r.body))
        .collect();
    let mut live: Vec<(DateTime<Utc>, (String, String))> = rows
        .iter()
        .filter(|r| crate::claim_reconciliation::lease_is_fresh(r.updated_at, now, ttl_minutes))
        .filter_map(|r| {
            SweepRegistry::parse_lease_marker_line(&r.body).map(|pair| (r.updated_at, pair))
        })
        .filter(|(_, pair)| !yielded.contains(pair))
        .collect();
    // Ascending then reversed, so among equal stamps the later row comes
    // first: exactly the one `max_by_key` picked before this was shared.
    live.sort_by_key(|(updated_at, _)| *updated_at);
    live.reverse();
    let mut seen = std::collections::BTreeSet::new();
    live.into_iter()
        .map(|(_, pair)| pair)
        .filter(|pair| seen.insert(pair.clone()))
        .collect()
}

/// Minimum lookback (`48h`) for bounded `?since=<RFC3339>&per_page=100`
/// lease-comment listings: covers `LEASE_ORDER_LOOKBACK_SECS` (90s),
/// `FIRST_RENEWAL_WINDOW_SECS` (360s), `resolve_lease_ttl_minutes()`
/// (default 15m; expanded to `4 * ttl` when configured larger), and
/// multi-hour step timeouts while avoiding 40+-page `per_page=30` walks
/// across months-old threads.
pub const MIN_LEASE_COMMENTS_LOOKBACK_SECS: i64 = 48 * 3600;

/// Query string (`?since=<YYYY-MM-DDTHH:MM:SSZ>&per_page=100`, matching
/// `cli::lease_cli`'s endpoint shape) for bounded REST issue-comment
/// lease/yield reads. GitHub filters `/issues/{n}/comments?since=` on
/// `updated_at >= since`, retaining every live or recently-yielded lease.
#[must_use]
pub fn lease_comments_query_suffix(now: DateTime<Utc>, ttl_minutes: f64) -> String {
    #[allow(clippy::cast_possible_truncation)]
    let ttl_secs = (ttl_minutes * 60.0).clamp(0.0, 365.0 * 24.0 * 3600.0) as i64;
    let lookback_secs = ttl_secs
        .saturating_mul(4)
        .max(MIN_LEASE_COMMENTS_LOOKBACK_SECS);
    let since = (now - chrono::Duration::seconds(lookback_secs))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    format!("?since={since}&per_page=100")
}

/// The `gh api --paginate --jq` filter for an issue's lease and lease-yield
/// comments, author attached for the trust filter: the one read leg 3 makes,
/// shared with the Doctor's activity guard (#12105). A reader that walks the
/// unfiltered pages applies [`is_lease_record`] to the same bodies instead.
#[must_use]
pub fn issue_lease_comments_jq() -> String {
    format!(
        r#".[] | select(.body != null and ((.body | startswith("{LEASE_MARKER_PREFIX}")) or (.body | startswith("{YIELD_MARKER_PREFIX}")))) | {{id: .id, updated_at: .updated_at, body: .body, {AUTHOR_JQ}}}"#
    )
}

/// Leg 3: read the issue's lease and lease-yield comments (one round trip,
/// both marker shapes — the same combined read `sweep-lease-publish.sh`
/// makes), keep only trusted authors' rows (#9548/#9631), and report the
/// freshest live lease. TTL comes from
/// [`crate::claim_reconciliation::resolve_lease_ttl_minutes`] at the caller.
pub(crate) fn read_freshest_live_lease(
    gh_bin: &Path,
    root: &Path,
    issue: u32,
    now: DateTime<Utc>,
    ttl_minutes: f64,
) -> LeaseLeg {
    read_freshest_live_lease_for(gh_bin, root, issue, now, ttl_minutes, true)
}

fn read_freshest_live_lease_for(
    gh_bin: &Path,
    root: &Path,
    issue: u32,
    now: DateTime<Utc>,
    ttl_minutes: f64,
    allow_own_sweep: bool,
) -> LeaseLeg {
    // #10089: counted via the facade (`claim.lease_comments`); it applies the
    // #5401 GH_CONFIG_DIR and the #8263 `LOOM_REPO` -> GH_REPO env contract.
    let jq = issue_lease_comments_jq();
    // #12555: a reader or the gateway answers, never the writer (#12394).
    // A lagging read can only miss a lease: the caller's own (it is about to
    // claim anyway) or a peer's (which the writer reads no fresher).
    let query = lease_comments_query_suffix(now, ttl_minutes);
    let inv = crate::claim_reconciliation::gh_call::read("claim.lease_comments", gh_bin, root)
        .args([
            "api",
            &format!("repos/{{owner}}/{{repo}}/issues/{issue}/comments{query}"),
            "--paginate",
            "--jq",
            &jq,
        ]);
    let Ok(out) = crate::claim_reconciliation::gh_call::output(inv) else {
        return LeaseLeg::ReadFailed;
    };
    if !out.status.success() {
        return LeaseLeg::ReadFailed;
    }
    // #9548/#9631: an untrusted (or unattributed) row is prose — it can
    // neither block a claim here nor excuse a peer's live lease.
    let policy = TrustPolicy::for_root(root);
    let rows = parse_lease_rows(&String::from_utf8_lossy(&policy.trusted_ndjson(&out.stdout)));
    lease_leg(&rows, now, ttl_minutes, allow_own_sweep)
}

pub(crate) fn lease_leg(
    rows: &[LeaseRow],
    now: DateTime<Utc>,
    ttl_minutes: f64,
    allow_own_sweep: bool,
) -> LeaseLeg {
    let own_sweep = std::env::var("LOOM_SWEEP_ID")
        .ok()
        .filter(|s| allow_own_sweep && !s.is_empty());
    match freshest_live_lease(rows, now, ttl_minutes, own_sweep.as_deref()) {
        Some((host, sweep_id)) => LeaseLeg::Held { host, sweep_id },
        None => LeaseLeg::NoneFresh,
    }
}

/// Classify one `git ls-remote --heads origin feature/issue-N` result. Pure.
#[must_use]
pub(crate) fn classify_ls_remote(success: bool, stdout: &str) -> BranchLeg {
    if !success {
        return BranchLeg::ProbeFailed;
    }
    if stdout.trim().is_empty() {
        BranchLeg::Absent
    } else {
        BranchLeg::Exists
    }
}

/// Leg 4: does `feature/issue-N` exist on `origin`? Zero forge calls (git
/// wire protocol). An empty answer is a verified absence; a failed call is
/// [`BranchLeg::ProbeFailed`], never an absence.
pub(crate) fn remote_branch_leg(git_bin: &Path, root: &Path, issue: u32) -> BranchLeg {
    let mut cmd = std::process::Command::new(git_bin);
    cmd.arg("ls-remote")
        .arg("--heads")
        .arg("origin")
        .arg(format!("feature/issue-{issue}"))
        .current_dir(root);
    match crate::proc_exec::output(&mut cmd) {
        Ok(out) => classify_ls_remote(out.status.success(), &String::from_utf8_lossy(&out.stdout)),
        Err(_) => BranchLeg::ProbeFailed,
    }
}

/// Handle `loom-daemon forge check-claim <issue>`. Never returns: every
/// outcome, an unresolvable cwd included, exits the process with a code from
/// the contract table. Nothing here returns `Err`, because the caller's
/// generic error exit is `1` — in this verb [`EX_SAFE_TO_CLAIM`], the
/// verified "Claim." answer.
///
/// Resolution is cwd-scoped, like `forge check-open-pr`: run it from inside
/// the repository (a managed worktree included) and it answers about that
/// repository. `LOOM_REPO` is honored per leg exactly as each leg's
/// precedent reader honors it.
pub fn handle(issue: u32, force_claim: bool, attended_claim: bool) -> Result<()> {
    let root = match cwd_verdict(issue, std::env::current_dir()) {
        Ok(root) => root,
        Err(no_verdict) => {
            eprintln!("{}", no_verdict.stderr);
            std::process::exit(no_verdict.code);
        }
    };

    let mut gitea = if detect_forge(Some(&root)) == ForgeType::Gitea {
        match crate::gitea_builder::Repository::resolve(&root, None) {
            Ok(repo) => Some((repo, crate::gitea_builder::TrustedAuthors::for_root(&root))),
            Err(e) => {
                eprintln!("loom-daemon forge check-claim: {e}");
                std::process::exit(EX_PROBE_FAILED);
            }
        }
    } else {
        None
    };

    let gh_bin = PathBuf::from(std::env::var("LOOM_GH_BIN").unwrap_or_else(|_| "gh".into()));
    let now = Utc::now();
    let ttl_minutes = crate::claim_reconciliation::resolve_lease_ttl_minutes();

    // Cheapest-first with short-circuit: each later leg is consulted only
    // when every earlier leg is Clear (or, under --force-claim, when its
    // blocker/unreadable answer cannot change the verdict anyway — the walk
    // keeps collecting so the stderr warning names everything overridden).
    let dispatched = OwnedClaim::from_env(issue);
    // An inherited sweep string is not ownership proof for an attended
    // Builder. Preserve the dispatcher and generic reader contracts.
    let allow_own_sweep = !attended_claim || dispatched.is_some();
    let owned = dispatched.or_else(|| {
        attended_claim
            .then(|| OwnedClaim::attended(issue, crate::host_identity::lease_host_identity()))
            .flatten()
    });
    let owned = owned.as_ref();
    let (open_pr, merged_pr) = match &mut gitea {
        Some((repo, trust)) => match repo.pulls(issue, trust) {
            Ok((open, merged)) => (open, Some(merged)),
            Err(e) => {
                eprintln!("Gitea PR evidence: {e}");
                (OpenPrProbe::ProbeFailed, None)
            }
        },
        None => {
            let open = probe_open_linked_pr(&root, issue);
            let merged =
                matches!(open, OpenPrProbe::NoneOpen).then(|| probe_merged_branch_pr(&root, issue));
            (open, merged)
        }
    };
    let mut evidence = ClaimEvidence {
        open_pr,
        merged_pr,
        labels: None,
        lease: None,
        branch: None,
    };
    let merged_clear = matches!(open_pr, OpenPrProbe::NoneOpen)
        && matches!(merged_pr, Some(MergedBranchPrProbe::NoneMerged));
    if merged_clear {
        evidence.labels = Some(match &gitea {
            Some((repo, _)) => repo.labels(issue, owned.is_some()).unwrap_or_else(|e| {
                eprintln!("Gitea claim labels: {e}");
                LabelLeg::Unknown
            }),
            None => read_claim_labels_for(&gh_bin, &root, issue, owned.is_some()),
        });
        let labels_clear = matches!(evidence.labels, Some(LabelLeg::Clean))
            || owned_passes_labels(owned, evidence.labels.as_ref());
        if labels_clear || force_claim {
            evidence.lease = Some(match &mut gitea {
                Some((repo, trust)) => repo
                    .lease(issue, trust, now, ttl_minutes, allow_own_sweep)
                    .unwrap_or_else(|e| {
                        eprintln!("Gitea lease evidence: {e}");
                        LeaseLeg::ReadFailed
                    }),
                None => read_freshest_live_lease_for(
                    &gh_bin,
                    &root,
                    issue,
                    now,
                    ttl_minutes,
                    allow_own_sweep,
                ),
            });
            let lease_clear = matches!(evidence.lease, Some(LeaseLeg::NoneFresh))
                || owned_passes_lease(owned, evidence.lease.as_ref());
            if lease_clear || force_claim {
                evidence.branch = Some(remote_branch_leg(Path::new("git"), &root, issue));
            }
        }
    }

    let v = decide_for(issue, &evidence, force_claim, owned);
    if !v.stdout.is_empty() {
        println!("{}", v.stdout);
    }
    eprintln!("{}", v.stderr);
    std::process::exit(v.code);
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn evidence(
        open_pr: OpenPrProbe,
        labels: Option<LabelLeg>,
        lease: Option<LeaseLeg>,
        branch: Option<BranchLeg>,
    ) -> ClaimEvidence {
        ClaimEvidence {
            open_pr,
            merged_pr: matches!(open_pr, OpenPrProbe::NoneOpen)
                .then_some(MergedBranchPrProbe::NoneMerged),
            labels,
            lease,
            branch,
        }
    }

    // --- Before any leg: the cwd --------------------------------------------

    /// An unresolvable cwd answers nothing, so it must leave through
    /// `EX_PROBE_FAILED` — never through the generic error exit whose `1` is
    /// `EX_SAFE_TO_CLAIM`, the verified "Claim." answer (#15671).
    #[test]
    fn unresolvable_cwd_is_probe_failed_and_never_the_verified_all_clear() {
        let err = std::io::Error::new(std::io::ErrorKind::NotFound, "No such file or directory");
        let v = cwd_verdict(15671, Err(err))
            .expect_err("an unresolvable cwd must not resolve to a root");
        assert_eq!(v.code, EX_PROBE_FAILED);
        assert_ne!(
            v.code, EX_SAFE_TO_CLAIM,
            "an unresolvable cwd must not share the verified safe-to-claim exit code"
        );
        assert!(v.stdout.is_empty(), "{:?}", v.stdout);
        assert!(
            !v.stderr.contains("safe to claim"),
            "an unresolvable cwd must never read as an all-clear: {}",
            v.stderr
        );
        assert!(v.stderr.contains("NOT an all-clear"), "{}", v.stderr);
        assert!(v.stderr.contains("#15671"), "{}", v.stderr);
        let actionable = [
            "current directory could not be resolved",
            "No such file or directory",
            "run it from inside the repository",
        ];
        for needle in actionable {
            assert!(v.stderr.contains(needle), "missing {needle:?}: {}", v.stderr);
        }
    }

    #[test]
    fn resolvable_cwd_is_the_root_unchanged() {
        let root = PathBuf::from("/repo/with/a/.loom");
        assert_eq!(cwd_verdict(15671, Ok(root.clone())), Ok(root));
    }

    // --- Leg 1: OPEN_PR -----------------------------------------------------

    #[test]
    fn open_pr_blocker_is_exit_zero_with_the_open_pr_token() {
        let v = decide(8413, &evidence(OpenPrProbe::Open(8462), None, None, None), false);
        assert_eq!(v.code, 0);
        assert_eq!(v.stdout, "OPEN_PR #8462");
        assert!(v.stderr.contains("Hard-abort"), "{}", v.stderr);
        assert!(v.stderr.contains("#8462"), "{}", v.stderr);
    }

    /// The never-override rule: --force-claim must NEVER buy past an open
    /// linked PR — it is someone's submitted work, not a claim race (#9453).
    #[test]
    fn open_pr_blocker_is_never_overridable_by_force_claim() {
        let v = decide(8413, &evidence(OpenPrProbe::Open(8462), None, None, None), true);
        assert_eq!(v.code, 0, "--force-claim may not override the OPEN_PR leg");
        assert_eq!(v.stdout, "OPEN_PR #8462");
        assert!(v.stderr.contains("never overrides"), "{}", v.stderr);
    }

    /// An unanswerable leg 1 fails closed EVEN under --force-claim: the one
    /// leg the flag is forbidden to override was never verified.
    #[test]
    fn open_pr_read_failure_fails_closed_even_when_forced() {
        let v = decide(8413, &evidence(OpenPrProbe::ProbeFailed, None, None, None), true);
        assert_eq!(v.code, EX_PROBE_FAILED);
        assert!(v.stdout.is_empty(), "{:?}", v.stdout);
        assert!(v.stderr.contains("NOT an all-clear"), "{}", v.stderr);
        assert!(
            !v.stderr.contains("safe to claim"),
            "a failed leg must never read as an all-clear: {}",
            v.stderr
        );
    }

    // --- Leg 1b: MERGED_PR (#12615) -----------------------------------------

    fn with_merged(probe: MergedBranchPrProbe) -> ClaimEvidence {
        let mut e = evidence(OpenPrProbe::NoneOpen, Some(LabelLeg::Clean), None, None);
        e.merged_pr = Some(probe);
        e
    }

    #[test]
    fn merged_pr_blocker_is_exit_zero_with_the_merged_pr_token_and_never_overridable() {
        for force in [false, true] {
            let v = decide(12509, &with_merged(MergedBranchPrProbe::Merged(12512)), force);
            assert_eq!(v.code, 0, "force={force}");
            assert_eq!(v.stdout, "MERGED_PR #12512", "force={force}");
            assert!(v.stderr.contains("never overrides"), "{}", v.stderr);
        }
    }

    #[test]
    fn merged_pr_read_failure_fails_closed_even_when_forced() {
        let v = decide(12509, &with_merged(MergedBranchPrProbe::ProbeFailed), true);
        assert_eq!(v.code, EX_PROBE_FAILED);
        assert!(v.stdout.is_empty(), "{:?}", v.stdout);
        assert!(v.stderr.contains("NOT an all-clear"), "{}", v.stderr);
    }

    /// No merged branch PR (or a partial-increment one, which the probe
    /// reports as `NoneMerged`) leaves the verdict to the later legs.
    #[test]
    fn no_merged_pr_leaves_the_walk_clean() {
        let v = decide(12509, &with_merged(MergedBranchPrProbe::NoneMerged), false);
        assert_eq!(v.code, EX_SAFE_TO_CLAIM);
        assert!(v.stdout.is_empty());
    }

    // --- Leg 1b: a saturated events feed (#17946) ----------------------------

    use std::cell::{OnceCell, RefCell};
    use std::os::unix::process::ExitStatusExt;
    use std::process::{ExitStatus, Output};

    use crate::cmd_out::CmdOutcome;
    use crate::comment_trust::TrustPolicy;
    use crate::forge_identity::{FleetLogins, Roster};
    use crate::worktree_ops::gh::probe_merged_branch_pr_with;

    const FLEET: &str =
        r#""user":{"login":"loom-fleet-dispatch[bot]","type":"Bot"},"author_association":"NONE""#;
    const OUTSIDER: &str =
        r#""user":{"login":"outsider","type":"User"},"author_association":"NONE""#;

    fn pr(number: u32, merged_at: &str, body: &str, author: &str) -> String {
        format!(r#"{{"number":{number},"merged_at":"{merged_at}","body":"{body}",{author}}}"#)
    }

    /// The vibesql#6174 reads as the forge served them on 2026-12-27. #6628 is
    /// the PR the old leg reported: merged, headed `feature/issue-6174`, its
    /// declaration in prose the canonical phrases do not cover. #6739 is one
    /// of the family's plain-bodied merges. #6785 carries the canonical phrase.
    fn listing_6174() -> String {
        listing(&[
            pr(
                6785,
                "2026-10-03T21:33:17Z",
                "Part of #6174  Extends the ALTER ... RENAME precheck",
                FLEET,
            ),
            pr(
                6739,
                "2026-09-25T15:50:44Z",
                "## Summary\\n\\n- `ALTER TABLE ... RENAME COLUMN` resolves",
                FLEET,
            ),
            pr(
                6628,
                "2026-08-27T12:16:30Z",
                "## Summary\\n\\nPartial increment toward #6174 (ALTER TABLE semantics conformance family, part of epic #5779).",
                FLEET,
            ),
        ])
    }

    /// One REST page of the closed-PR listing.
    fn listing(prs: &[String]) -> String {
        format!("[{}]", prs.join(","))
    }

    /// The events feed of vibesql#6174: 310 events, the ceiling, newest
    /// `loom:issue` labeling 2026-07-28 — two months before #6628 merged.
    const SATURATED_EVENTS: &str = concat!(
        "{\"events\":100,\"promotion\":\"2026-07-26T20:03:25Z\"}\n",
        "{\"events\":100,\"promotion\":\"2026-07-28T04:20:54Z\"}\n",
        "{\"events\":100,\"promotion\":\"2026-07-28T06:18:44Z\"}\n",
        "{\"events\":10,\"promotion\":\"2026-07-28T06:28:40Z\"}\n"
    );

    /// The 2026-10-03T21:33:21Z partial-reset comment on vibesql#6174: Loom's
    /// own record that #6785's merge returned the issue to `loom:issue`.
    const RECORD_1003: &str = concat!(
        "{\"created_at\":\"2026-10-03T21:33:21Z\",\"heading\":\"## Partial Increment Merged\",",
        "\"user\":{\"login\":\"loom-fleet-dispatch[bot]\",\"type\":\"Bot\"},\"author_association\":\"NONE\"}\n"
    );

    /// Run leg 1b's real walk over canned forge answers and report which reads
    /// it made, in order.
    fn walk(
        issue: u32,
        listing: &str,
        events: &str,
        records: &str,
    ) -> (MergedBranchPrProbe, Vec<&'static str>) {
        let policy = OnceCell::new();
        policy
            .set(TrustPolicy::new(FleetLogins::of(&Roster::default()), None, Vec::new()))
            .expect("a fresh cell takes a policy");
        let reads = RefCell::new(Vec::new());
        let probe = probe_merged_branch_pr_with(
            "2AMLogic",
            "vibesql",
            issue,
            Path::new("/unused-by-the-walk"),
            &policy,
            |op, _| {
                reads.borrow_mut().push(op);
                let stdout = match op {
                    "worktree.merged_branch_pr" => listing,
                    "worktree.merged_branch_pr_promotion" => events,
                    "worktree.merged_branch_pr_repromotion" => records,
                    other => panic!("leg 1b made no such read: {other}"),
                };
                CmdOutcome::Ran(Output {
                    status: ExitStatus::from_raw(0),
                    stdout: stdout.as_bytes().to_vec(),
                    stderr: Vec::new(),
                })
            },
        );
        (probe, reads.into_inner())
    }

    /// #17946, criterion 2 — the repro. The feed is saturated, so it cannot
    /// clear #6739 by itself; the trusted re-promotion record after every
    /// candidate's merge does, and #6628's own declaration needs no feed at
    /// all. The issue ends claimable: exit 1, with nothing to close.
    #[test]
    fn saturated_feed_with_a_trusted_repromotion_record_leaves_the_issue_claimable() {
        let (probe, reads) = walk(6174, &listing_6174(), SATURATED_EVENTS, RECORD_1003);
        assert_eq!(
            reads,
            [
                "worktree.merged_branch_pr",
                "worktree.merged_branch_pr_promotion",
                "worktree.merged_branch_pr_repromotion"
            ],
            "a candidate survives the listing, the feed saturates, the records are read"
        );
        assert_eq!(probe, MergedBranchPrProbe::NoneMerged);
        let v = decide(6174, &with_merged(probe), false);
        assert_eq!(v.code, EX_SAFE_TO_CLAIM);
        assert!(v.stdout.is_empty(), "{:?}", v.stdout);
        assert!(!v.stderr.contains("Close the issue instead"), "{}", v.stderr);
        assert!(!v.stderr.contains("NOT an all-clear"), "{}", v.stderr);
    }

    /// #17946, criteria 1 and 3 — the same feed with no evidence of remaining
    /// scope. The old leg called this `MERGED_PR #6628` and told the caller to
    /// close the issue; the promotion that would settle it is the one event
    /// the feed dropped, so the leg answers nothing and fails closed.
    #[test]
    fn saturated_feed_without_evidence_fails_closed_and_never_says_close_the_issue() {
        let (probe, _) = walk(6174, &listing_6174(), SATURATED_EVENTS, "");
        assert_ne!(probe, MergedBranchPrProbe::Merged(6739));
        assert_eq!(probe, MergedBranchPrProbe::ProbeFailed);
        let v = decide(6174, &with_merged(probe), false);
        assert_eq!(v.code, EX_PROBE_FAILED);
        assert!(v.stdout.is_empty(), "{:?}", v.stdout);
        assert!(v.stderr.contains("NOT an all-clear"), "{}", v.stderr);
        assert!(!v.stderr.contains("Close the issue instead"), "{}", v.stderr);
    }

    /// #17946, criterion 4 — a prose declaration or a record is evidence only
    /// from a trusted author. An outsider's "partial increment" is still a
    /// candidate, and an outsider's well-formed record clears nothing.
    #[test]
    fn saturated_feed_evidence_counts_only_from_trusted_authors() {
        let outsider_partial = listing(&[pr(
            6628,
            "2026-08-27T12:16:30Z",
            "## Summary\\n\\nPartial increment toward #6174.",
            OUTSIDER,
        )]);
        let (probe, reads) = walk(6174, &outsider_partial, SATURATED_EVENTS, "");
        assert_eq!(
            reads.len(),
            3,
            "an untrusted declaration leaves a candidate, so the feed is consulted: {reads:?}"
        );
        assert_eq!(probe, MergedBranchPrProbe::ProbeFailed);

        let outsider_record = RECORD_1003.replace(
            r#""user":{"login":"loom-fleet-dispatch[bot]","type":"Bot"},"author_association":"NONE""#,
            OUTSIDER,
        );
        assert_ne!(outsider_record, RECORD_1003);
        let (probe, _) = walk(6174, &listing_6174(), SATURATED_EVENTS, &outsider_record);
        assert_eq!(probe, MergedBranchPrProbe::ProbeFailed);

        // The held variant is Loom's, but it applied loom:operator: no promotion.
        let held = RECORD_1003.replace(
            "## Partial Increment Merged\"",
            "## Partial Increment Merged (remainder held)\"",
        );
        assert!(held.contains("(remainder held)"));
        let (probe, _) = walk(6174, &listing_6174(), SATURATED_EVENTS, &held);
        assert_eq!(probe, MergedBranchPrProbe::ProbeFailed);

        // The fleet's own declaration needs neither feed nor records.
        let fleet_partial = listing(&[pr(
            6628,
            "2026-08-27T12:16:30Z",
            "## Summary\\n\\nPartial increment toward #6174.",
            FLEET,
        )]);
        let (probe, reads) = walk(6174, &fleet_partial, SATURATED_EVENTS, "");
        assert_eq!(reads, ["worktree.merged_branch_pr"], "no candidate, no further read");
        assert_eq!(probe, MergedBranchPrProbe::NoneMerged);
        assert_eq!(decide(6174, &with_merged(probe), false).code, EX_SAFE_TO_CLAIM);
    }

    /// A record only clears a candidate that merged **before** it: the #13053
    /// ordering, with the record standing in for the dropped event.
    #[test]
    fn a_repromotion_record_clears_only_the_merges_before_it() {
        let august = RECORD_1003.replace("2026-10-03T21:33:21Z", "2026-08-27T14:17:11Z");
        assert!(august.contains("2026-08-27T14:17:11Z"));
        // #6739 merged 2026-09-25, after that record: still unanswerable.
        let (probe, _) = walk(6174, &listing_6174(), SATURATED_EVENTS, &august);
        assert_eq!(probe, MergedBranchPrProbe::ProbeFailed);
        // With only #6628 left (unlinked by an outsider, so still a candidate),
        // the August record follows its merge and clears it.
        let outsider_6628 = listing(&[pr(
            6628,
            "2026-08-27T12:16:30Z",
            "## Summary\\n\\nPartial increment toward #6174.",
            OUTSIDER,
        )]);
        let (probe, _) = walk(6174, &outsider_6628, SATURATED_EVENTS, &august);
        assert_eq!(probe, MergedBranchPrProbe::NoneMerged);
    }

    /// #17946, criterion 5 — an unsaturated feed decides exactly as before,
    /// and the records are never read.
    #[test]
    fn unsaturated_feed_keeps_the_merged_and_repromoted_verdicts() {
        let short_after = concat!(
            "{\"events\":11,\"promotion\":\"2026-10-03T21:33:21Z\"}\n",
            "{\"events\":0,\"promotion\":null}\n"
        );
        let (probe, reads) = walk(6174, &listing_6174(), short_after, RECORD_1003);
        assert_eq!(
            reads,
            [
                "worktree.merged_branch_pr",
                "worktree.merged_branch_pr_promotion"
            ]
        );
        assert_eq!(probe, MergedBranchPrProbe::NoneMerged);

        let short_before = "{\"events\":11,\"promotion\":\"2026-07-28T06:28:40Z\"}\n";
        let (probe, reads) = walk(6174, &listing_6174(), short_before, RECORD_1003);
        assert_eq!(
            reads,
            [
                "worktree.merged_branch_pr",
                "worktree.merged_branch_pr_promotion"
            ]
        );
        assert_eq!(probe, MergedBranchPrProbe::Merged(6739));
        let v = decide(6174, &with_merged(probe), false);
        assert_eq!(v.code, 0);
        assert_eq!(v.stdout, "MERGED_PR #6739");
        assert!(v.stderr.contains("Close the issue instead"), "{}", v.stderr);
    }
    // --- Leg 2: BUILDING ----------------------------------------------------

    #[test]
    fn claim_label_blocker_is_exit_zero_with_the_building_token() {
        for label in ["loom:building", "loom:reviewing", "loom:treating"] {
            let v = decide(
                42,
                &evidence(
                    OpenPrProbe::NoneOpen,
                    Some(LabelLeg::Claimed(vec![label.to_string()])),
                    None,
                    None,
                ),
                false,
            );
            assert_eq!(v.code, 0, "{label}");
            assert_eq!(v.stdout, "BUILDING", "{label}");
            assert!(v.stderr.contains(label), "{}", v.stderr);
        }
    }

    #[test]
    fn a_frozen_issue_is_blocked_with_the_frozen_token_even_when_forced() {
        for force in [false, true] {
            let v = decide(
                11743,
                &evidence(OpenPrProbe::NoneOpen, Some(LabelLeg::Frozen), None, None),
                force,
            );
            assert_eq!((v.code, v.stdout.as_str()), (0, "FROZEN"), "force={force}");
        }
    }

    /// #11861: `loom:operator` is a no-op for every role, so the Builder's
    /// claim probe refuses it, and `--force-claim` never overrides it.
    #[test]
    fn an_operator_held_issue_is_blocked_with_the_operator_token_even_when_forced() {
        for force in [false, true] {
            let v = decide(
                11861,
                &evidence(OpenPrProbe::NoneOpen, Some(LabelLeg::OperatorHold), None, None),
                force,
            );
            assert_eq!((v.code, v.stdout.as_str()), (0, "OPERATOR"), "force={force}");
        }
    }

    /// #10886/#16137: a tracker-marked body is `TRACKER`, exit 0, and
    /// `--force-claim` never overrides it — the gate every claim path runs,
    /// so no Builder session is spent on a living tracker again.
    #[test]
    fn a_tracker_marked_issue_is_blocked_with_the_tracker_token_even_when_forced() {
        for force in [false, true] {
            let v = decide(
                16137,
                &evidence(OpenPrProbe::NoneOpen, Some(LabelLeg::Tracker), None, None),
                force,
            );
            assert_eq!((v.code, v.stdout.as_str()), (0, "TRACKER"), "force={force}");
            assert!(v.stderr.contains("loom:tracker"), "{}", v.stderr);
            assert!(v.stderr.contains("never overrides"), "{}", v.stderr);
            assert!(v.stderr.contains("Hard-abort"), "{}", v.stderr);
        }
    }

    /// The tracker verdict is decided on the label leg alone: a fresh lease
    /// or a remote branch behind it never changes the token, forced or not.
    #[test]
    fn a_tracker_verdict_wins_over_the_later_legs() {
        for force in [false, true] {
            let v = decide(
                16137,
                &evidence(
                    OpenPrProbe::NoneOpen,
                    Some(LabelLeg::Tracker),
                    Some(LeaseLeg::Held {
                        host: "host-a".to_string(),
                        sweep_id: "sweep-x".to_string(),
                    }),
                    Some(BranchLeg::Exists),
                ),
                force,
            );
            assert_eq!((v.code, v.stdout.as_str()), (0, "TRACKER"), "force={force}");
            assert!(!v.stderr.contains("--force-claim overriding"), "{}", v.stderr);
        }
    }

    /// #12713: `loom:triage` means Curator has not decided; a Builder claim is
    /// refused with the token, and only `--force-claim` buys past it.
    #[test]
    fn a_triage_issue_is_blocked_with_the_triage_token_unless_forced() {
        let ev = evidence(OpenPrProbe::NoneOpen, Some(LabelLeg::AwaitingCurator), None, None);
        let v = decide(12713, &ev, false);
        assert_eq!((v.code, v.stdout.as_str()), (0, "TRIAGE"));
        assert_ne!(decide(12713, &ev, true).stdout, "TRIAGE");
    }

    #[test]
    fn a_closed_issue_is_blocked_with_the_closed_token_even_when_forced() {
        for force in [false, true] {
            let v = decide(
                11863,
                &evidence(OpenPrProbe::NoneOpen, Some(LabelLeg::Closed), None, None),
                force,
            );
            assert_eq!((v.code, v.stdout.as_str()), (0, "CLOSED"), "force={force}");
            assert!(v.stderr.contains("never overrides"), "{}", v.stderr);
        }
    }

    #[test]
    fn label_read_failure_fails_closed() {
        let v = decide(
            42,
            &evidence(OpenPrProbe::NoneOpen, Some(LabelLeg::Unknown), None, None),
            false,
        );
        assert_eq!(v.code, EX_PROBE_FAILED);
        assert!(v.stdout.is_empty());
        assert!(v.stderr.contains("NOT an all-clear"), "{}", v.stderr);
    }

    // --- Leg 3: LEASE_ALREADY_HELD ------------------------------------------

    #[test]
    fn fresh_lease_blocker_is_exit_zero_with_the_lease_already_held_token() {
        let v = decide(
            9447,
            &evidence(
                OpenPrProbe::NoneOpen,
                Some(LabelLeg::Clean),
                Some(LeaseLeg::Held {
                    host: "host-d9142cf3".to_string(),
                    sweep_id: "sweep-insession-20260929T034321Z-84090".to_string(),
                }),
                None,
            ),
            false,
        );
        assert_eq!(v.code, 0);
        assert_eq!(
            v.stdout,
            "LEASE_ALREADY_HELD host-d9142cf3 sweep-insession-20260929T034321Z-84090"
        );
        assert!(v.stderr.contains("host-d9142cf3"), "{}", v.stderr);
    }

    #[test]
    fn lease_read_failure_fails_closed() {
        let v = decide(
            42,
            &evidence(
                OpenPrProbe::NoneOpen,
                Some(LabelLeg::Clean),
                Some(LeaseLeg::ReadFailed),
                None,
            ),
            false,
        );
        assert_eq!(v.code, EX_PROBE_FAILED);
        assert!(v.stdout.is_empty());
        assert!(v.stderr.contains("unverifiable is not absent"), "{}", v.stderr);
    }

    // --- Leg 4: BRANCH_EXISTS ------------------------------------------------

    #[test]
    fn branch_blocker_is_exit_zero_with_the_branch_exists_token() {
        let v = decide(
            9447,
            &evidence(
                OpenPrProbe::NoneOpen,
                Some(LabelLeg::Clean),
                Some(LeaseLeg::NoneFresh),
                Some(BranchLeg::Exists),
            ),
            false,
        );
        assert_eq!(v.code, 0);
        assert_eq!(v.stdout, "BRANCH_EXISTS feature/issue-9447");
        assert!(v.stderr.contains("feature/issue-9447"), "{}", v.stderr);
    }

    #[test]
    fn branch_probe_failure_fails_closed() {
        let v = decide(
            42,
            &evidence(
                OpenPrProbe::NoneOpen,
                Some(LabelLeg::Clean),
                Some(LeaseLeg::NoneFresh),
                Some(BranchLeg::ProbeFailed),
            ),
            false,
        );
        assert_eq!(v.code, EX_PROBE_FAILED);
        assert!(v.stdout.is_empty());
    }

    // --- The clean path ------------------------------------------------------

    #[test]
    fn clean_issue_is_exit_one_with_empty_stdout() {
        let v = decide(
            42,
            &evidence(
                OpenPrProbe::NoneOpen,
                Some(LabelLeg::Clean),
                Some(LeaseLeg::NoneFresh),
                Some(BranchLeg::Absent),
            ),
            false,
        );
        assert_eq!(v.code, EX_SAFE_TO_CLAIM);
        assert!(v.stdout.is_empty(), "{:?}", v.stdout);
        assert!(v.stderr.contains("safe to claim"), "{}", v.stderr);
    }

    // --- --force-claim -------------------------------------------------------

    #[test]
    fn force_claim_overrides_legs_two_through_four_but_reports_them() {
        for evidence in [
            evidence(
                OpenPrProbe::NoneOpen,
                Some(LabelLeg::Claimed(vec!["loom:building".to_string()])),
                None,
                None,
            ),
            evidence(
                OpenPrProbe::NoneOpen,
                Some(LabelLeg::Clean),
                Some(LeaseLeg::Held {
                    host: "peer-host".to_string(),
                    sweep_id: "sweep-x".to_string(),
                }),
                None,
            ),
            evidence(
                OpenPrProbe::NoneOpen,
                Some(LabelLeg::Clean),
                Some(LeaseLeg::NoneFresh),
                Some(BranchLeg::Exists),
            ),
            // Unreadable legs 2-4 are equally overridden, not fatal.
            evidence(OpenPrProbe::NoneOpen, Some(LabelLeg::Unknown), None, None),
        ] {
            let v = decide(42, &evidence, true);
            assert_eq!(v.code, EX_SAFE_TO_CLAIM, "{evidence:?}");
            assert!(v.stdout.is_empty(), "{:?} -> {:?}", evidence, v.stdout);
            assert!(
                v.stderr.contains("--force-claim overriding"),
                "the override must be visible on stderr: {}",
                v.stderr
            );
            assert!(v.stderr.contains("safe to claim"), "{}", v.stderr);
        }
    }

    // --- An attended claim (--attended-claim, #14376) --------------------------

    /// The attended flag passes the caller's own label but never a fresh lease
    /// (same host or another), and never buys past an open PR.
    #[test]
    fn attended_claim_passes_own_label_but_not_any_lease() {
        let me = OwnedClaim::attended(42, "raw-host-a".to_string()).expect("known host");
        let label = || {
            evidence(
                OpenPrProbe::NoneOpen,
                Some(LabelLeg::Claimed(vec!["loom:building".to_string()])),
                Some(LeaseLeg::NoneFresh),
                Some(BranchLeg::Absent),
            )
        };
        let v = decide_for(42, &label(), false, Some(&me));
        assert_eq!(v.code, EX_SAFE_TO_CLAIM, "{}", v.stderr);

        let mut peer = label();
        peer.lease = Some(held("host-peer"));
        let v = decide_for(42, &peer, false, Some(&me));
        assert_eq!(v.code, 0);
        assert_eq!(v.stdout, "LEASE_ALREADY_HELD host-peer sweep-x");

        // A same-host sibling's lease blocks too: nothing identifies it as ours.
        let mut sibling = label();
        sibling.lease = Some(held("raw-host-a"));
        let v = decide_for(42, &sibling, false, Some(&me));
        assert_eq!(v.code, 0);
        assert!(v.stdout.starts_with("LEASE_ALREADY_HELD"), "{}", v.stdout);

        let mut pr = label();
        pr.open_pr = OpenPrProbe::Open(7);
        assert_eq!(decide_for(42, &pr, false, Some(&me)).code, 0);
    }

    /// An unresolvable host yields an attended claim that recognises no lease.
    #[test]
    fn attended_claim_with_an_unknown_host_recognises_no_lease() {
        let me = OwnedClaim::attended(42, crate::host_identity::UNKNOWN_HOST.to_string())
            .expect("owned");
        assert_eq!(me.lease_host, None);
    }

    // --- An owned claim (LOOM_SWEEP_CLAIM_OWNED) ------------------------------

    fn owned_on(host: &str) -> OwnedClaim {
        OwnedClaim {
            lease_host: Some(host.to_string()),
        }
    }

    fn held(host: &str) -> LeaseLeg {
        LeaseLeg::Held {
            host: host.to_string(),
            sweep_id: "sweep-x".to_string(),
        }
    }

    /// The marker owns exactly the issue it names: another number, a blank,
    /// or a non-number owns nothing, and an unknown host recognises no lease.
    #[test]
    fn the_marker_owns_only_the_issue_it_names() {
        let host = || Some("host-a".to_string());
        assert_eq!(OwnedClaim::from_marker(Some("20"), 20, host()), Some(owned_on("host-a")));
        assert_eq!(OwnedClaim::from_marker(Some(" 20\n"), 20, host()), Some(owned_on("host-a")));
        for marker in [
            None,
            Some(""),
            Some(" "),
            Some("21"),
            Some("#20"),
            Some("20 21"),
        ] {
            assert_eq!(OwnedClaim::from_marker(marker, 20, host()), None, "{marker:?}");
        }
        for unusable in [None, Some(" "), Some(crate::host_identity::UNKNOWN_HOST)] {
            let owned = OwnedClaim::from_marker(Some("20"), 20, unusable.map(String::from));
            assert_eq!(owned, Some(OwnedClaim { lease_host: None }), "{unusable:?}");
        }
    }

    /// The `from_env` path (`from_parts` with the environment pre-resolved)
    /// filters the RAW lease identity BEFORE the opaque hash: an unresolved
    /// chain yields `lease_host: None`. `from_marker` alone cannot catch
    /// this — `published_host` would hand it an ordinary-looking
    /// `host-<hex>` that every unresolved host shares, and an owned marker
    /// would pass a peer's lease as this host's own (#13998).
    #[test]
    fn from_env_drops_the_host_of_an_unresolved_raw_chain() {
        let marker = || Some("20".to_string());
        assert_eq!(
            OwnedClaim::from_parts(marker(), crate::host_identity::UNKNOWN_HOST.to_string(), 20,),
            Some(OwnedClaim { lease_host: None }),
            "raw unknown-host must yield None, never be hashed into a usable id",
        );
        // A resolved chain keeps a published host derived from the argument
        // it was handed (#14069) — not from whatever this process's own
        // environment would resolve to.
        let owned = OwnedClaim::from_parts(marker(), "resolved-host".to_string(), 20);
        assert_eq!(
            owned,
            Some(OwnedClaim {
                lease_host: Some(crate::cli::pr_lease::published_host_from_raw("resolved-host")),
            }),
            "the published host must come from the raw argument",
        );
        let other = OwnedClaim::from_parts(marker(), "another-host".to_string(), 20);
        assert_ne!(owned, other, "different raw hosts must publish different ids");
    }

    /// The daemon pre-claimed the issue and spawned this session: its own
    /// `loom:building`, its own host's lease and its own pushed branch are
    /// not a peer's claim, so the probe answers the all-clear and says why.
    #[test]
    fn an_owned_claim_passes_building_own_host_lease_and_branch() {
        let owned = owned_on("host-a");
        let building = || Some(LabelLeg::Claimed(vec!["loom:building".to_string()]));
        for (ev, token) in [
            (
                evidence(
                    OpenPrProbe::NoneOpen,
                    building(),
                    Some(LeaseLeg::NoneFresh),
                    Some(BranchLeg::Absent),
                ),
                "BUILDING [loom:building]",
            ),
            (
                evidence(
                    OpenPrProbe::NoneOpen,
                    Some(LabelLeg::Clean),
                    Some(held("host-a")),
                    Some(BranchLeg::Absent),
                ),
                "LEASE_ALREADY_HELD host-a sweep-x",
            ),
            (
                evidence(
                    OpenPrProbe::NoneOpen,
                    Some(LabelLeg::Clean),
                    Some(LeaseLeg::NoneFresh),
                    Some(BranchLeg::Exists),
                ),
                "BRANCH_EXISTS feature/issue-20",
            ),
            (
                evidence(
                    OpenPrProbe::NoneOpen,
                    building(),
                    Some(held("host-a")),
                    Some(BranchLeg::Exists),
                ),
                "BUILDING [loom:building]; LEASE_ALREADY_HELD host-a sweep-x; BRANCH_EXISTS",
            ),
        ] {
            let v = decide_for(20, &ev, false, Some(&owned));
            assert_eq!(v.code, EX_SAFE_TO_CLAIM, "{ev:?}");
            assert!(v.stdout.is_empty(), "{ev:?} -> {:?}", v.stdout);
            assert!(v.stderr.contains("LOOM_SWEEP_CLAIM_OWNED=20"), "{}", v.stderr);
            assert!(v.stderr.contains("owned by your invoker"), "{}", v.stderr);
            assert!(v.stderr.contains(token), "{}", v.stderr);
            assert!(!v.stderr.contains("no claim label"), "{}", v.stderr);
            // The same evidence without ownership still blocks.
            assert_eq!(decide(20, &ev, false).code, 0, "{ev:?}");
        }
    }

    /// Another host's fresh lease is a real cross-host race, owned marker or
    /// not; so is any lease when this host's lease id is unknown.
    #[test]
    fn an_owned_claim_does_not_pass_another_hosts_lease() {
        let ev = evidence(
            OpenPrProbe::NoneOpen,
            Some(LabelLeg::Claimed(vec!["loom:building".to_string()])),
            Some(held("host-b")),
            None,
        );
        for owned in [owned_on("host-a"), OwnedClaim { lease_host: None }] {
            let v = decide_for(20, &ev, false, Some(&owned));
            assert_eq!(v.code, 0, "{owned:?}");
            assert_eq!(v.stdout, "LEASE_ALREADY_HELD host-b sweep-x", "{owned:?}");
            assert!(!owned_passes_lease(Some(&owned), ev.lease.as_ref()), "{owned:?}");
        }
        assert!(owned_passes_lease(Some(&owned_on("host-b")), ev.lease.as_ref()));
        assert!(!owned_passes_lease(None, ev.lease.as_ref()));
    }

    /// Ownership buys past nothing else: the never-overridable tokens and
    /// `TRIAGE` refuse whoever claimed.
    #[test]
    fn an_owned_claim_never_passes_the_other_tokens() {
        let owned = owned_on("host-a");
        let label = |leg| evidence(OpenPrProbe::NoneOpen, Some(leg), None, None);
        for (ev, token) in [
            (evidence(OpenPrProbe::Open(7), None, None, None), "OPEN_PR #7"),
            (with_merged(MergedBranchPrProbe::Merged(8)), "MERGED_PR #8"),
            (label(LabelLeg::IsPullRequest), "TARGET_IS_PR #20"),
            (label(LabelLeg::Closed), "CLOSED"),
            (label(LabelLeg::Frozen), "FROZEN"),
            (label(LabelLeg::OperatorHold), "OPERATOR"),
            (label(LabelLeg::Tracker), "TRACKER"),
            (label(LabelLeg::AwaitingCurator), "TRIAGE"),
        ] {
            let v = decide_for(20, &ev, false, Some(&owned));
            assert_eq!((v.code, v.stdout.as_str()), (0, token), "{ev:?}");
            assert!(!owned_passes_labels(Some(&owned), ev.labels.as_ref()), "{ev:?}");
        }
    }

    /// An unreadable leg is not the invoker's claim: it fails closed.
    #[test]
    fn an_owned_claim_still_fails_closed_on_an_unreadable_leg() {
        let owned = owned_on("host-a");
        let building = || Some(LabelLeg::Claimed(vec!["loom:building".to_string()]));
        for ev in [
            evidence(OpenPrProbe::ProbeFailed, None, None, None),
            evidence(OpenPrProbe::NoneOpen, Some(LabelLeg::Unknown), None, None),
            evidence(OpenPrProbe::NoneOpen, building(), Some(LeaseLeg::ReadFailed), None),
            evidence(
                OpenPrProbe::NoneOpen,
                building(),
                Some(LeaseLeg::NoneFresh),
                Some(BranchLeg::ProbeFailed),
            ),
        ] {
            let v = decide_for(20, &ev, false, Some(&owned));
            assert_eq!(v.code, EX_PROBE_FAILED, "{ev:?}");
            assert!(v.stdout.is_empty(), "{ev:?}");
        }
    }

    /// The walk reads on past a claim label only for an owner, so the lease
    /// and branch legs are still consulted behind an owned `loom:building`.
    #[test]
    fn the_walk_continues_past_a_claim_label_only_for_an_owner() {
        let owned = owned_on("host-a");
        let building = LabelLeg::Claimed(vec!["loom:building".to_string()]);
        assert!(owned_passes_labels(Some(&owned), Some(&building)));
        assert!(!owned_passes_labels(None, Some(&building)));
        assert!(!owned_passes_labels(Some(&owned), Some(&LabelLeg::Unknown)));
        assert!(!owned_passes_lease(Some(&owned), Some(&LeaseLeg::ReadFailed)));
    }

    // --- The code surface ----------------------------------------------------

    #[test]
    fn exit_codes_are_mutually_distinct() {
        let codes = [
            decide(1, &evidence(OpenPrProbe::Open(2), None, None, None), false).code,
            decide(
                1,
                &evidence(
                    OpenPrProbe::NoneOpen,
                    Some(LabelLeg::Clean),
                    Some(LeaseLeg::NoneFresh),
                    Some(BranchLeg::Absent),
                ),
                false,
            )
            .code,
            decide(1, &evidence(OpenPrProbe::ProbeFailed, None, None, None), false).code,
        ];
        let mut sorted = codes.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), codes.len(), "{codes:?}");
        assert!(!codes.contains(&crate::forge_cmd::EX_FORGE_HEAD_MISMATCH), "{codes:?}");
    }

    // --- Leg-reader plumbing (pure halves) -----------------------------------

    #[test]
    fn parse_lease_rows_drops_malformed_lines_and_keeps_good_ones() {
        let fleet = crate::comment_trust::records::TEST_FLEET_AUTHOR;
        let ndjson = format!(
            "{{\"updated_at\":\"2026-09-30T03:43:22Z\",\"body\":\"<!-- loom:lease host=h sweep=s -->\",{fleet}}}\n\
             not-json\n\
             \n\
             {{\"updated_at\":\"garbage\",\"body\":\"x\",{fleet}}}\n"
        );
        let rows = parse_lease_rows(&ndjson);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(rows[0].body.starts_with(LEASE_MARKER_PREFIX));
    }

    #[test]
    fn freshest_live_lease_picks_the_freshest_non_yielded_fresh_lease() {
        let now = DateTime::parse_from_rfc3339("2026-09-30T04:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let ttl = 15.0;
        let mk = |mins_ago, host, sweep, id, yield_rec| {
            let ts = now - chrono::Duration::minutes(mins_ago);
            let marker = if yield_rec {
                format!("<!-- loom:lease-yield host={host} sweep={sweep} earliest_host=other -->")
            } else {
                format!("<!-- loom:lease host={host} sweep={sweep} -->")
            };
            LeaseRow {
                updated_at: ts,
                body: format!("{marker}\nrenewal record (comment id {id})"),
            }
        };
        // Stale (past TTL), fresh yielded, fresh live, freshest live.
        let rows = vec![
            mk(20, "old-host", "old-sweep", 1, false),
            mk(3, "yielded-host", "yielded-sweep", 2, true),
            mk(10, "live-host", "live-sweep", 3, false),
            mk(2, "freshest-host", "freshest-sweep", 4, false),
        ];
        assert_eq!(
            freshest_live_lease(&rows, now, ttl, None),
            Some(("freshest-host".to_string(), "freshest-sweep".to_string()))
        );

        // #11635: the caller's own sweep is not a blocker, even when its lease
        // is the newest row; a peer's older live lease is still found.
        assert_eq!(
            freshest_live_lease(&rows, now, ttl, Some("freshest-sweep")),
            Some(("live-host".to_string(), "live-sweep".to_string()))
        );
        let own_only = vec![mk(1, "h", "mine", 7, false)];
        assert_eq!(freshest_live_lease(&own_only, now, ttl, Some("mine")), None);
        assert_eq!(
            freshest_live_lease(&own_only, now, ttl, Some("other")),
            Some(("h".to_string(), "mine".to_string()))
        );

        // The yielded row alone: not a live lease even though fresh.
        let yielded_only = vec![mk(1, "y-host", "y-sweep", 5, true)];
        assert_eq!(freshest_live_lease(&yielded_only, now, ttl, None), None);

        // Exactly at the TTL boundary is NOT fresh (age < ttl is the rule).
        let boundary = vec![mk(15, "b-host", "b-sweep", 6, false)];
        assert_eq!(freshest_live_lease(&boundary, now, ttl, None), None);
    }

    #[test]
    fn classify_ls_remote_distinguishes_exists_absent_and_failed() {
        assert_eq!(
            classify_ls_remote(true, "aef1c2…\trefs/heads/feature/issue-42\n"),
            BranchLeg::Exists
        );
        assert_eq!(classify_ls_remote(true, "\n"), BranchLeg::Absent);
        assert_eq!(classify_ls_remote(false, ""), BranchLeg::ProbeFailed);
    }

    // --- Leg readers against a fake gh/git (no network) ----------------------

    use tempfile::tempdir;

    fn write_exec(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        crate::exec_test_support::write_executable(&path, format!("#!/usr/bin/env bash\n{body}"));
        path
    }

    // --- Target kind: a PR number is not a claimable issue (#9929) ----------

    #[test]
    fn url_is_pull_request_reads_the_segment_before_the_number() {
        for pr in [
            "https://github.com/rjwalters/loom/pull/9932",
            "https://api.github.com/repos/rjwalters/loom/pulls/9932",
            "https://gitea.example.com/owner/repo/pulls/306",
            "github.com/o/r/pull/1",
        ] {
            assert!(url_is_pull_request(pr), "{pr} is a PR URL");
        }
        for issue in [
            "https://github.com/rjwalters/loom/issues/9929",
            "https://api.github.com/repos/rjwalters/loom/issues/9929",
            // A repository literally named `pull` must not read as a PR —
            // the reason this is a segment test, not a substring search.
            "https://github.com/me/pull/issues/5",
            "https://github.com/me/pulls/issues/5",
            // No trailing number at all.
            "https://github.com/rjwalters/loom/pull",
            "",
        ] {
            assert!(!url_is_pull_request(issue), "{issue} is not a PR URL");
        }
    }

    /// The #9929 refusal: a pull-request target is blocked with its own token
    /// and, like `OPEN_PR`, cannot be bought past — there is no issue to
    /// claim, so forcing is meaningless rather than merely risky.
    #[test]
    fn pull_request_target_is_blocked_and_never_overridable() {
        for force in [false, true] {
            let v = decide(
                306,
                &evidence(OpenPrProbe::NoneOpen, Some(LabelLeg::IsPullRequest), None, None),
                force,
            );
            assert_eq!(v.code, 0, "force={force}: a PR target must block");
            assert_eq!(v.stdout, "TARGET_IS_PR #306");
            assert!(v.stderr.contains("a pull request, not an issue"), "{}", v.stderr);
            assert!(v.stderr.contains("Hard-abort"), "{}", v.stderr);
        }
    }

    /// The whole point of leg 2 carrying the kind question: the read that
    /// already happens is the one that can answer it. A PR payload resolves
    /// to `IsPullRequest` even when its labels look perfectly claimable —
    /// which is exactly the #9929 shape (a PR wearing issue-lifecycle
    /// labels), and `gh issue view` serves it without complaint.
    #[test]
    fn read_claim_labels_detects_a_pull_request_target() {
        let dir = tempdir().unwrap();

        let pr = write_exec(
            dir.path(),
            "gh-pr.sh",
            r#"echo '{"labels":[{"name":"loom:curated"}],"url":"https://github.com/o/r/pull/306"}'"#,
        );
        assert_eq!(read_claim_labels(&pr, dir.path(), 306), LabelLeg::IsPullRequest);

        // A PR whose labels would otherwise read as a claim: still the kind
        // refusal, not BUILDING — the claim question does not apply.
        let claimed_pr = write_exec(
            dir.path(),
            "gh-claimed-pr.sh",
            r#"echo '{"labels":[{"name":"loom:building"}],"url":"https://github.com/o/r/pull/306"}'"#,
        );
        assert_eq!(read_claim_labels(&claimed_pr, dir.path(), 306), LabelLeg::IsPullRequest);

        // A real issue URL is unaffected.
        let real_issue = write_exec(
            dir.path(),
            "gh-issue.sh",
            r#"echo '{"labels":[{"name":"loom:issue"}],"url":"https://github.com/o/r/issues/42","body":""}'"#,
        );
        assert_eq!(read_claim_labels(&real_issue, dir.path(), 42), LabelLeg::Clean);
    }

    #[test]
    fn read_claim_labels_distinguishes_claimed_clean_and_unknown() {
        let dir = tempdir().unwrap();

        let claimed = write_exec(
            dir.path(),
            "gh-claimed.sh",
            r#"echo '{"labels":[{"name":"loom:issue"},{"name":"loom:building"}],"body":""}'"#,
        );
        assert_eq!(
            read_claim_labels(&claimed, dir.path(), 42),
            LabelLeg::Claimed(vec!["loom:building".to_string()])
        );

        let clean = write_exec(
            dir.path(),
            "gh-clean.sh",
            r#"echo '{"labels":[{"name":"loom:issue"},{"name":"loom:curated"}],"body":""}'"#,
        );
        assert_eq!(read_claim_labels(&clean, dir.path(), 42), LabelLeg::Clean);

        // An owned claim reads `loom:triage` ahead of its own claim label, so
        // the label an owner passes cannot hide TRIAGE; unowned is unchanged.
        let triaged = write_exec(
            dir.path(),
            "gh-triaged.sh",
            r#"echo '{"labels":[{"name":"loom:triage"},{"name":"loom:building"}],"body":""}'"#,
        );
        assert_eq!(
            read_claim_labels_for(&triaged, dir.path(), 42, true),
            LabelLeg::AwaitingCurator
        );
        assert_eq!(
            read_claim_labels_for(&triaged, dir.path(), 42, false),
            LabelLeg::Claimed(vec!["loom:building".to_string()])
        );
        assert_eq!(
            read_claim_labels_for(&claimed, dir.path(), 42, true),
            LabelLeg::Claimed(vec!["loom:building".to_string()])
        );

        // #11743: frozen wins over a claim label; `loom:frozen-x` is not frozen.
        let frozen = write_exec(
            dir.path(),
            "gh-frozen.sh",
            r#"echo '{"labels":[{"name":"loom:building"},{"name":"loom:frozen"}],"body":""}'"#,
        );
        assert_eq!(read_claim_labels(&frozen, dir.path(), 42), LabelLeg::Frozen);
        let near = write_exec(
            dir.path(),
            "gh-near.sh",
            r#"echo '{"labels":[{"name":"loom:frozen-x"}],"body":""}'"#,
        );
        assert_eq!(read_claim_labels(&near, dir.path(), 42), LabelLeg::Clean);

        // #11861: the operator hold, under its name or a retired one, is
        // OperatorHold; frozen still wins beside it.
        for (i, hold) in ["loom:operator", "loom:operator-only"].iter().enumerate() {
            let script = format!(
                r#"echo '{{"labels":[{{"name":"loom:issue"}},{{"name":"{hold}"}}],"body":""}}'"#
            );
            let held = write_exec(dir.path(), &format!("gh-operator-{i}.sh"), &script);
            assert_eq!(read_claim_labels(&held, dir.path(), 42), LabelLeg::OperatorHold, "{hold}");
        }
        // #12713: `loom:triage` is AwaitingCurator; a claim label wins beside it.
        let triage = write_exec(
            dir.path(),
            "gh-triage.sh",
            r#"echo '{"labels":[{"name":"loom:triage"},{"name":"loom:issue"}],"body":""}'"#,
        );
        assert_eq!(read_claim_labels(&triage, dir.path(), 42), LabelLeg::AwaitingCurator);
        let both = write_exec(
            dir.path(),
            "gh-both.sh",
            r#"echo '{"labels":[{"name":"loom:operator"},{"name":"loom:frozen"}],"body":""}'"#,
        );
        assert_eq!(read_claim_labels(&both, dir.path(), 42), LabelLeg::Frozen);

        // #11863: a closed issue is CLOSED whatever its labels; an open one
        // (or a stub with no `state`) is classified by its labels as before.
        let closed = write_exec(
            dir.path(),
            "gh-closed.sh",
            r#"echo '{"labels":[{"name":"loom:issue"}],"state":"CLOSED","url":"https://github.com/o/r/issues/42"}'"#,
        );
        assert_eq!(read_claim_labels(&closed, dir.path(), 42), LabelLeg::Closed);
        let open = write_exec(
            dir.path(),
            "gh-open.sh",
            r#"echo '{"labels":[{"name":"loom:issue"}],"state":"OPEN","url":"https://github.com/o/r/issues/42","body":""}'"#,
        );
        assert_eq!(read_claim_labels(&open, dir.path(), 42), LabelLeg::Clean);
        // A closed PR is still the kind refusal: kind is asked first.
        let closed_pr = write_exec(
            dir.path(),
            "gh-closed-pr.sh",
            r#"echo '{"labels":[],"state":"CLOSED","url":"https://github.com/o/r/pull/306"}'"#,
        );
        assert_eq!(read_claim_labels(&closed_pr, dir.path(), 306), LabelLeg::IsPullRequest);

        let failing = write_exec(dir.path(), "gh-fail.sh", "echo 'gh blew up' >&2\nexit 1");
        assert_eq!(read_claim_labels(&failing, dir.path(), 42), LabelLeg::Unknown);

        let garbage = write_exec(dir.path(), "gh-garbage.sh", "echo 'not json'");
        assert_eq!(read_claim_labels(&garbage, dir.path(), 42), LabelLeg::Unknown);

        // #14775: direct stub-execution evidence — the classifications above
        // came from a CLI that actually ran, not from a shed answering
        // `Unknown` before any invocation (the parallel-fixture interference
        // this test pins down).
        let ran = dir.path().join("stub-ran");
        let counting = write_exec(
            dir.path(),
            "gh-counting.sh",
            &format!(
                r#"echo ran >> '{}'; echo '{{"labels":[{{"name":"loom:issue"}}],"body":""}}'"#,
                ran.display()
            ),
        );
        assert_eq!(read_claim_labels(&counting, dir.path(), 42), LabelLeg::Clean);
        assert!(ran.is_file(), "the stub itself executed");
    }

    /// #10886/#16137: the tracker marker — alone on a line, outside a code
    /// fence — is read off the same `gh issue view` snapshot as the labels,
    /// whatever `loom:issue`/`points:N` the tracker has picked up. The
    /// classifier's own matcher decides: quoted, inline and fenced mentions do
    /// not count; surrounding whitespace and CRLF line endings do.
    #[test]
    fn read_claim_labels_refuses_a_tracker_marked_body() {
        let dir = tempdir().unwrap();
        let leg = |name: &str, labels: &str, body: &str| {
            let script = format!(r#"echo '{{"labels":{labels},"body":"{body}"}}'"#);
            let gh = write_exec(dir.path(), name, &script);
            read_claim_labels(&gh, dir.path(), 42)
        };
        let issue = r#"[{"name":"loom:issue"}]"#;
        let points = r#"[{"name":"loom:issue"},{"name":"points:1"}]"#;
        // The standalone marker, with and without a points label.
        assert_eq!(leg("gh-tracker.sh", issue, "<!-- loom:tracker -->"), LabelLeg::Tracker);
        assert_eq!(leg("gh-tracker-points.sh", points, "<!-- loom:tracker -->"), LabelLeg::Tracker);
        // The hub shape (prose, then the marker), padded, and CRLF.
        assert_eq!(
            leg("gh-hub.sh", issue, r"Track the gap.\n<!-- loom:tracker -->\n- [ ] #1"),
            LabelLeg::Tracker
        );
        assert_eq!(leg("gh-padded.sh", issue, "  <!-- loom:tracker -->  "), LabelLeg::Tracker);
        assert_eq!(leg("gh-crlf.sh", issue, r"x\r\n<!-- loom:tracker -->\r\n"), LabelLeg::Tracker);
        // An owned claim label cannot hide it.
        let owned = write_exec(
            dir.path(),
            "gh-owned-tracker.sh",
            r#"echo '{"labels":[{"name":"loom:issue"},{"name":"loom:building"}],"body":"<!-- loom:tracker -->"}'"#,
        );
        assert_eq!(read_claim_labels_for(&owned, dir.path(), 42, true), LabelLeg::Tracker);
        // Quoted, inline and fenced mentions do not count.
        assert_eq!(leg("gh-quoted.sh", issue, "> <!-- loom:tracker -->"), LabelLeg::Clean);
        assert_eq!(leg("gh-inline.sh", issue, "see <!-- loom:tracker --> inline"), LabelLeg::Clean);
        assert_eq!(leg("gh-fenced.sh", issue, r"```\n<!-- loom:tracker -->\n```"), LabelLeg::Clean);
        // A null body is an empty one, not an unreadable one.
        let null_body = write_exec(
            dir.path(),
            "gh-null-body.sh",
            r#"echo '{"labels":[{"name":"loom:issue"}],"body":null}'"#,
        );
        assert_eq!(read_claim_labels(&null_body, dir.path(), 42), LabelLeg::Clean);
        // No readable body: an incomplete answer fails closed — never the
        // all-clear.
        let no_body = write_exec(
            dir.path(),
            "gh-no-body.sh",
            r#"echo '{"labels":[{"name":"loom:issue"}],"body":7}'"#,
        );
        assert_eq!(read_claim_labels(&no_body, dir.path(), 42), LabelLeg::Unknown);
        // A label that refuses harder still wins over the marker.
        assert_eq!(
            leg("gh-frozen-tracker.sh", r#"[{"name":"loom:frozen"}]"#, "<!-- loom:tracker -->"),
            LabelLeg::Frozen
        );
        assert_eq!(
            leg(
                "gh-operator-tracker.sh",
                r#"[{"name":"loom:operator"}]"#,
                "<!-- loom:tracker -->"
            ),
            LabelLeg::OperatorHold
        );
    }

    /// The marker outranks a claim label, owned or not, and `loom:triage`;
    /// `Frozen` and `OperatorHold` outrank it. Without the marker the label
    /// reading is unchanged. Pure.
    #[test]
    fn classify_with_body_ranks_the_marker_between_holds_and_claims() {
        let labels = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let marker = Some("<!-- loom:tracker -->");
        for (names, owned) in [
            (vec!["loom:issue"], false),
            (vec!["loom:issue", "points:1"], false),
            (vec!["loom:building"], false),
            (vec!["loom:building"], true),
            (vec!["loom:triage", "loom:building"], true),
        ] {
            assert_eq!(
                classify_claim_labels_with_body(&labels(&names), owned, marker),
                LabelLeg::Tracker,
                "{names:?} owned={owned}"
            );
        }
        assert_eq!(
            classify_claim_labels_with_body(&labels(&["loom:frozen"]), false, marker),
            LabelLeg::Frozen
        );
        assert_eq!(
            classify_claim_labels_with_body(&labels(&["loom:operator"]), false, marker),
            LabelLeg::OperatorHold
        );
        assert_eq!(
            classify_claim_labels_with_body(
                &labels(&["loom:issue", "points:1"]),
                false,
                Some("see <!-- loom:tracker --> inline")
            ),
            LabelLeg::Clean
        );
        assert_eq!(
            classify_claim_labels_with_body(&labels(&["loom:building"]), false, None),
            LabelLeg::Claimed(vec!["loom:building".to_string()])
        );
        assert_eq!(
            classify_claim_labels_with_body(&labels(&["loom:triage"]), false, None),
            LabelLeg::AwaitingCurator
        );
    }

    fn claim_label_fallback(
        directory: &Path,
        diagnostic: &str,
        rest_reply: &str,
        claim_owned: bool,
    ) -> LabelLeg {
        let script = format!(
            r#"case "$1 $2" in
  "issue view") printf '%s\n' '{diagnostic}' >&2; exit 1 ;;
  "api repos/{{owner}}/{{repo}}/issues/42") printf '%s\n' '{rest_reply}' ;;
  *) exit 76 ;;
esac"#,
        );
        let gh = write_exec(directory, "gh-label-fallback.sh", &script);
        read_claim_labels_for(&gh, directory, 42, claim_owned)
    }

    const GRAPHQL_EXHAUSTED: &str =
        "GraphQL: API rate limit already exceeded for installation ID 1";

    #[test]
    fn exhausted_graphql_labels_use_the_same_claim_predicates_via_rest() {
        let dir = tempdir().unwrap();
        let rest = |payload: &str, owned| {
            claim_label_fallback(dir.path(), GRAPHQL_EXHAUSTED, payload, owned)
        };
        for (payload, expected) in [
            (
                r#"{"number":42,"state":"open","labels":[],"pull_request":{}}"#,
                LabelLeg::IsPullRequest,
            ),
            (r#"{"number":42,"state":"closed","labels":[]}"#, LabelLeg::Closed),
            (
                r#"{"number":42,"state":"open","labels":[{"name":"loom:frozen"}],"body":"<!-- loom:tracker -->"}"#,
                LabelLeg::Frozen,
            ),
            (
                r#"{"number":42,"state":"open","labels":[{"name":"loom:operator"}],"body":""}"#,
                LabelLeg::OperatorHold,
            ),
            (
                r#"{"number":42,"state":"open","labels":[{"name":"loom:triage"}],"body":""}"#,
                LabelLeg::AwaitingCurator,
            ),
            (r#"{"number":42,"state":"open","labels":[],"body":""}"#, LabelLeg::Clean),
            // #10886: the marker alone on a line is TRACKER on the REST path
            // too, whatever `loom:issue`/`points:N` the tracker has picked up.
            (
                r#"{"number":42,"state":"open","labels":[{"name":"loom:issue"}],"body":"Tracker.\n<!-- loom:tracker -->\n"}"#,
                LabelLeg::Tracker,
            ),
            (
                r#"{"number":42,"state":"open","labels":[{"name":"loom:issue"},{"name":"points:1"}],"body":"<!-- loom:tracker -->"}"#,
                LabelLeg::Tracker,
            ),
        ] {
            assert_eq!(rest(payload, false), expected);
        }
        for label in ["loom:building", "loom:reviewing", "loom:treating"] {
            let payload = format!(
                r#"{{"number":42,"state":"open","labels":[{{"name":"{label}"}}],"body":""}}"#
            );
            assert_eq!(rest(&payload, false), LabelLeg::Claimed(vec![label.into()]));
        }
        assert_eq!(
            rest(
                r#"{"number":42,"state":"open","labels":[{"name":"loom:building"},{"name":"loom:triage"}],"body":""}"#,
                true
            ),
            LabelLeg::AwaitingCurator
        );
    }

    #[test]
    fn rest_labels_refuse_unreadable_or_incomplete_answers() {
        let dir = tempdir().unwrap();
        for payload in [
            "not json",
            r#"{"number":43,"state":"open","labels":[]}"#,
            r#"{"number":42,"labels":[]}"#,
            r#"{"number":42,"state":"open","labels":[{}]}"#,
            r#"{"number":42,"state":"open","labels":[],"pull_request":false}"#,
            // #10886: a snapshot with no readable `body` cannot say the
            // tracker marker is absent — incomplete, not clean.
            r#"{"number":42,"state":"open","labels":[]}"#,
            r#"{"number":42,"state":"open","labels":[],"body":42}"#,
            r#"{"number":42,"state":"open","labels":[],"body":["<!-- loom:tracker -->"]}"#,
        ] {
            assert_eq!(
                claim_label_fallback(dir.path(), GRAPHQL_EXHAUSTED, payload, false),
                LabelLeg::Unknown
            );
        }
        let gh = write_exec(
            dir.path(),
            "gh-both-limited.sh",
            r#"case "$1" in
  issue) echo 'GraphQL: API rate limit exceeded' >&2 ;;
  *) printf '%s\n' '{"number":42,"state":"open","labels":[]}'
     echo 'HTTP 403: API rate limit exceeded' >&2 ;;
esac
exit 1"#,
        );
        assert_eq!(read_claim_labels(&gh, dir.path(), 42), LabelLeg::Unknown);
    }

    #[test]
    fn permissions_and_secondary_limits_do_not_try_label_fallback() {
        let dir = tempdir().unwrap();
        for diagnostic in [
            "HTTP 403: Resource not accessible by integration",
            "GraphQL: You have exceeded a secondary rate limit",
        ] {
            assert_eq!(
                claim_label_fallback(
                    dir.path(),
                    diagnostic,
                    r#"{"number":42,"state":"open","labels":[]}"#,
                    false,
                ),
                LabelLeg::Unknown
            );
        }
    }

    #[test]
    fn read_freshest_live_lease_distinguishes_held_none_and_read_failed() {
        let dir = tempdir().unwrap();
        let now = DateTime::parse_from_rfc3339("2026-09-30T04:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let fleet = crate::comment_trust::records::TEST_FLEET_AUTHOR;
        let ts = "2026-09-30T03:58:00Z"; // 2 minutes old — fresh at the 15m TTL

        let held = write_exec(
            dir.path(),
            "gh-held.sh",
            &format!(
                r#"echo '{{"updated_at":"{ts}","body":"<!-- loom:lease host=h1 sweep=s1 -->",{fleet}}}'"#
            ),
        );
        assert_eq!(
            read_freshest_live_lease(&held, dir.path(), 1, now, 15.0),
            LeaseLeg::Held {
                host: "h1".to_string(),
                sweep_id: "s1".to_string()
            }
        );

        // An UNTRUSTED author's lease reads as absent (#9548): the row
        // carries no author fields, so the trust filter drops it.
        let untrusted = write_exec(
            dir.path(),
            "gh-untrusted.sh",
            &format!(
                r#"echo '{{"updated_at":"{ts}","body":"<!-- loom:lease host=h2 sweep=s2 -->"}}'"#
            ),
        );
        assert_eq!(
            read_freshest_live_lease(&untrusted, dir.path(), 1, now, 15.0),
            LeaseLeg::NoneFresh
        );

        let empty = write_exec(dir.path(), "gh-empty.sh", "exit 0");
        assert_eq!(read_freshest_live_lease(&empty, dir.path(), 1, now, 15.0), LeaseLeg::NoneFresh);

        let failing = write_exec(dir.path(), "gh-fail.sh", "echo 'transient' >&2\nexit 1");
        assert_eq!(
            read_freshest_live_lease(&failing, dir.path(), 1, now, 15.0),
            LeaseLeg::ReadFailed
        );
    }

    #[test]
    fn remote_branch_leg_uses_ls_remote_heads_origin() {
        let dir = tempdir().unwrap();

        let exists =
            write_exec(dir.path(), "git-exists.sh", r#"echo "aef1c2 refs/heads/feature/issue-42""#);
        assert_eq!(remote_branch_leg(&exists, dir.path(), 42), BranchLeg::Exists);

        let absent = write_exec(dir.path(), "git-absent.sh", "true");
        assert_eq!(remote_branch_leg(&absent, dir.path(), 42), BranchLeg::Absent);

        let failing = write_exec(dir.path(), "git-fail.sh", "echo 'no network' >&2\nexit 128");
        assert_eq!(remote_branch_leg(&failing, dir.path(), 42), BranchLeg::ProbeFailed);
    }

    #[test]
    fn remote_branch_leg_waits_out_a_fixture_still_open_for_writing() {
        let dir = tempdir().unwrap();
        let exists =
            write_exec(dir.path(), "git-busy.sh", r#"echo "aef1c2 refs/heads/feature/issue-42""#);
        let writer = std::fs::OpenOptions::new()
            .write(true)
            .open(&exists)
            .unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(250));
            drop(writer);
        });
        crate::exec_test_support::reset_refused_execs();

        let leg = remote_branch_leg(&exists, dir.path(), 42);
        releaser.join().unwrap();

        assert_eq!(leg, BranchLeg::Exists);
        assert!(
            crate::exec_test_support::take_refused_execs() >= 1,
            "the exec was never refused, so no wait was exercised"
        );
    }
}
