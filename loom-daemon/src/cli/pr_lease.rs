//! `loom-daemon lease pr …` — role-keyed leases for the PR-phase claims
//! (`loom:treating` for Doctor, `loom:reviewing` for Judge), #9401.
//!
//! ## The gap this closes
//!
//! An issue claim (`loom:building`) has had a liveness lease since Epic #6165:
//! a `<!-- loom:lease … -->` comment published at claim time, ordered on its
//! forge-assigned comment `id` (claim-then-verify-order, #6287), renewed while
//! the claimant works (#6180) and fenced before every push (#6309). The two
//! PR-phase claims had none of it. They were a bare label, and adding a label
//! that is already present is a silent no-op, so two Doctors can each believe
//! they "took" `loom:treating`. Observed twice: two in-session sweeps' Doctors
//! sharing one worktree (#9401's body), and two daemon-dispatched Doctors
//! working one review for ~20 minutes until one force-pushed over the other
//! (#9401's 2026-10-11 comment).
//!
//! ## What this is
//!
//! The same lease semantics, keyed by role so a Doctor's lease and a Judge's
//! lease on one PR never contend:
//!
//! ```text
//! <!-- loom:pr-lease role=<doctor|judge> host=<host-id> sweep=<sweep-id> -->
//! ```
//!
//! - **claim** publishes a lease and runs claim-then-verify-order on comment
//!   `id`: among this role's *live* leases the earliest wins. A live lease is
//!   one whose `updated_at` is inside the lease TTL (`LOOM_LEASE_TTL_MINUTES`,
//!   default 15 — the reclamation and fence TTL) and whose identity has not
//!   posted a later yield record. The TTL is the episode window: a finished
//!   claim is released or ages out, so history never outranks a live claim.
//!   A loser posts a `loom:pr-lease-yield` record and exits 4 before the
//!   caller has touched a worktree or a label.
//! - **fence** is the pre-push / pre-verdict check: still the earliest live
//!   lease of this role?
//! - **release** stops the renewer and rewrites the lease's marker to
//!   `loom:pr-lease-released`, which frees the claim immediately. A pass
//!   that left the PR where its lease found it also writes a no-change
//!   record on that marker — a Judge's no-verdict record (#11855), a
//!   Doctor's when it did not push (#15967) — and the
//!   record that brings the PR's count at its head to the limit holds the PR
//!   for the operator (`Ctx::no_change_hold`). A Judge's `--skip-reason
//!   ci-pending` release on a head that only unreplaced `cancelled` checks
//!   hold spends that head's one rerun, and parks the PR once the rerun is
//!   spent (#17037, `cancelled_ci.rs`).
//! - **reap** (hidden) is `release` on a dead claimant's behalf: the role
//!   runner runs it for every lease a run it terminated at the timeout
//!   ceiling still held (#11931, `crate::pr_lease_reap`). A Judge's or a
//!   Doctor's reap records the no-change pass whatever the CI state. A
//!   Champion merge step's reap records that step's own `CHAMPION-STEP`
//!   outcome when its log has one, and why the daemon released (#17033).
//! - **check** reports [`ClaimState`] (`free`, `held-self`, `held-peer`,
//!   `unknown`) — the PR-phase shape of #11118's proposed `claim_state(item)`.
//! - **backstop-clear** (operator, #15096) releases Judge no-verdict
//!   backstop holds without a push or a label change, by rewriting each
//!   trusted in-window record to `verdict=cleared` — a token no hold reader
//!   counts — and lifts the per-head bound's own hold with them
//!   (`cli/pr_lease/backstop.rs`).
//!
//! The label stays the caller's to write, **after** a won claim: the label is
//! a projection of the lease, not the evidence (#11118).
//!
//! ## Why a new marker family rather than `loom:lease`
//!
//! Every `loom:lease host=` reader (`sweep-lease-{publish,fence,renew}.sh`,
//! the reclaimer, dispatch ordering, check-claim, co-occupancy) assumes one
//! claim per number: a Judge's lease would read as a peer to a Doctor's.
//! Teaching all of them a role is a cross-cutting change to the issue path;
//! a separate prefix none of them matches keeps the issue path byte-for-byte
//! unchanged.
//!
//! ## Fail-open and fail-closed
//!
//! Every write (lease, yield, release, renewal) names the `owner/repo`
//! `write_scope::may_write_from` vetted (#9548); a refused target means
//! `claim` exits 5 and writes nothing.
//!
//! Before anything is written, an unreadable lease list is `unknown` and
//! claim refuses (exit 5): an unknown claim state is never "free" (#11118).
//! After this claimant's own lease is on the forge, an unverifiable ordering
//! proceeds, like the issue path (#6287): the lease is there for every peer
//! to see. `fence` fails open on an unreadable list, like
//! `sweep-lease-fence.sh` (#6309). Gitea has no `gh api` comments path, so
//! every verb is a no-op there (exit 0) and the label claim works as before.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::comment_trust::{records::AUTHOR_JQ, TrustPolicy};
use crate::forge_call_stats::{ops, ForgeOp};
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
use crate::sweep_registry::step_lease_owner::{
    parse_role_lease_rows, role_lease_fields, RoleLeaseFields, RoleLeaseKind, RoleLeaseRow,
};
use crate::verdict_gate::independent::{dispatch_identity, Reviewer, SecondReviewDebt};
use anyhow::Result;
use chrono::{DateTime, Utc};

pub(crate) mod activity;
pub(crate) mod backstop;
mod cancelled_ci;
pub(crate) mod renew;

/// First-line prefix of a live PR lease record.
pub(crate) use crate::sweep_registry::step_lease_owner::ROLE_LEASE_PREFIX as LEASE_PREFIX;
/// First-line prefix of a tie-break loser's standdown record.
pub(crate) use crate::sweep_registry::step_lease_owner::ROLE_YIELD_PREFIX as YIELD_PREFIX;
/// The one-line `release`/`reap` summary. A release that patched nothing
/// because this identity's own rows already carry the released marker (the
/// verdict step released first) says so, rather than "released 0" (#14392);
/// no own row at all keeps the plain zero count.
fn release_summary(verb: &str, released: usize, already_released: usize, stopped: usize) -> String {
    if released == 0 && already_released > 0 {
        format!(
            "already released ({already_released} lease comment(s)); stopped {stopped} renewer(s)"
        )
    } else {
        format!("{verb} {released} lease comment(s); stopped {stopped} renewer(s)")
    }
}

/// First-line prefix a released lease's marker is rewritten to.
pub(crate) use crate::sweep_registry::step_lease_owner::ROLE_RELEASED_PREFIX as RELEASED_PREFIX;
/// The common prefix all three share — the read's `--jq` pre-filter.
const FAMILY_PREFIX: &str = "<!-- loom:pr-lease";

/// Claim held (won, or re-attached to this claimant's own live lease); fence
/// passed.
pub(crate) const EXIT_HELD: i32 = 0;
/// The lease list could not be read before anything was written. Not `2`:
/// clap exits 2 on an unknown subcommand, which is how an older
/// `loom-daemon` without `lease pr` answers, and the role prompts read that
/// as "claim by label alone, as before".
pub(crate) const EXIT_UNVERIFIED: i32 = 5;
/// fence: this claimant's own lease is no longer live (aged out or yielded).
pub(crate) const EXIT_EXPIRED: i32 = 3;
/// A peer holds the earliest live lease of this role.
pub(crate) const EXIT_PEER: i32 = 4;
/// release: nothing matched this identity, but this host holds a live lease
/// of the role under another sweep id (a release that omitted the claim's
/// `--watch-pid`/`--sweep-id`, #13132). The lease is untouched.
pub(crate) const EXIT_MISMATCH: i32 = 8;

/// The number of disposable dead records kept per host when a claim prunes
/// (#13245). Confirmed no-change records are retained for the per-head bound.
pub(crate) const KEEP_DEAD_RECORDS: usize = 3;

const UNKNOWN_SWEEP: &str = "pr-lease-unknown";

/// Bounded read retries (mirrors `LEASE_ORDER_OWN_COMMENT_MAX_ATTEMPTS`).
const READ_ATTEMPTS: u32 = 3;
const READ_RETRY_DELAY: Duration = Duration::from_millis(300);
/// Confirmation re-reads once this claimant looks earliest (#6951's shape:
/// give a slower-propagating peer comment time to appear).
const CONFIRM_ATTEMPTS: u32 = 2;
const CONFIRM_DELAY: Duration = Duration::from_millis(500);
/// A `--step` claim's extra read-backs once [`READ_ATTEMPTS`] left its
/// ordering [`Ordering::Unverified`] (#12252): one more read after each
/// pause. The pauses back off past a throttled read's burst while staying a
/// small part of the step engine's claim deadline (`CLAIM_TIMEOUT`, 150 s).
const STEP_VERIFY_BACKOFF: &[Duration] = &[Duration::from_secs(2), Duration::from_secs(5)];
/// Per-call deadline for every `gh` call here.
const GH_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a deferred lease comment's writer (#17576) waits at the captain
/// for its permit in one attempt: two renewals' worth, so a hold's default
/// length is sat out by one attempt, and a longer one by a few. The daemon's
/// writer runs each attempt under [`DEFERRED_WRITE_TIMEOUT`] and asks again.
pub(crate) const DEFERRED_PERMIT_WAIT: Duration = Duration::from_secs(120);

/// The deadline of one deferred write attempt: the permit's wait, then the
/// bounded reads and the post ([`GH_TIMEOUT`] each).
pub(crate) const DEFERRED_WRITE_TIMEOUT: Duration = Duration::from_secs(120 + 150);

/// The role a lease is keyed by: the PR-phase roles (#9401), and the step
/// claims that have no issue-path lease (#11898): Curator on an issue, and
/// Champion (promotion on an issue, merge on a PR).
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Role {
    Doctor,
    Judge,
    Curator,
    Champion,
}

impl Role {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Doctor => "doctor",
            Self::Judge => "judge",
            Self::Curator => "curator",
            Self::Champion => "champion",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "doctor" => Some(Self::Doctor),
            "judge" => Some(Self::Judge),
            "curator" => Some(Self::Curator),
            "champion" => Some(Self::Champion),
            _ => None,
        }
    }

    /// The step a lease of this role names when the caller gave none:
    /// Champion's default is the merge step (`lease pr` on a PR, #11898).
    fn default_step(self) -> Option<StepRole> {
        match self {
            Self::Champion => Some(StepRole::ChampionMerge),
            Self::Doctor | Self::Judge | Self::Curator => None,
        }
    }
}

use crate::step_role::StepRole;

/// Who holds a lease: the role plus the same `(host, sweep)` pair issue
/// leases use (`host` is the published, opaque-by-default id, #6322), and the
/// step the lease claims for (#11898), when it names one.
///
/// **Ownership is `(role, host, sweep)`.** `step` is metadata: equality
/// ignores it, so one session's claim, fence, release and reap all find its
/// own lease whether or not each call passed `--step`, and whichever step it
/// named (a Champion that claimed `--step champion_promote` and releases with
/// plain `--role champion` still releases its own lease).
#[derive(Clone, Debug)]
pub(crate) struct Identity {
    pub(crate) role: Role,
    pub(crate) host: String,
    pub(crate) sweep: String,
    /// Additive `step=<step>` token after `sweep=` (#11898). Older readers
    /// read the first three tokens only.
    pub(crate) step: Option<StepRole>,
    /// Additive `runtime=<runtime>` token after `step=` (#16709): the runtime
    /// the daemon admitted for the step it pre-claimed this lease for. Only
    /// the step engine's pre-claim writes it (the hidden `--runtime` flag);
    /// a re-attach and every renewal keep the row's own, and a release
    /// rewrites the marker from the parsed row, so it survives the lease's
    /// whole life. Metadata like `step`: equality ignores it.
    pub(crate) runtime: Option<String>,
}

impl PartialEq for Identity {
    fn eq(&self, other: &Self) -> bool {
        self.role == other.role && self.host == other.host && self.sweep == other.sweep
    }
}

impl Eq for Identity {}

impl Identity {
    /// An identity for `role`, with `step` (or the role's default step).
    ///
    /// # Errors
    /// `step` belongs to another role (`--role judge --step curator`).
    pub(crate) fn new(
        role: Role,
        host: String,
        sweep: String,
        step: Option<StepRole>,
    ) -> Result<Self, String> {
        let step = step.or(role.default_step());
        if let Some(step) = step {
            if step.role_name() != role.as_str() {
                return Err(format!("step `{step}` is not a `{}` step", role.as_str()));
            }
        }
        Ok(Self {
            role,
            host,
            sweep,
            step,
            runtime: None,
        })
    }

    /// This identity, recording `runtime` on its marker (#16709). A value
    /// that is not a plain runtime token is dropped, never written.
    #[must_use]
    pub(crate) fn with_runtime(mut self, runtime: Option<&str>) -> Self {
        self.runtime = runtime.and_then(|r| crate::verdict_gate::independent::token(Some(r)));
        self
    }

    /// The claim label this lease backs: the role's, or for Champion the
    /// step's (`loom:evaluating` for a promotion, none for a merge).
    pub(crate) fn claim_label(&self) -> Option<&'static str> {
        match self.role {
            Role::Doctor => Some("loom:treating"),
            Role::Judge => Some("loom:reviewing"),
            Role::Curator => Some("loom:curating"),
            Role::Champion => self.step.and_then(StepRole::claim_label),
        }
    }

    /// [`Self::claim_label`] for prose.
    pub(crate) fn claim_label_text(&self) -> &'static str {
        self.claim_label()
            .unwrap_or("(no label: the lease is the claim)")
    }

    fn fields(&self) -> String {
        let step = self.step.map(|s| format!(" step={s}")).unwrap_or_default();
        // `runtime=` is read only after `step=` (`parse_record`).
        let runtime = self
            .runtime
            .as_deref()
            .filter(|_| self.step.is_some())
            .map(|r| format!(" runtime={r}"))
            .unwrap_or_default();
        format!("{} host={} sweep={}{step}{runtime}", self.role.as_str(), self.host, self.sweep)
    }

    #[cfg(test)]
    pub(crate) fn lease_marker(&self) -> String {
        self.lease_marker_at(None)
    }

    /// The lease marker, carrying the head a Doctor or Judge claim found
    /// ([`lease_head`], #15967, #17488). Identity parsing ignores this token.
    pub(crate) fn lease_marker_at(&self, head: Option<&str>) -> String {
        let head = head.map(|h| format!(" head={h}")).unwrap_or_default();
        format!("{LEASE_PREFIX}{}{head} -->", self.fields())
    }

    #[cfg(test)]
    pub(crate) fn released_marker(&self) -> String {
        self.released_marker_with("")
    }

    /// The released marker with `extra` fields (leading space) after the
    /// identity — the Judge no-verdict record, #11855. Readers of the
    /// identity read only the first three tokens.
    pub(crate) fn released_marker_with(&self, extra: &str) -> String {
        format!("{RELEASED_PREFIX}{}{extra} -->", self.fields())
    }

    pub(crate) fn yield_marker(&self, winner: &Identity) -> String {
        format!(
            "{YIELD_PREFIX}{} earliest_host={} earliest_sweep={} -->",
            self.fields(),
            winner.host,
            winner.sweep
        )
    }
}

/// What one comment's first line says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Record {
    Lease(Identity),
    Yield(Identity),
    Released(Identity),
}

/// Parse a comment body's first line: the family's shared required tokens
/// ([`role_lease_fields`]) with the role checked against [`Role`] and the
/// optional `step=` fourth token read (#11898). Anything else in that
/// position (a yield's `earliest_host=`, a release's backstop fields) is
/// not a step, and nothing past `-->` ever is read. Pure.
pub(crate) fn parse_record(body: &str) -> Option<Record> {
    let RoleLeaseFields {
        kind,
        role,
        host,
        sweep,
        mut rest,
    } = role_lease_fields(body)?;
    let step = rest
        .next()
        .and_then(|t| t.strip_prefix("step="))
        .and_then(|s| s.parse().ok());
    // #16709: `runtime=` follows `step=` only (a daemon step's pre-claim).
    let runtime = step.and_then(|_| {
        rest.next()
            .and_then(|t| t.strip_prefix("runtime="))
            .and_then(|r| crate::verdict_gate::independent::token(Some(r)))
    });
    let who = Identity {
        role: Role::parse(role)?,
        host: host.to_string(),
        sweep: sweep.to_string(),
        step,
        runtime,
    };
    Some(match kind {
        RoleLeaseKind::Lease => Record::Lease(who),
        RoleLeaseKind::Yield => Record::Yield(who),
        RoleLeaseKind::Released => Record::Released(who),
    })
}

/// The identity a lease row records, `step=` and `runtime=` included
/// (#16709): a re-attach's renewer keeps both, so a session's re-claim of the
/// lease its daemon pre-claimed never strips the daemon's record.
fn own_record(row: Option<&RoleLeaseRow>) -> Option<Identity> {
    match parse_record(&row?.body)? {
        Record::Lease(who) | Record::Released(who) | Record::Yield(who) => Some(who),
    }
}

/// The head a live lease recorded at its claim (`head=<sha>` on the marker's
/// first line, #15967, #17488); `None` for a marker without the token or a
/// non-hex value. The released record keeps its own `head=` as the
/// no-change record.
pub(crate) fn lease_head(body: &str) -> Option<String> {
    let rest = body
        .lines()
        .next()?
        .strip_prefix(LEASE_PREFIX)?
        .trim_end()
        .strip_suffix("-->")?;
    let head = rest
        .split_whitespace()
        .find_map(|t| t.strip_prefix("head="))
        .filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))?;
    Some(head.to_ascii_lowercase())
}

/// The one row that can record this pass at `head`. An expired and a
/// reacquired lease can both need release. Prefer a pinned row with the
/// dispatch runtime, then the earliest claim. A pass already recorded at
/// this head needs only lease cleanup.
fn release_record_row(rows: &[RoleLeaseRow], me: &Identity, head: &str) -> Option<u64> {
    let mut candidate = None;
    for row in rows {
        match parse_record(&row.body) {
            Some(Record::Lease(who)) if who == *me => {
                let pin = lease_head(&row.body);
                if pin
                    .as_deref()
                    .is_none_or(|sha| sha.eq_ignore_ascii_case(head))
                {
                    let order = (pin.is_some(), who.runtime.is_some(), std::cmp::Reverse(row.id));
                    candidate = candidate.max(Some(order));
                }
            }
            Some(Record::Released(who))
                if who == *me
                    && me.sweep != UNKNOWN_SWEEP
                    && crate::judge_backstop::parse(&row.body).is_some_and(|pass| {
                        pass.refused.is_none() && pass.head.eq_ignore_ascii_case(head)
                    }) =>
            {
                return None;
            }
            _ => {}
        }
    }
    candidate.map(|(_, _, id)| id.0)
}

/// A live lease: in-TTL by its forge `updated_at`, not followed by a yield
/// record from the same identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveLease {
    pub(crate) id: u64,
    pub(crate) holder: Identity,
}

/// Every live lease of `role`, earliest comment `id` first. Pure.
pub(crate) fn live_leases(
    rows: &[RoleLeaseRow],
    role: Role,
    now: DateTime<Utc>,
    ttl: chrono::Duration,
) -> Vec<LiveLease> {
    let yields: Vec<(u64, Identity)> = rows
        .iter()
        .filter_map(|r| match parse_record(&r.body)? {
            Record::Yield(who) => Some((r.id, who)),
            _ => None,
        })
        .collect();
    let mut live: Vec<LiveLease> = rows
        .iter()
        .filter(|r| now.signed_duration_since(r.updated_at) < ttl)
        .filter_map(|r| match parse_record(&r.body)? {
            Record::Lease(who) if who.role == role => Some(LiveLease {
                id: r.id,
                holder: who,
            }),
            _ => None,
        })
        .filter(|l| {
            !yields
                .iter()
                .any(|(yid, who)| *yid > l.id && *who == l.holder)
        })
        .collect();
    live.sort_by_key(|l| l.id);
    live
}

/// Comment ids a new claim from `host` may delete (#13245): that host's own
/// dead records beyond the newest `keep`. Dead = released, a lease past `ttl`,
/// or a yield whose identity has no unexpired lease. Live leases, other
/// hosts' records, confirmed no-change passes and the newest `keep` of the
/// remaining dead records are retained. Before deleting a Judge dispatch, keep
/// the bindings of sessions referenced by trusted verdicts, including pending
/// ones. If the thread is unreadable, preserve all potential bindings.
pub(crate) fn prune_candidates(
    rows: &[RoleLeaseRow],
    claimant: &Identity,
    now: DateTime<Utc>,
    ttl: chrono::Duration,
    keep: usize,
    approval_sessions: impl FnOnce() -> Option<std::collections::BTreeSet<String>>,
) -> Vec<u64> {
    let live = |r: &RoleLeaseRow| now.signed_duration_since(r.updated_at) < ttl;
    let parsed: Vec<(&RoleLeaseRow, Record)> = rows
        .iter()
        .filter_map(|r| parse_record(&r.body).map(|rec| (r, rec)))
        .collect();
    let mut dead: Vec<_> = parsed
        .iter()
        .filter(|(r, rec)| match rec {
            Record::Released(who) => {
                who.host == claimant.host
                    && !crate::judge_backstop::parse(&r.body)
                        .is_some_and(|pass| pass.refused.is_none())
            }
            // A reacquiring session can still post its approval after this
            // claim. Its original runtime-bearing row is the dispatch binding.
            Record::Lease(who) => {
                who.host == claimant.host
                    && !live(r)
                    && !(who == claimant && who.role == Role::Judge && who.runtime.is_some())
            }
            Record::Yield(who) => {
                who.host == claimant.host
                    && !parsed
                        .iter()
                        .any(|(l, lrec)| matches!(lrec, Record::Lease(w) if w == who) && live(l))
            }
        })
        .map(|(row, _)| (row.id, dispatch_identity(&row.body).map(|(session, _)| session)))
        .collect();
    if dead.len() <= keep {
        return Vec::new();
    }
    if dead.iter().any(|(_, session)| session.is_some()) {
        let approvals = approval_sessions();
        // Preserve every binding for a referenced session, including duplicates:
        // deleting just one could turn a contradictory dispatch into a valid one.
        dead.retain(|(_, session)| {
            session.is_none_or(|s| {
                approvals
                    .as_ref()
                    .is_some_and(|sessions| !sessions.contains(s))
            })
        });
    }
    dead.sort_unstable_by_key(|(id, _)| *id);
    dead.truncate(dead.len().saturating_sub(keep));
    dead.into_iter().map(|(id, _)| id).collect()
}

/// The PR-phase claim state for one role (#11118's `claim_state(item)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaimState {
    /// No live lease of this role.
    Free,
    /// This claimant holds the earliest live lease.
    HeldBySelf { id: u64 },
    /// A peer holds the earliest live lease.
    HeldByPeer { id: u64, holder: Identity },
    /// The lease list could not be read. Never treated as `Free`.
    Unknown,
}

impl ClaimState {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::HeldBySelf { .. } => "held-self",
            Self::HeldByPeer { .. } => "held-peer",
            Self::Unknown => "unknown",
        }
    }
}

/// Decide [`ClaimState`] for `me` from a read (`None` = read failed). Pure.
pub(crate) fn claim_state(
    rows: Option<&[RoleLeaseRow]>,
    me: &Identity,
    now: DateTime<Utc>,
    ttl: chrono::Duration,
) -> ClaimState {
    let Some(rows) = rows else {
        return ClaimState::Unknown;
    };
    match live_leases(rows, me.role, now, ttl).into_iter().next() {
        None => ClaimState::Free,
        Some(l) if l.holder == *me => ClaimState::HeldBySelf { id: l.id },
        Some(l) => ClaimState::HeldByPeer {
            id: l.id,
            holder: l.holder,
        },
    }
}

/// The pre-push / pre-verdict fence verdict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Fence {
    /// This claimant holds the earliest live lease.
    Pass,
    /// No evidence either way (unreadable list, or this claimant never
    /// leased): proceed, as `sweep-lease-fence.sh` does.
    NoEvidence,
    /// This claimant's lease exists but is no longer live.
    Expired,
    /// A peer holds the earliest live lease of this role.
    Superseded(Identity),
}

/// Fence decision. Pure.
pub(crate) fn fence(
    rows: Option<&[RoleLeaseRow]>,
    me: &Identity,
    now: DateTime<Utc>,
    ttl: chrono::Duration,
) -> Fence {
    let Some(rows) = rows else {
        return Fence::NoEvidence;
    };
    match claim_state(Some(rows), me, now, ttl) {
        ClaimState::HeldBySelf { .. } => Fence::Pass,
        ClaimState::HeldByPeer { holder, .. } => Fence::Superseded(holder),
        ClaimState::Free | ClaimState::Unknown => {
            let leased = rows
                .iter()
                .any(|r| parse_record(&r.body) == Some(Record::Lease(me.clone())));
            if leased {
                Fence::Expired
            } else {
                Fence::NoEvidence
            }
        }
    }
}

/// What the post-write verification concluded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ordering {
    Won,
    Lost(Identity),
    /// Own lease not visible or list unreadable. A stepless claim proceeds
    /// (fail-open, #6287); a `--step` claim refuses (#12252).
    Unverified,
}

pub(crate) fn ordering(state: &ClaimState) -> Ordering {
    match state {
        ClaimState::HeldBySelf { .. } => Ordering::Won,
        ClaimState::HeldByPeer { holder, .. } => Ordering::Lost(holder.clone()),
        ClaimState::Free | ClaimState::Unknown => Ordering::Unverified,
    }
}

// ---------------------------------------------------------------------------
// Identity resolution
// ---------------------------------------------------------------------------

/// The host id every lease-shaped comment publishes (#6322): opaque unless
/// `LOOM_LEASE_PUBLISH_HOSTNAME` opts into the raw name. Same rule as
/// `SweepRegistry::published_host_id`, including its lease-only host chain
/// (`lease_host_identity`, not `host_identity`, #11530).
pub(crate) fn published_host() -> String {
    published_host_from_raw(&crate::sweep_registry::lease_host_identity())
}

/// [`published_host`] for a lease host identity the caller already resolved.
/// A caller that gates on the raw identity (`forge check-claim`, #13998) must
/// derive the published id from that same value: re-resolving the chain could
/// yield a different answer (the `hostname` fork can fail between two calls)
/// and publish a collision-prone id for a host the gate called usable
/// (#14069).
pub(crate) fn published_host_from_raw(raw_host: &str) -> String {
    use crate::sweep_registry::{opaque_host_id, LEASE_PUBLISH_HOSTNAME_ENV};
    let publish_raw = crate::env_flag::env_flag(LEASE_PUBLISH_HOSTNAME_ENV).unwrap_or(false);
    if publish_raw {
        raw_host.to_string()
    } else {
        opaque_host_id(raw_host)
    }
}

/// The sweep half of the identity: `--sweep-id`, else an in-session sweep's
/// `LOOM_SWEEP_RUN_ID`, else a daemon child's `LOOM_TERMINAL_ID`
/// (`daemon-<id>`), else a stable per-session id from `--watch-pid` (the
/// attended shape `lease ensure` uses, #10570), else `pr-lease-unknown`.
/// Every verb resolves it the same way, so a claimant's `fence` and
/// `release` find the lease its `claim` wrote.
pub(crate) fn resolve_sweep(
    explicit: Option<&str>,
    watch_pid: Option<u32>,
    env: impl Fn(&str) -> Option<String>,
) -> String {
    let non_empty = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if let Some(s) = non_empty(explicit.map(str::to_string)) {
        return s;
    }
    if let Some(s) = non_empty(env("LOOM_SWEEP_RUN_ID")) {
        return s;
    }
    if let Some(s) = non_empty(env("LOOM_TERMINAL_ID"))
        .and_then(|t| t.strip_prefix("daemon-").map(str::to_string))
        .filter(|s| !s.is_empty())
    {
        return s;
    }
    watch_pid
        .and_then(|pid| super::lease_ensure::session_sweep_id_from_lookup(pid, &env))
        .unwrap_or_else(|| UNKNOWN_SWEEP.to_string())
}

/// Use the same session identity for a lease verb and a read-only reattachment
/// check. A dispatched step has a sweep override and needs no watched PID.
fn session_watch_pid(sweep_id: Option<&str>, watch_pid: Option<u32>) -> Option<u32> {
    use super::lease_ensure::session::{
        non_empty_env, process_proc_info, resolve_optional_watch_pid_with,
    };
    let env_lookup = |k: &str| std::env::var(k).ok();
    let has_sweep_override = sweep_id.is_some_and(|s| !s.trim().is_empty())
        || non_empty_env(&env_lookup, "LOOM_SWEEP_RUN_ID").is_some()
        || non_empty_env(&env_lookup, "LOOM_TERMINAL_ID")
            .is_some_and(|t| t.starts_with("daemon-") && t.len() > "daemon-".len());
    resolve_optional_watch_pid_with(
        watch_pid,
        std::process::id(),
        !has_sweep_override,
        env_lookup,
        process_proc_info,
    )
}

fn lease_ttl() -> chrono::Duration {
    let minutes = crate::claim_reconciliation::resolve_lease_ttl_minutes();
    chrono::Duration::seconds((minutes * 60.0) as i64)
}

/// Does this Judge own the winning live lease in an already trusted thread?
/// Verdict proof can decide reattachment without a second forge read.
pub(super) fn owns_judge_lease(comments: &[serde_json::Value]) -> bool {
    let sweep = resolve_sweep(None, session_watch_pid(None, None), |k| std::env::var(k).ok());
    if sweep == "pr-lease-unknown" {
        return false;
    }
    let Ok(me) = Identity::new(Role::Judge, published_host(), sweep, None) else {
        return false;
    };
    let rows: Vec<_> = comments
        .iter()
        .filter(|comment| {
            comment
                .get("body")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|body| body.starts_with(FAMILY_PREFIX))
        })
        .filter_map(RoleLeaseRow::from_comment)
        .collect();
    matches!(
        claim_state(Some(&rows), &me, Utc::now(), lease_ttl()),
        ClaimState::HeldBySelf { .. }
    )
}

fn champion_session() -> Option<Identity> {
    let sweep = resolve_sweep(None, session_watch_pid(None, None), |k| std::env::var(k).ok());
    (sweep != UNKNOWN_SWEEP)
        .then(|| Identity::new(Role::Champion, published_host(), sweep, None).ok())
        .flatten()
}

const RESERVATION_SWEEP: &str = "batch-reserve-";

/// A competing individual merge excludes the member. A second publisher
/// observing a reservation in progress must wait for its result instead of
/// aborting the candidate out from under the first publisher.
pub(crate) fn champion_claimed_elsewhere(comments: &[serde_json::Value]) -> Option<bool> {
    let me = champion_session();
    let rows: Vec<_> = comments
        .iter()
        .filter_map(RoleLeaseRow::from_comment)
        .collect();
    let mut claimed = Some(false);
    for lease in live_leases(&rows, Role::Champion, Utc::now(), lease_ttl()) {
        if me.as_ref() == Some(&lease.holder) {
            continue;
        }
        if !lease.holder.sweep.starts_with(RESERVATION_SWEEP) {
            return Some(true);
        }
        claimed = None;
    }
    claimed
}

/// Serialize a batch reservation with individual Champion merges (#17954).
/// A targeted Champion already owns its own PR. Borrow that claim without
/// releasing it. For every other member use a distinct, short-lived lease.
pub(crate) fn with_batch_reservation_lease<T>(
    gh: &Gh,
    pr: u32,
    policy: &TrustPolicy,
    reserve: impl FnOnce() -> T,
) -> Option<T> {
    let sweep = format!("{RESERVATION_SWEEP}{}", uuid::Uuid::new_v4());
    let me = Identity::new(Role::Champion, published_host(), sweep, None).ok()?;
    with_temporary_lease(gh, pr, policy, me, champion_session(), reserve)
}

/// The dispatcher requires positive lease evidence before it reserves or
/// cancels a grant. The interactive fence's no-evidence fallback is unsafe here.
pub(crate) fn doctor_dispatch_owns(gh: &Gh, policy: &TrustPolicy, pr: u32, sweep: &str) -> bool {
    let Ok(me) = Identity::new(Role::Doctor, published_host(), sweep.to_owned(), None) else {
        return false;
    };
    let rows = gh.read_rows(u64::from(pr), policy);
    matches!(
        claim_state(rows.as_deref(), &me, Utc::now(), lease_ttl()),
        ClaimState::HeldBySelf { .. }
    )
}

/// Serialize grant reconciliation with Doctor preclaims on every host. A
/// reconciliation lease has no claim label, renewal or Doctor pass accounting.
pub(crate) fn with_doctor_reconciliation_lease<T>(
    gh: &Gh,
    pr: u32,
    policy: &TrustPolicy,
    reconcile: impl FnOnce() -> T,
) -> Option<T> {
    let sweep = format!("doctor-grant-reconcile-{}", uuid::Uuid::new_v4());
    let me = Identity::new(Role::Doctor, published_host(), sweep, Some(StepRole::Doctor)).ok()?;
    with_temporary_lease(gh, pr, policy, me, None, reconcile)
}

/// Verify the same comment ordering as a dispatched step. Release only the
/// comment created here, including on a lost race or a failed operation.
fn with_temporary_lease<T>(
    gh: &Gh,
    pr: u32,
    policy: &TrustPolicy,
    me: Identity,
    caller: Option<Identity>,
    operation: impl FnOnce() -> T,
) -> Option<T> {
    gh.write_repo.as_ref().ok()?;
    let ctx = Ctx {
        common: Common {
            pr: u64::from(pr),
            role: me.role,
            step: me.step,
            watch_pid: None,
            sweep_id: Some(me.sweep.clone()),
            runtime: None,
            workspace: gh.root.clone(),
            lease_deferred: false,
            write_deferred: false,
        },
        me,
        gh: gh.clone(),
        policy: policy.clone(),
        ttl: lease_ttl(),
        now: Utc::now,
        manage_renewer: false,
        lease_file: None,
        step_verify_backoff: STEP_VERIFY_BACKOFF,
    };
    let rows = gh.read_rows(u64::from(pr), policy)?;
    match ctx.state_of(Some(&rows)) {
        ClaimState::Free => {}
        ClaimState::HeldByPeer { holder, .. } if caller.as_ref() == Some(&holder) => {
            return Some(operation());
        }
        _ => return None,
    }
    let body = lease_body(&ctx.me, u64::from(pr), None, None);
    let id = gh.post_detail(u64::from(pr), &body).ok()?;
    let result = (ctx.verify_claim_order() == Ordering::Won).then(operation);
    let released = format!(
        "{}\n{}",
        ctx.me.released_marker_with(""),
        released_body(&ctx.me, u64::from(pr), None, None),
    );
    if gh.patch(id, &released).is_err() {
        log::warn!("temporary {} lease on PR #{pr} could not be released", ctx.me.role.as_str());
    }
    result
}

/// The stderr warning for a Judge claim that resolved to `pr-lease-unknown`
/// (#13264): `post-verdict.sh` re-checks with `--watch-pid`, resolves a
/// different identity, and sees the Judge's own lease as a peer's (exit 10).
pub(crate) fn unknown_identity_warning(role: Role, sweep: &str) -> Option<&'static str> {
    (role == Role::Judge && sweep == UNKNOWN_SWEEP).then_some(
        "lease pr: warning: this Judge claim has no sweep identity (no --sweep-id, \
         LOOM_SWEEP_RUN_ID or --watch-pid), so post-verdict.sh approvals will refuse it as a \
         peer's lease (exit 10); pass --watch-pid \"${LOOM_AGENT_SESSION_PID:-${CLAUDE_PID:-$PPID}}\" \
         on every call",
    )
}

// ---------------------------------------------------------------------------
// Forge I/O
// ---------------------------------------------------------------------------

/// Where and how `gh` runs; a test injects a stub `bin`.
#[derive(Clone, Debug)]
pub(crate) struct Gh {
    pub(crate) bin: PathBuf,
    pub(crate) root: PathBuf,
    /// The `owner/repo` every write names explicitly, as
    /// [`write_target`] vetted it, or why writing is refused.
    pub(crate) write_repo: Result<String, String>,
}

/// Loom writes only to repositories it manages (#9548): the vetted
/// `owner/repo` for a write from `root`, or why not. Reads are never gated.
pub(crate) fn write_target(root: &Path) -> Result<String, String> {
    match crate::write_scope::may_write_from(root, None) {
        crate::write_scope::Verdict::Allow(nwo) => Ok(nwo),
        crate::write_scope::Verdict::Deny(why) => Err(why),
    }
}

/// Longest failure reason echoed to stderr (#13743).
const REASON_MAX_CHARS: usize = 200;

/// `s` trimmed, control characters replaced by spaces, capped at
/// [`REASON_MAX_CHARS`] (#13743: bounded, redacted diagnostic output).
fn bounded_reason(s: &str) -> String {
    let cleaned: String = s
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if cleaned.chars().count() > REASON_MAX_CHARS {
        let head: String = cleaned.chars().take(REASON_MAX_CHARS).collect();
        format!("{head}…")
    } else {
        cleaned
    }
}

/// The `claim` stand-down line; the cause, when known, is on this same line.
fn unreadable_claim_line(why: Option<&str>) -> String {
    match why {
        Some(why) => {
            format!("could not read this PR's lease records; nothing written — stand down: {why}")
        }
        None => "could not read this PR's lease records; nothing written — stand down".to_string(),
    }
}

/// The stderr line of `lease pr check` when it reports `unknown` (#15105): the
/// bounded cause of the exhausted read, so the first run is diagnosable.
fn unreadable_check_line(why: Option<&str>) -> String {
    match why {
        Some(why) => format!("could not read this PR's lease records (state unknown): {why}"),
        None => "could not read this PR's lease records (state unknown)".to_string(),
    }
}

/// The writer credential directory this process inherited
/// (`GH_CONFIG_DIR`): the daemon resolved it for this claim
/// (`lease_command` sets it from its own per-root registry, or the child
/// inherits the daemon's process-global one), so its `identity.json` sidecar
/// names the effective writer — app and installation ids only, no credential
/// read.
fn writer_dir_from_env() -> Option<PathBuf> {
    std::env::var_os("GH_CONFIG_DIR").map(PathBuf::from)
}

/// Why a lease comment POST failed, with the causes `claim` tells apart
/// (#13746, #17575): a confirmed primary rate limit of the writer the POST
/// ran on, GitHub's content-creation block (its own typed handoff, so the
/// captain learns of it), and everything else (a bounded diagnostic).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PostFailure {
    /// A confirmed primary rate limit of the effective writer.
    WriterLimited(crate::writer_limit::WriterLimited),
    /// A secondary limit that blocked content creation (#17575).
    ContentBlocked(crate::writer_limit::ContentBlock),
    /// Anything else: the bounded failure reason.
    Other(String),
}

impl Gh {
    /// The `owner/repo` a read names explicitly (#13743): the vetted write
    /// target if there is one, else this checkout's `origin`. An untargeted
    /// read (`GhTarget::None` plus a `{owner}/{repo}` placeholder) is shed by
    /// the cwd router whenever it cannot derive the repository, and a shed
    /// read never reaches the forge. `None` only when no slug is derivable.
    fn read_slug(&self) -> Option<String> {
        if let Ok(nwo) = &self.write_repo {
            return Some(nwo.clone());
        }
        let remotes = crate::write_scope::target::read_remotes(&self.root);
        crate::write_scope::target::origin_nwo(&remotes)
    }

    fn inv(&self, op: &'static str, intent: AccessIntent, fop: ForgeOp) -> GhInvocation {
        self.inv_at(op, intent, fop, GhTarget::None)
    }

    fn inv_at(
        &self,
        op: &'static str,
        intent: AccessIntent,
        fop: ForgeOp,
        target: GhTarget,
    ) -> GhInvocation {
        GhInvocation::new(Operation::new(op), intent, target, GH_TIMEOUT)
            .forge_op(fop)
            .program(&self.bin)
            .current_dir(&self.root)
        // Reads are reader-only (#12394, #12584): served by a reader App or
        // the read gateway, or shed (`None`, "no answer"), never the writer.
        // The lease tie-break only trusts a read that shows this host's own
        // lease, and the gateway revalidates every cached answer, so a
        // reader's view of this process's own post is safe to decide on;
        // a read that misses it reads as "not held yet" and is retried.
        // Writes name their repo and always run on the writer.
    }

    /// Trusted lease and no-change hold comments on `pr`; `None` on any failure.
    pub(crate) fn read_rows(&self, pr: u64, policy: &TrustPolicy) -> Option<Vec<RoleLeaseRow>> {
        self.read_rows_why(pr, policy).ok()
    }

    /// [`read_rows`](Self::read_rows), naming why a failed read failed (a
    /// shed, a timeout, or the exit status) so a stand-down is diagnosable.
    pub(crate) fn read_rows_why(
        &self,
        pr: u64,
        policy: &TrustPolicy,
    ) -> Result<Vec<RoleLeaseRow>, String> {
        let jq = format!(
            r#".[] | select(.body != null and (.body | startswith("{FAMILY_PREFIX}") or contains("{HOLD_PREFIX}"))) | {{id: .id, updated_at: .updated_at, body: .body, {AUTHOR_JQ}}}"#,
            HOLD_PREFIX = crate::judge_backstop::HOLD_PREFIX,
        );
        let slug = self.read_slug();
        let target = slug
            .as_deref()
            .and_then(|s| GhTarget::repo(s).ok())
            .unwrap_or(GhTarget::None);
        let repo_path = slug.unwrap_or_else(|| "{owner}/{repo}".to_string());
        let out = self
            .inv_at("pr_lease.comments", AccessIntent::Read, ops::COMMENT_LIST, target)
            .args([
                "api",
                &format!("repos/{repo_path}/issues/{pr}/comments"),
                "--paginate",
                "--jq",
                &jq,
            ])
            .run();
        let out = match out.into_result() {
            Ok(o) if o.status.success() => o,
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                let line = err
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("");
                return Err(format!("gh exited {}: {}", o.status, bounded_reason(line)));
            }
            Err(u) => return Err(bounded_reason(&u.to_string())),
        };
        // #9548/#9631: an untrusted author's marker is prose.
        let trusted = policy.trusted_ndjson(&out.stdout);
        Ok(parse_role_lease_rows(&trusted))
    }

    /// [`read_rows`](Self::read_rows) with the bounded retry.
    pub(crate) fn read_rows_retrying(
        &self,
        pr: u64,
        policy: &TrustPolicy,
    ) -> Option<Vec<RoleLeaseRow>> {
        self.read_rows_retrying_why(pr, policy).ok()
    }

    /// The bounded retry, returning the last attempt's reason on failure so a
    /// caller can put the cause on its own (last) stderr line (#13743):
    /// telemetry keeps only the final non-empty stderr line.
    pub(crate) fn read_rows_retrying_why(
        &self,
        pr: u64,
        policy: &TrustPolicy,
    ) -> Result<Vec<RoleLeaseRow>, String> {
        let mut last = String::new();
        for attempt in 1..=READ_ATTEMPTS {
            match self.read_rows_why(pr, policy) {
                Ok(rows) => return Ok(rows),
                Err(why) => last = why,
            }
            if attempt < READ_ATTEMPTS {
                std::thread::sleep(READ_RETRY_DELAY);
            }
        }
        Err(last)
    }

    /// Post a comment; its forge `id` on success. A failure keeps its cause:
    /// a confirmed rate limit of the writer this POST runs on is
    /// [`PostFailure::WriterLimited`], anything else is a bounded reason.
    pub(crate) fn post(&self, pr: u64, body: &str) -> Option<u64> {
        self.post_detail(pr, body).ok()
    }

    /// [`post`](Self::post) with the failure kept, so `claim` can classify a
    /// writer rate limit (#13746) instead of dropping it through
    /// `ok_output()`.
    pub(crate) fn post_detail(&self, pr: u64, body: &str) -> Result<u64, PostFailure> {
        self.post_with(pr, body, false)
    }

    /// [`post_detail`](Self::post_detail) for the claim's own lease comment
    /// (#17578): its permit was spent on `/v1/claim`, where the gate takes
    /// one before the table grants, so the facade must not ask for it again
    /// — one write, one permit. Every other comment a live lease posts (a
    /// yield, a hold, a Doctor's grant) asks for its own.
    pub(crate) fn post_claim_detail(&self, pr: u64, body: &str) -> Result<u64, PostFailure> {
        self.post_with(pr, body, true)
    }

    fn post_with(&self, pr: u64, body: &str, already_permitted: bool) -> Result<u64, PostFailure> {
        let nwo = self
            .write_repo
            .as_ref()
            .map_err(|_| PostFailure::Other("no vetted write target".to_string()))?;
        let mut inv = self.inv("pr_lease.comment", AccessIntent::Write, ops::COMMENT_CREATE);
        if already_permitted {
            inv = inv.write_already_permitted();
        }
        let out = inv
            .args([
                "api",
                "-X",
                "POST",
                &format!("repos/{nwo}/issues/{pr}/comments"),
                "-f",
                &format!("body={body}"),
                "--jq",
                ".id",
            ])
            .run();
        match out.into_result() {
            Ok(o) if o.status.success() => {
                let stdout = String::from_utf8_lossy(&o.stdout);
                stdout.trim().parse().map_err(|_| {
                    PostFailure::Other(bounded_reason(&format!(
                        "the comment id was not a number ({})",
                        bounded_reason(stdout.trim())
                    )))
                })
            }
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr);
                let line = stderr
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("");
                // #17575: the content-creation block is named as itself, so
                // the daemon tells the captain; it is not a primary limit.
                if let Some(block) = crate::writer_limit::ContentBlock::classify(
                    crate::writer_limit::WriterStage::LeasePost,
                    line,
                ) {
                    return Err(PostFailure::ContentBlocked(block));
                }
                match crate::writer_limit::WriterLimited::classify(
                    crate::writer_limit::WriterStage::LeasePost,
                    None,
                    line,
                ) {
                    Some(limited) => Err(PostFailure::WriterLimited(limited)),
                    None => Err(PostFailure::Other(bounded_reason(line))),
                }
            }
            Err(u) => Err(PostFailure::Other(bounded_reason(&u.to_string()))),
        }
    }

    /// Replace a comment's body. `Err(true)` = the comment is gone (404).
    /// `Err(false)` = anything else, a rate limit (HTTP 403 or 429)
    /// included: retryable, and never a renewal (#16621).
    pub(crate) fn patch(&self, comment_id: u64, body: &str) -> Result<(), bool> {
        let Ok(nwo) = self.write_repo.as_ref() else {
            return Err(false);
        };
        let out = self
            .inv("pr_lease.patch", AccessIntent::Write, ops::COMMENT_EDIT_DELETE)
            .args([
                "api",
                "-X",
                "PATCH",
                &format!("repos/{nwo}/issues/comments/{comment_id}"),
                "-f",
                &format!("body={body}"),
                "--silent",
            ])
            .run();
        match out.into_result() {
            Ok(o) if o.status.success() => Ok(()),
            Ok(o) => Err(String::from_utf8_lossy(&o.stderr).contains("HTTP 404")),
            Err(_) => Err(false),
        }
    }

    /// Delete a comment; best-effort, `false` on any failure (a 404 included).
    pub(crate) fn delete(&self, comment_id: u64) -> bool {
        let Ok(nwo) = self.write_repo.as_ref() else {
            return false;
        };
        self.inv("pr_lease.delete", AccessIntent::Write, ops::COMMENT_EDIT_DELETE)
            .args([
                "api",
                "-X",
                "DELETE",
                &format!("repos/{nwo}/issues/comments/{comment_id}"),
                "--silent",
            ])
            .run()
            .into_result()
            .is_ok_and(|o| o.status.success())
    }

    /// `(open, labels)` for `pr`; `None` when unreadable.
    pub(crate) fn pr_state(&self, pr: u64) -> Option<(bool, Vec<String>)> {
        let out = self
            .inv("pr_lease.pr_state", AccessIntent::Read, ops::ISSUE_VIEW_STATE)
            .args([
                "api",
                &format!("repos/{{owner}}/{{repo}}/issues/{pr}"),
                "--jq",
                "{state: .state, labels: [.labels[].name]}",
            ])
            .run();
        let v: serde_json::Value = serde_json::from_slice(&out.ok_output()?.stdout).ok()?;
        let open = match v.get("state")?.as_str()? {
            "open" => true,
            "closed" => false,
            _ => return None,
        };
        let labels = v
            .get("labels")?
            .as_array()?
            .iter()
            .filter_map(|l| l.as_str().map(str::to_string))
            .collect();
        Some((open, labels))
    }

    /// The single issue `pr`'s body closes (its story), if any.
    fn story_issue(&self, pr: u64) -> Option<u32> {
        let out = self
            .inv("pr_lease.pr_body", AccessIntent::Read, ops::PR_VIEW_STATE)
            .args([
                "api",
                &format!("repos/{{owner}}/{{repo}}/pulls/{pr}"),
                "--jq",
                ".body // \"\"",
            ])
            .run();
        let body = String::from_utf8_lossy(&out.ok_output()?.stdout).to_string();
        match crate::merge_pr::refs::closing_refs(&body).as_slice() {
            [one] => u32::try_from(*one).ok(),
            _ => None,
        }
    }
}

/// The lease comment body. `renewed` adds the line that makes each renewal
/// PATCH change the body (a forge may not advance `updated_at` otherwise).
/// `head` is the claim-time head ([`lease_head`], #15967, #17488): the
/// renewer keeps it on every renewal, so the release can tell whether the
/// PR moved during the pass.
pub(crate) fn lease_body(
    me: &Identity,
    pr: u64,
    renewed: Option<DateTime<Utc>>,
    head: Option<&str>,
) -> String {
    let mut body = format!(
        "{marker}\nPR #{pr}'s `{label}` claim is held by the {role} of sweep `{sweep}` on host \
         `{host}`. This comment is a **PR lease record** (#9401): its liveness signal is its own \
         forge-assigned `updated_at`, renewed while the {role} works and released when it is \
         done. Another {role} that finds this lease live stands down before touching a worktree. \
         See `defaults/docs/lease-record.md` § \"PR-phase leases\".",
        marker = me.lease_marker_at(head),
        label = me.claim_label_text(),
        role = me.role.as_str(),
        sweep = me.sweep,
        host = me.host,
    );
    if let Some(at) = renewed {
        body.push_str(&format!("\n<!-- loom:pr-lease-renewed at={} -->", at.to_rfc3339()));
    }
    body
}

/// The visible prose `release_with` leaves on a row it releases (#14807):
/// the live record's text says the claim "is held", and a human reading the
/// PR must not keep seeing that behind a released marker. A Champion record
/// includes the outcome, stop gate and reap reason available to the operator.
fn released_body(
    holder: &Identity,
    pr: u64,
    reap_reason: Option<&str>,
    champion: Option<&(String, Option<String>)>,
) -> String {
    let mut detail = String::new();
    if let Some((word, gate)) = champion {
        detail = match (word.as_str(), gate) {
            ("none", _) => " The step supplied no outcome.".to_owned(),
            (_, Some(gate)) => format!(" The step reported `{word}` with reason `{gate}`."),
            (_, None) => format!(" The step reported `{word}`."),
        };
        if let Some(reason) = reap_reason {
            detail.push_str(&format!(" The daemon's reap reason was `{reason}`."));
        }
    }
    format!(
        "PR #{pr}'s `{label}` lease for the {role} of sweep `{sweep}` on host `{host}` was {verb}.{detail} \
         This **PR lease record** (#9401) is no longer live. \
         See `defaults/docs/lease-record.md` § \"PR-phase leases\".",
        verb = if reap_reason.is_some() { "reaped" } else { "released" },
        label = holder.claim_label_text(),
        role = holder.role.as_str(),
        sweep = holder.sweep,
        host = holder.host,
    )
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

/// Flags every verb shares.
#[derive(clap::Args, Debug, Clone)]
pub(crate) struct Common {
    /// The pull request.
    #[arg(value_name = "PR")]
    pub(crate) pr: u64,
    /// Which claim: `doctor` (`loom:treating`), `judge` (`loom:reviewing`),
    /// `curator` (`loom:curating`, on an issue) or `champion` (a merge on a
    /// PR, no label; or with `--step champion_promote`, `loom:evaluating` on
    /// an issue), #11898.
    #[arg(long, value_enum)]
    pub(crate) role: Role,
    /// The step this lease claims for (#11898), recorded as `step=<step>` on
    /// the marker: `curator`, `champion_promote`, `champion_merge`, `judge`,
    /// `doctor`. Must belong to `--role`. Champion defaults to
    /// `champion_merge`.
    #[arg(long, value_name = "STEP")]
    pub(crate) step: Option<StepRole>,
    /// The durable session pid, computed by the caller as
    /// `${LOOM_AGENT_SESSION_PID:-${CLAUDE_PID:-$PPID}}` (never `$$`). It
    /// derives the lease identity, and `claim` hands it to the renewer.
    #[arg(long, value_name = "PID")]
    pub(crate) watch_pid: Option<u32>,
    /// Explicit sweep id (default: see `resolve_sweep`).
    #[arg(long)]
    pub(crate) sweep_id: Option<String>,
    /// Internal (#16709): the runtime the step engine admitted for the step
    /// this lease is pre-claimed for, recorded as `runtime=<runtime>` after
    /// `step=`. Only the daemon's step pre-claim and its renewal start pass
    /// it; a session never does. Ignored without `--step`.
    #[arg(long, hide = true, value_name = "RUNTIME")]
    pub(crate) runtime: Option<String>,
    /// Internal (#17576): the step engine's pre-claim for a step that starts
    /// on the captain's grant with its lease comment **deferred** — the
    /// captain's write gate stood. Every check of a claim runs (write scope,
    /// the role's live leases, the Judge backstop, the Doctor activity
    /// guard); nothing is written: exit 0 says the PR is free for this role.
    #[arg(long, hide = true)]
    pub(crate) lease_deferred: bool,
    /// Internal (#17576): write a deferred step's lease comment. The step
    /// already runs; this asks the captain for the write's permit first,
    /// waiting for the fleet's gate, and posts nothing once the step it
    /// names (`--watch-pid`) has ended.
    #[arg(long, hide = true)]
    pub(crate) write_deferred: bool,
    /// Repo checkout to operate in.
    #[arg(long, default_value = ".")]
    pub(crate) workspace: PathBuf,
}

#[derive(clap::Subcommand)]
pub(crate) enum PrLeaseAction {
    /// Publish this role's lease on a PR and run claim-then-verify-order.
    /// Exit 0 = held (add the claim label now); 4 = a peer holds it (a yield
    /// record is posted if this call had written a lease); 5 = the lease list
    /// was unreadable, nothing written (with `--step`, also: the order of
    /// the lease just posted stayed unverifiable, and that lease was
    /// released, #12252); 6 = a Judge held by the no-verdict backstop
    /// (#11855), nothing written; 7 = a Doctor refused because another
    /// actor is active on the PR (a live lease of any other kind, or a
    /// recent push by another login, #12105), nothing written. Stand down
    /// on 4, 5, 6 or 7. Internal (#17576): with `--lease-deferred` every
    /// check runs and nothing is written (exit 0: the PR is free for the
    /// role); with `--write-deferred` the post waits for the captain's write
    /// gate first (5: still closed, or 3: the step it is for has ended).
    Claim(Common),
    /// Pre-push / pre-verdict fence. Exit 0 = proceed; 3 = this claimant's
    /// lease is no longer live; 4 = a peer holds this role's lease.
    Fence(Common),
    /// Stop the renewer and mark this claimant's lease released. Exit 0 =
    /// released, or nothing of this role was live; 8 = nothing matched this
    /// identity but this host holds a live lease of the role under another
    /// sweep id (the claim's `--watch-pid`/`--sweep-id` was omitted; the
    /// output names it), nothing released (#13132).
    Release(ReleaseArgs),
    /// Print `PR_LEASE_STATE=free|held-self|held-peer|held-backstop|unknown|deferred`.
    /// Exit 0 free/held-self/deferred, 4 held-peer (+ holder), 5 unknown, 6 held-backstop.
    /// `deferred` (#17576): this step's lease comment is the daemon's to write.
    /// A Judge backstop hold includes `PR_LEASE_BACKSTOP_UNTIL=<RFC3339>` and,
    /// for a gate-refusal cooldown, `PR_LEASE_BACKSTOP_REFUSED=<token>`.
    Check(Common),
    /// Internal: renew-only (#11906). Re-attach to this claimant's own live
    /// lease and start its renewer; never posts a lease. Exit 0 = attached;
    /// 3 = this claimant holds no live lease (released, reaped or aged out);
    /// 4 = a peer holds this role's lease; 5 = unreadable.
    #[command(hide = true)]
    Attach(Common),
    /// Internal: the detached renewal loop `claim` starts.
    #[command(hide = true)]
    RenewLoop(renew::RenewLoopArgs),
    /// Internal: release a terminated claimant's lease on its behalf (#11931).
    /// The role runner runs it for each lease a timed-out run still held.
    /// Always 0.
    #[command(hide = true)]
    Reap(ReapArgs),
    /// Operator (#15096): release Judge no-verdict backstop holds without a
    /// push or a label change, by rewriting each trusted in-window record on
    /// the PR from `verdict=none` to `verdict=cleared` (which no hold reader
    /// counts). `--pr N` clears one PR; `--all` clears every open
    /// `loom:review-requested` PR `lease pr check --role judge` reports
    /// `held-backstop`. Exit 0 = done (a `BACKSTOP_CLEAR pr=<n> cleared=<k>`
    /// line per PR); 1 = a read, the write target or a rewrite failed.
    BackstopClear(BackstopClearArgs),
}

/// `release`'s arguments: the shared flags plus the pass's own skip reason.
#[derive(clap::Args, Debug, Clone)]
pub(crate) struct ReleaseArgs {
    #[command(flatten)]
    pub(crate) common: Common,
    /// Why this pass stood down without a verdict, as the pass itself saw it
    /// (#11972). `ci-pending` (the head's CI was still running): a Judge's
    /// release writes no no-verdict record if CI has finished since, and
    /// records the pass only if CI is stuck (everything pending past the
    /// exemption window or unstamped). Absent or unknown: the default.
    #[arg(long, value_name = "REASON")]
    pub(crate) skip_reason: Option<String>,
    /// A Champion step's `CHAMPION-STEP` outcome word (#12616), recorded on
    /// the released lease. Absent: recorded as `outcome=none`.
    #[arg(long, value_name = "WORD")]
    pub(crate) outcome: Option<String>,
    /// The gate a non-merging Champion step stopped at (#12715), recorded on
    /// the released lease beside the outcome: a `reason=` token of the
    /// step's `CHAMPION-STEP` line (`facts_unread`, `merge_rc7`, ...).
    #[arg(long, value_name = "TOKEN")]
    pub(crate) reason: Option<String>,
}

/// `reap`'s arguments: the dead claimant's exact identity, as its own
/// `claim` listed it (`crate::pr_lease_reap::Held`).
#[derive(clap::Args, Debug, Clone)]
pub(crate) struct ReapArgs {
    #[arg(value_name = "PR")]
    pub(crate) pr: u64,
    #[arg(long, value_enum)]
    pub(crate) role: Role,
    /// The published host id the lease marker carries.
    #[arg(long)]
    pub(crate) host: String,
    #[arg(long)]
    pub(crate) sweep_id: String,
    /// Why the claimant could not release (the record's `reaped=` field).
    #[arg(long, default_value = crate::pr_lease_reap::REASON_TIMEOUT)]
    pub(crate) reason: String,
    /// The dead Champion step's own `CHAMPION-STEP` outcome word (#12616),
    /// which the daemon read from the step's log after it ended without
    /// releasing (#17033). Recorded on the reaped lease as `outcome=<word>`;
    /// absent, the lease records `outcome=none`.
    #[arg(long, value_name = "WORD")]
    pub(crate) outcome: Option<String>,
    /// The gate that word named (#12715), recorded beside it as `reason=`.
    /// `reap`'s own `--reason` is why the claimant was reaped; this is why
    /// its step stopped.
    #[arg(long, value_name = "TOKEN")]
    pub(crate) gate: Option<String>,
    #[arg(long, default_value = ".")]
    pub(crate) workspace: PathBuf,
}

/// `backstop-clear`'s arguments (#15096): one PR, or every held one.
#[derive(clap::Args, Debug, Clone)]
pub(crate) struct BackstopClearArgs {
    /// The PR whose Judge no-verdict records to clear.
    #[arg(long, value_name = "PR", required_unless_present = "all")]
    pub(crate) pr: Option<u64>,
    /// Clear every open `loom:review-requested` PR the backstop holds
    /// (`lease pr check --role judge` answers `held-backstop`).
    #[arg(long, conflicts_with = "pr")]
    pub(crate) all: bool,
    /// Repo checkout to operate in.
    #[arg(long, default_value = ".")]
    pub(crate) workspace: PathBuf,
}

impl PrLeaseAction {
    /// Tools-only dispatch. The daemon runs the same actions without consulting
    /// tools mode, and retains its scheduled attach/reap entry points.
    pub(crate) fn run_tools(mut self) -> Result<()> {
        use crate::forge_cmd::{detect_forge, ForgeType};
        use crate::tools_mode::{configure_forge_read_route, MODE_ENV};

        let workspace = match &mut self {
            Self::Claim(common) | Self::Check(common) | Self::Fence(common) => {
                &mut common.workspace
            }
            Self::Release(args) => &mut args.common.workspace,
            Self::RenewLoop(args) => &mut args.workspace,
            Self::Attach(_) | Self::Reap(_) => {
                eprintln!("loom-tools lease pr: attach and reap are daemon service operations; use loom-daemon");
                std::process::exit(super::forge_read::EX_WRITE_VERB_NOT_MIGRATED);
            }
            Self::BackstopClear(_) => {
                eprintln!(
                    "loom-tools lease pr: backstop-clear is an operator verb of loom-daemon; use loom-daemon lease pr backstop-clear"
                );
                std::process::exit(super::forge_read::EX_WRITE_VERB_NOT_MIGRATED);
            }
        };
        let root = match crate::repo_root::resolve_repo_root(&workspace.to_string_lossy()) {
            Ok(root) => root,
            Err(error) if matches!(self, Self::RenewLoop(_)) => return Err(error),
            // Retain each agent-facing verb's no-checkout result.
            Err(_) => return self.run(),
        };
        *workspace = root;
        if detect_forge(Some(workspace)) == ForgeType::GitHub {
            let mode = configure_forge_read_route(workspace).map_err(anyhow::Error::msg)?;
            if mode == "fleet" {
                crate::forge_gateway::require_cli_read_route();
            }
            // The existing self-spawn passes the canonical workspace and inherits
            // this validated mode. Its fresh process resolves the route again.
            std::env::set_var(MODE_ENV, mode);
        } else if matches!(self, Self::RenewLoop(_)) {
            return Ok(());
        }
        self.run()
    }

    pub(crate) fn run(self) -> Result<()> {
        let code = match self {
            Self::RenewLoop(args) => {
                renew::run_loop(&args);
                0
            }
            // Without a checkout there is no evidence: claim and check refuse,
            // fence and release fail open.
            Self::Claim(c) => with_context(&c, EXIT_UNVERIFIED, true, |ctx| ctx.claim()),
            Self::Fence(c) => with_context(&c, EXIT_HELD, false, |ctx| ctx.fence()),
            Self::Attach(c) => with_context(&c, EXIT_UNVERIFIED, false, |ctx| ctx.attach()),
            Self::Release(r) => with_context(&r.common, EXIT_HELD, true, |ctx| {
                ctx.release(r.skip_reason.as_deref(), r.outcome.as_deref(), r.reason.as_deref())
            }),
            Self::Check(c) => with_context(&c, EXIT_UNVERIFIED, false, |ctx| ctx.check()),
            Self::Reap(r) => {
                let common = Common {
                    pr: r.pr,
                    role: r.role,
                    watch_pid: None,
                    sweep_id: Some(r.sweep_id.clone()),
                    workspace: r.workspace.clone(),
                    // A reap acts on another session's lease, not on a step of
                    // our own (#11898).
                    step: None,
                    // The released marker keeps the row's own `runtime=`.
                    runtime: None,
                    // A reap acts on another session's lease; no comment is
                    // deferred for it.
                    lease_deferred: false,
                    write_deferred: false,
                };
                with_context_as(&common, Some(&r.host), EXIT_HELD, true, |ctx| {
                    ctx.reap(&r.reason, r.outcome.as_deref(), r.gate.as_deref())
                })
            }
            // An operator verb, not a claimant's: it has no lease identity,
            // so it resolves its own context (cli/pr_lease/backstop.rs).
            Self::BackstopClear(a) => backstop::backstop_clear(&a),
        };
        std::process::exit(code)
    }
}

/// Everything one verb run needs, resolved once.
pub(crate) struct Ctx {
    pub(crate) common: Common,
    pub(crate) me: Identity,
    pub(crate) gh: Gh,
    pub(crate) policy: TrustPolicy,
    pub(crate) ttl: chrono::Duration,
    pub(crate) now: fn() -> DateTime<Utc>,
    /// Whether `claim`/`release` start and stop the detached renewer (tests:
    /// no, so they never touch the host's renewer store).
    pub(crate) manage_renewer: bool,
    /// The launching role run's lease file (`LOOM_ROLE_PR_LEASE_FILE`,
    /// #11931): `claim` lists a won lease there, `release` drops it.
    pub(crate) lease_file: Option<PathBuf>,
    /// A `--step` claim's extra read-back pauses (#12252); tests shorten it.
    pub(crate) step_verify_backoff: &'static [Duration],
}

fn with_context(
    common: &Common,
    no_checkout: i32,
    writes: bool,
    f: impl FnOnce(&Ctx) -> i32,
) -> i32 {
    with_context_as(common, None, no_checkout, writes, f)
}

/// [`with_context`] with an explicit published `host` (the reap of another
/// claimant's lease) instead of this process's own.
fn with_context_as(
    common: &Common,
    host: Option<&str>,
    no_checkout: i32,
    writes: bool,
    f: impl FnOnce(&Ctx) -> i32,
) -> i32 {
    let root = match crate::repo_root::resolve_repo_root(&common.workspace.to_string_lossy()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("lease pr: not inside a Loom checkout ({e}); no lease evidence");
            return no_checkout;
        }
    };
    use crate::forge_cmd::{detect_forge, ForgeType};
    if detect_forge(Some(&root)) == ForgeType::Gitea {
        eprintln!("lease pr: PR leases are GitHub-only; on Gitea the label claim stands alone");
        return EXIT_HELD;
    }
    let mut common = common.clone();
    common.watch_pid = session_watch_pid(common.sweep_id.as_deref(), common.watch_pid);
    let sweep =
        resolve_sweep(common.sweep_id.as_deref(), common.watch_pid, |k| std::env::var(k).ok());
    if let Some(w) = unknown_identity_warning(common.role, &sweep) {
        eprintln!("{w}");
    }
    let me = match Identity::new(
        common.role,
        host.map_or_else(published_host, str::to_string),
        sweep,
        common.step,
    ) {
        Ok(me) => me.with_runtime(common.runtime.as_deref().filter(|_| common.step.is_some())),
        Err(why) => {
            eprintln!("lease pr: {why}; nothing written");
            return EXIT_UNVERIFIED;
        }
    };
    let ctx = Ctx {
        me,
        gh: Gh {
            bin: PathBuf::from(std::env::var("LOOM_GH_BIN").unwrap_or_else(|_| "gh".into())),
            root: root.clone(),
            write_repo: if writes {
                write_target(&root)
            } else {
                Err("read-only verb".to_string())
            },
        },
        policy: TrustPolicy::for_root(&root),
        ttl: lease_ttl(),
        now: Utc::now,
        manage_renewer: true,
        lease_file: crate::pr_lease_reap::file_from_env(),
        step_verify_backoff: STEP_VERIFY_BACKOFF,
        common,
    };
    f(&ctx)
}

impl Ctx {
    fn pr(&self) -> u64 {
        self.common.pr
    }

    fn state_of(&self, rows: Option<&[RoleLeaseRow]>) -> ClaimState {
        claim_state(rows, &self.me, (self.now)(), self.ttl)
    }

    fn say(&self, line: &str) {
        eprintln!("lease pr {} #{}: {line}", self.me.role.as_str(), self.pr());
    }

    /// The stand-down of a confirmed writer rate limit (#13746): confirm the
    /// reset from the scoped budget evidence — the persisted bucket book,
    /// else one bounded free probe of the writer directory, never a poll per
    /// candidate — put the bounded facts on the final stderr line (the last
    /// line, so `loom.dispatch.claim_stderr_tail` keeps them), and print the
    /// typed handoff the daemon's preclaim parses. The public exit contract
    /// is unchanged: unverified, nothing written.
    fn writer_limited_exit(&self, limited: &mut crate::writer_limit::WriterLimited) -> i32 {
        limited.confirm_reset(Some(&self.gh.root), None);
        self.say(&limited.stderr_line());
        println!("{}", limited.handoff_line());
        EXIT_UNVERIFIED
    }

    /// `claim`: pre-check, publish, verify order, start renewal. With
    /// `--step`, an ordering that stays unverifiable is refused (exit 5)
    /// rather than held ([`verify_claim_order`](Self::verify_claim_order)).
    pub(crate) fn claim(&self) -> i32 {
        if let Err(why) = &self.gh.write_repo {
            // The write-scope probe could not verify the write: a confirmed
            // rate limit of the writer it probed is named as such (#13746);
            // every other refusal keeps its own diagnostic.
            if let Some(mut limited) = crate::writer_limit::WriterLimited::classify(
                crate::writer_limit::WriterStage::PermissionProbe,
                None,
                why,
            ) {
                let nwo = self.gh.read_slug().unwrap_or_default();
                limited = limited.with_identity(writer_dir_from_env().as_deref(), &nwo);
                return self.writer_limited_exit(&mut limited);
            }
            self.say(&format!("refusing to write here (#9548): {why} — stand down"));
            return EXIT_UNVERIFIED;
        }
        let (rows, why) = match self.gh.read_rows_retrying_why(self.pr(), &self.policy) {
            Ok(rows) => (Some(rows), None),
            Err(why) => (None, Some(why)),
        };
        match self.state_of(rows.as_deref()) {
            ClaimState::Unknown => {
                self.say(&unreadable_claim_line(why.as_deref()));
                return EXIT_UNVERIFIED;
            }
            ClaimState::HeldByPeer { holder, .. } => {
                self.say(&format!(
                    "PEER_LEASE host={} sweep={} holds the live {} lease — stand down without \
                     touching the worktree",
                    holder.host,
                    holder.sweep,
                    self.me.role.as_str()
                ));
                return EXIT_PEER;
            }
            ClaimState::HeldBySelf { id } => {
                self.say(&format!("already held by this claimant (comment {id}); re-attaching"));
                // The renewer ages its guard from the lease's last forge write.
                let own = rows.iter().flatten().find(|r| r.id == id);
                let leased_at = own.map_or_else(self.now, |r| r.updated_at);
                let head = own.and_then(|r| lease_head(&r.body));
                self.start_renewal(id, leased_at, head.as_deref(), own_record(own));
                crate::observability::lifecycle::role_target::record_claim(self.pr());
                self.list_held();
                println!("{} {}", self.me.host, self.me.sweep);
                return EXIT_HELD;
            }
            ClaimState::Free => {}
        }
        // #17576: this session's step started on the captain's grant with its
        // lease comment deferred, and the daemon has not written the comment
        // yet. The claim is the captain's, so this claimant stands down for
        // nobody and posts nothing: it proceeds, and fences before a write.
        // The daemon's own pre-claim and deferred write never take this path.
        if !self.common.lease_deferred
            && !self.common.write_deferred
            && crate::pr_lease_reap::deferred_for(
                self.lease_file.as_deref(),
                self.pr(),
                self.me.role.as_str(),
            )
        {
            self.say(
                "the step's lease comment is deferred (#17576): the claim is the captain's, and \
                 the daemon writes the comment once the fleet's write gate admits it — nothing \
                 posted here",
            );
            println!("{} {}", self.me.host, self.me.sweep);
            return EXIT_HELD;
        }
        // The Judge's backstop check and lease use the same head snapshot.
        // The daemon pre-claims before launching the session; re-attach and
        // renewal preserve this head even if the PR moves (#17488).
        let judge_state = (self.me.role == Role::Judge)
            .then(|| self.gh.pr_head(self.pr()))
            .flatten();
        if let Some(code) = rows
            .as_deref()
            .and_then(|r| self.backstop_refusal(r, judge_state.clone()))
        {
            return code;
        }
        if let Some(code) = rows.as_deref().and_then(|r| self.activity_refusal(r)) {
            return code;
        }
        // #17576: the pre-claim of a step whose lease comment is deferred.
        // Every check above ran; the comment itself is written after the
        // step starts (`--write-deferred`), so nothing is posted here.
        if self.common.lease_deferred {
            self.say(&format!(
                "free for the {} lease; the comment is deferred (#17576) — nothing written",
                self.me.role.as_str()
            ));
            println!("{} {}", self.me.host, self.me.sweep);
            return EXIT_HELD;
        }
        // #15967: a Doctor's claim similarly records the head it found.
        let state = match self.me.role {
            Role::Judge => judge_state,
            Role::Doctor => self.gh.pr_head(self.pr()),
            _ => None,
        };
        let head = state.and_then(|(open, head, _)| open.then_some(head));
        // A Judge reacquiring an expired lease is still the same dispatch.
        // Keep its assignment even if the live PR moved during the expiry.
        let head = if self.me.role == Role::Judge && self.me.sweep != UNKNOWN_SWEEP {
            rows.iter()
                .flatten()
                .filter_map(|row| {
                    let pin = lease_head(&row.body)?;
                    matches!(parse_record(&row.body), Some(Record::Lease(who)) if who == self.me)
                        .then_some((row.id, pin))
                })
                .min_by_key(|(id, _)| *id)
                .map(|(_, pin)| pin)
                .or(head)
        } else {
            head
        };
        let body = lease_body(&self.me, self.pr(), None, head.as_deref());
        // Before the post, so the renewer's guard never overestimates the
        // lease's remaining life.
        let leased_at = (self.now)();
        // #17576: a deferred comment spent no permit on its claim, so it asks
        // for its own here and waits for the fleet's gate.
        let permit = match self.deferred_permit() {
            Ok(permit) => permit,
            Err((line, code)) => {
                self.say(&line);
                return code;
            }
        };
        let posted = self.gh.post_claim_detail(self.pr(), &body);
        if let Some(permit) = permit {
            use crate::fleet_dispatch::write_permit::Settled;
            let settled = match &posted {
                Err(PostFailure::ContentBlocked(block)) => Settled::Blocked {
                    retry_after_s: block.retry_after_s,
                },
                _ => Settled::Landed,
            };
            crate::fleet_dispatch::write_permit::settle(&Some(permit), settled);
        }
        let own_id = match posted {
            Ok(id) => id,
            Err(PostFailure::WriterLimited(mut limited)) => {
                // The POST named the writer rate-limited: say so, hand the
                // facts to the preclaim, and stand down (#13746).
                let nwo = self.gh.write_repo.clone().unwrap_or_default();
                limited = limited.with_identity(writer_dir_from_env().as_deref(), &nwo);
                return self.writer_limited_exit(&mut limited);
            }
            Err(PostFailure::ContentBlocked(block)) => {
                // #17575: GitHub blocked content creation: say so, hand the
                // fact to the preclaim (which tells the captain), stand down.
                self.say(&block.stderr_line());
                println!("{}", block.handoff_line());
                return EXIT_UNVERIFIED;
            }
            Err(PostFailure::Other(why)) => {
                self.say(&format!(
                    "could not post the lease comment; no claim taken — stand down: {why}"
                ));
                return EXIT_UNVERIFIED;
            }
        };
        match self.verify_claim_order() {
            Ordering::Unverified if self.common.step.is_some() => {
                self.withdraw_unverified(own_id, &body);
                EXIT_UNVERIFIED
            }
            Ordering::Lost(winner) => {
                // #17576: the deferred comment lost the order; the step it
                // was written for stands down at its fence.
                self.clear_deferred();
                let yield_body = format!(
                    "{}\nThis {role}'s PR lease (sweep `{sweep}`, host `{host}`) was not the \
                     earliest live `{role}` lease on this PR: sweep `{ws}` on host `{wh}` has an \
                     earlier forge-assigned comment id. Standing down before touching a worktree \
                     or the `{label}` label (#9401, claim-then-verify-order #6287).",
                    self.me.yield_marker(&winner),
                    role = self.me.role.as_str(),
                    sweep = self.me.sweep,
                    host = self.me.host,
                    ws = winner.sweep,
                    wh = winner.host,
                    label = self.me.claim_label_text(),
                );
                if self.gh.post(self.pr(), &yield_body).is_none() {
                    self.say("yield record could not be posted (best-effort)");
                }
                self.say(&format!(
                    "LOST_ORDER to host={} sweep={} — yielded; stand down",
                    winner.host, winner.sweep
                ));
                EXIT_PEER
            }
            Ordering::Won | Ordering::Unverified => {
                // #17576: the deferred comment landed; the record is spent.
                self.clear_deferred();
                self.prune_dead(rows.as_deref());
                self.start_renewal(own_id, leased_at, head.as_deref(), None);
                self.say(&format!(
                    "lease {own_id} held (host={} sweep={}); add `{}` now",
                    self.me.host,
                    self.me.sweep,
                    self.me.claim_label_text()
                ));
                crate::observability::lifecycle::role_target::record_claim(self.pr());
                self.list_held();
                println!("{} {}", self.me.host, self.me.sweep);
                EXIT_HELD
            }
        }
    }

    /// Delete this host's dead lease records beyond the newest
    /// [`KEEP_DEAD_RECORDS`] (#13245). Non-fatal: a failed delete is ignored.
    fn prune_dead(&self, rows: Option<&[RoleLeaseRow]>) {
        let Some(rows) = rows else { return };
        let ids =
            prune_candidates(rows, &self.me, (self.now)(), self.ttl, KEEP_DEAD_RECORDS, || {
                let comments = self
                    .gh
                    .complete_proof_comments(self.pr(), &self.policy)
                    .ok()?;
                Some(
                    comments
                        .iter()
                        .filter_map(crate::verdict_gate::independent::comment_attribution)
                        .map(|a| a.session)
                        .collect(),
                )
            });
        let gone = ids.iter().filter(|id| self.gh.delete(**id)).count();
        if gone > 0 {
            self.say(&format!("pruned {gone} dead lease record(s)"));
        }
    }

    /// #17576: the permit of a deferred lease comment ([`Common::write_deferred`]).
    /// The claim spent none, so the comment asks for its own through the
    /// gate a direct write passes, waiting for the fleet's hold or budget.
    /// `Err` is the stand-down line and exit: the gate did not open within
    /// the wait (`EXIT_UNVERIFIED`: the daemon's writer asks again), or the
    /// step the comment is for ended while it waited (`EXIT_EXPIRED`), in
    /// which case nothing is written and a granted probe is left to lapse.
    /// `Ok(None)`: nothing to ask (fleet mode off, the captain could not be
    /// asked, a grant that named no permit); the post is then unasked.
    fn deferred_permit(
        &self,
    ) -> std::result::Result<Option<crate::fleet_dispatch::write_permit::Permit>, (String, i32)>
    {
        use crate::fleet_dispatch::write_permit::{self, Answer};
        if !self.common.write_deferred || !write_permit::asking_enabled() {
            return Ok(None);
        }
        let answer = write_permit::acquire(
            &self.gh.root,
            crate::fleet_dispatch::write_budget::DEFAULT_WRITER,
            crate::fleet_dispatch::write_budget::Class::Verdict,
            DEFERRED_PERMIT_WAIT,
        );
        let permit = match answer {
            Answer::Granted { permit } => permit,
            Answer::Off | Answer::FailOpen { .. } => return Ok(None),
            Answer::Wait {
                reason,
                retry_after_s,
            } => {
                let retry = retry_after_s.map_or_else(String::new, |s| format!(" (retry in {s}s)"));
                return Err((
                    format!(
                        "the fleet's write gate still stands ({reason}{retry}): the deferred lease \
                         comment was not written — the daemon asks again"
                    ),
                    EXIT_UNVERIFIED,
                ));
            }
        };
        if let Some(pid) = self.common.watch_pid {
            if !crate::daemon_install_state::pid_alive(pid) {
                return Err((
                    "the step this lease is for ended while its comment waited for the fleet's \
                     write gate — nothing written"
                        .to_string(),
                    EXIT_EXPIRED,
                ));
            }
        }
        Ok(permit)
    }

    /// Forget the deferred record beside this verb's lease file (#17576): the
    /// comment landed or lost, or the claimant released.
    fn clear_deferred(&self) {
        if let Some(file) = &self.lease_file {
            crate::pr_lease_reap::clear_deferred_at(file);
        }
    }

    /// `attach`: [`claim`](Self::claim)'s re-attach to this claimant's own
    /// live lease, and nothing else (#11906). The step engine renews a step's
    /// pre-taken lease this way once the session exists: a lease already
    /// released or reaped must stay gone, never be re-posted on a dead pid.
    pub(crate) fn attach(&self) -> i32 {
        let rows = self.gh.read_rows_retrying(self.pr(), &self.policy);
        match self.state_of(rows.as_deref()) {
            ClaimState::HeldBySelf { id } => {
                let own = rows.iter().flatten().find(|r| r.id == id);
                let leased_at = own.map_or_else(self.now, |r| r.updated_at);
                let head = own.and_then(|r| lease_head(&r.body));
                self.start_renewal(id, leased_at, head.as_deref(), own_record(own));
                EXIT_HELD
            }
            ClaimState::HeldByPeer { holder, .. } => {
                self.say(&format!(
                    "PEER_LEASE host={} sweep={}; not renewing",
                    holder.host, holder.sweep
                ));
                EXIT_PEER
            }
            ClaimState::Free => {
                self.say("no live lease of this claimant; not renewing, nothing posted");
                EXIT_EXPIRED
            }
            ClaimState::Unknown => EXIT_UNVERIFIED,
        }
    }

    /// List this claimant's won lease in the role run's lease file (#11931),
    /// so the daemon can reap it if it terminates the run.
    fn list_held(&self) {
        if let Some(path) = &self.lease_file {
            crate::pr_lease_reap::record_in(path, &self.held());
        }
    }

    /// This claimant's lease as the role runner's lease file lists it.
    pub(crate) fn held(&self) -> crate::pr_lease_reap::Held {
        crate::pr_lease_reap::Held {
            pr: self.pr(),
            role: self.me.role.as_str().to_string(),
            host: self.me.host.clone(),
            sweep: self.me.sweep.clone(),
        }
    }

    /// [`verify_order`](Self::verify_order), with a `--step` claim's bounded
    /// extra read-backs when it is still [`Ordering::Unverified`] (#12252).
    ///
    /// The step engine spawns an unattended session on an exit 0, so a step
    /// claim must not run on an ordering nobody saw. Refusing it costs one
    /// item: the engine records `claim_unverified`, cools that `(item, step)`
    /// down and draws the next item, as it already does for the pre-check's
    /// unreadable list. The extra reads (a few seconds, well inside the
    /// engine's claim deadline) keep a brief throttle burst or a slow
    /// read-after-write from turning a good claim into that refusal; they
    /// never retry the post, so a throttled forge sees at most two more
    /// reads per claim. A stepless claim (a role prompt's own `lease pr
    /// claim`) keeps #6287's fail-open: its session fences before every push
    /// and verdict (`lease pr fence`), and a refusal there would stand a
    /// running session down on one read blip.
    fn verify_claim_order(&self) -> Ordering {
        let seen = self.verify_order();
        if seen != Ordering::Unverified || self.common.step.is_none() {
            return seen;
        }
        for pause in self.step_verify_backoff {
            std::thread::sleep(*pause);
            let rows = self.gh.read_rows(self.pr(), &self.policy);
            match ordering(&self.state_of(rows.as_deref())) {
                Ordering::Unverified => {}
                Ordering::Lost(winner) => return Ordering::Lost(winner),
                // Seen at last: confirm it as the first read-back would.
                Ordering::Won => return self.verify_order(),
            }
        }
        Ordering::Unverified
    }

    /// A `--step` claim whose ordering stayed unverified (#12252): mark the
    /// lease it just posted released, so no peer waits out the TTL behind a
    /// claim that never ran. One PATCH of the known comment, no read, and no
    /// Judge no-verdict record (the step never started). If the write fails
    /// too, the lease ages out at the TTL.
    fn withdraw_unverified(&self, own_id: u64, body: &str) {
        let mut lines = body.lines();
        lines.next();
        let rest: Vec<&str> = lines.collect();
        let released = format!("{}\n{}", self.me.released_marker_with(""), rest.join("\n"));
        let withdrawn = if self.gh.patch(own_id, &released).is_ok() {
            "released it"
        } else {
            "could not release it; it ages out at the TTL"
        };
        self.say(&format!(
            "could not verify the order of lease {own_id} after posting it; {withdrawn} — \
             claim_unverified, stand down"
        ));
    }

    /// Read back until this claimant's own lease is visible, then confirm.
    fn verify_order(&self) -> Ordering {
        let mut seen = Ordering::Unverified;
        for attempt in 1..=READ_ATTEMPTS {
            let rows = self.gh.read_rows(self.pr(), &self.policy);
            seen = ordering(&self.state_of(rows.as_deref()));
            if seen != Ordering::Unverified {
                break;
            }
            if attempt < READ_ATTEMPTS {
                std::thread::sleep(READ_RETRY_DELAY);
            }
        }
        if seen != Ordering::Won {
            return seen;
        }
        for _ in 0..CONFIRM_ATTEMPTS {
            std::thread::sleep(CONFIRM_DELAY);
            let rows = self.gh.read_rows(self.pr(), &self.policy);
            if let Ordering::Lost(winner) = ordering(&self.state_of(rows.as_deref())) {
                return Ordering::Lost(winner);
            }
        }
        Ordering::Won
    }

    /// `head` is the lease's claim-time head, handed to the renewer so every
    /// renewal keeps it on the marker (#15967, #17488).
    ///
    /// `row` is the identity the re-attached row already records (#16709):
    /// the renewer keeps its `step=` and `runtime=`, so a session's re-claim
    /// of the lease its daemon pre-claimed never strips the daemon's record.
    fn start_renewal(
        &self,
        comment_id: u64,
        leased_at: DateTime<Utc>,
        head: Option<&str>,
        row: Option<Identity>,
    ) {
        if !self.manage_renewer {
            return;
        }
        let Some(watch_pid) = self.common.watch_pid else {
            self.say("no --watch-pid: lease not renewed, it ages out at the TTL");
            return;
        };
        let step = self.me.step.or(row.as_ref().and_then(|r| r.step));
        let runtime = row
            .and_then(|r| r.runtime)
            .or_else(|| self.me.runtime.clone());
        let line =
            renew::spawn(self, comment_id, watch_pid, leased_at, head, step, runtime.as_deref());
        self.say(&line);
    }

    /// `fence`.
    pub(crate) fn fence(&self) -> i32 {
        let rows = self.gh.read_rows_retrying(self.pr(), &self.policy);
        match fence(rows.as_deref(), &self.me, (self.now)(), self.ttl) {
            Fence::Pass => EXIT_HELD,
            Fence::NoEvidence => {
                self.say(
                    "PASS (no lease evidence either way; fail-open like sweep-lease-fence.sh)",
                );
                EXIT_HELD
            }
            Fence::Expired => {
                self.say("ABORT: EXPIRED — this claimant's lease is no longer live; stand down");
                EXIT_EXPIRED
            }
            Fence::Superseded(holder) => {
                self.say(&format!(
                    "ABORT: SUPERSEDED — host={} sweep={} holds the live lease; stand down",
                    holder.host, holder.sweep
                ));
                EXIT_PEER
            }
        }
    }

    /// `release`: stop the renewer, then rewrite every live lease of this
    /// identity to the released marker. Best-effort; 0, except [`EXIT_MISMATCH`]
    /// when nothing matched but this host holds a live lease of the role under
    /// another sweep id (#13132). `skip_reason`
    /// is the pass's own `--skip-reason` (#11972): a Judge pass that stood
    /// down for pending CI is not recorded if CI has settled since, only if
    /// it is stuck ([`backstop::CiState::exempts`]). That same handback on a
    /// head only unreplaced cancellations hold reruns the checks once, then
    /// parks the PR ([`Self::cancelled_ci`], #17037).
    pub(crate) fn release(
        &self,
        skip_reason: Option<&str>,
        outcome: Option<&str>,
        stop_reason: Option<&str>,
    ) -> i32 {
        if let Some(path) = &self.lease_file {
            // #17576: a deferred comment still waiting is no longer wanted.
            crate::pr_lease_reap::clear_deferred_at(path);
        }
        let (code, released) = self.release_with(None, skip_reason, outcome, stop_reason);
        if released > 0 || code != EXIT_HELD {
            return code;
        }
        // #13132: patched nothing. A live lease of this role written by this
        // host under a different sweep id means the caller omitted the claim's
        // identity flag; exiting 0 would read as success and leave it live.
        let Some(rows) = self.gh.read_rows_retrying(self.pr(), &self.policy) else {
            return EXIT_HELD;
        };
        let stray = live_leases(&rows, self.me.role, (self.now)(), self.ttl)
            .into_iter()
            .find(|l| l.holder.host == self.me.host && l.holder != self.me);
        match stray {
            Some(l) => {
                self.say(&format!(
                    "NOT RELEASED: this host holds a live {} lease under sweep={} (not {}); \
                     re-run with --sweep-id {} (or the claim's --watch-pid)",
                    self.me.role.as_str(),
                    l.holder.sweep,
                    self.me.sweep,
                    l.holder.sweep
                ));
                EXIT_MISMATCH
            }
            None => EXIT_HELD,
        }
    }

    /// `reap`: [`release`](Self::release) on behalf of a claimant the role
    /// runner terminated (#11931). A Judge's reap records the no-verdict pass
    /// whatever the head's CI is doing ([`backstop::reaped_release_fields`]).
    /// A Champion merge step's reap may carry the step's own typed outcome,
    /// which the daemon read from its log (#17033): `outcome` is its
    /// `CHAMPION-STEP` word and `stop_reason` the gate it named, and the
    /// reaped lease records them where a reap without them records
    /// `outcome=none`.
    pub(crate) fn reap(
        &self,
        reason: &str,
        outcome: Option<&str>,
        stop_reason: Option<&str>,
    ) -> i32 {
        self.release_with(Some(reason), None, outcome, stop_reason)
            .0
    }

    fn release_with(
        &self,
        reaped: Option<&str>,
        skip_reason: Option<&str>,
        outcome: Option<&str>,
        stop_reason: Option<&str>,
    ) -> (i32, usize) {
        let stopped = if self.manage_renewer {
            renew::stop(self)
        } else {
            0
        };
        if stopped > 0 {
            // A renewer killed mid-PATCH could still land its write; let it.
            std::thread::sleep(Duration::from_secs(2));
        }
        let rows = match self.gh.read_rows_retrying_why(self.pr(), &self.policy) {
            Ok(rows) => rows,
            Err(why) => {
                self.say(&format!(
                    "could not read lease records; the lease will age out at the TTL: {why}"
                ));
                return (EXIT_HELD, 0);
            }
        };
        let mut released = 0;
        let mut patch_failed = false;
        // #14392: own rows already carrying the released marker (the verdict
        // step released first).
        let mut already_released = 0;
        // #11855 / #15967: a Judge or a Doctor leaving the PR where its lease
        // found it records it. The PR is read once, and only once an own
        // lease row is being released; an issue-scoped lease (Curator,
        // Champion promote) has no PR to read.
        let pr_state = std::cell::OnceCell::new();
        let pr_state_of = || {
            if !matches!(self.me.role, Role::Doctor | Role::Judge) {
                return None;
            }
            pr_state.get_or_init(|| self.gh.pr_head(self.pr())).clone()
        };
        let record_row = std::cell::OnceCell::new();
        let mut recorded = None;
        let reap_reason = reaped.map(backstop::champion_reap_reason);
        for row in &rows {
            // Our own lease, whatever step it named (ownership ignores it).
            let holder = match parse_record(&row.body) {
                Some(Record::Lease(holder)) if holder == self.me => holder,
                Some(Record::Released(holder)) if holder == self.me => {
                    already_released += 1;
                    continue;
                }
                _ => continue,
            };
            // A Doctor or Judge lease carries the head it found. A pass on
            // an earlier head cannot be charged to its successor.
            let claimed_head = lease_head(&row.body);
            // #17488: a Judge on a held approval is the protected second
            // review; what the pass still owed is asked of the PR's trusted
            // comments, by the session this lease names.
            let owed = |head: &str| self.second_review_debt(head, &holder);
            let state = pr_state_of();
            let unattempted = reaped.is_some_and(crate::pr_lease_reap::reason_never_reviewed);
            let records_pass = *record_row.get_or_init(|| {
                state
                    .as_ref()
                    .and_then(|(_, head, _)| release_record_row(&rows, &self.me, head))
            }) == Some(row.id);
            let extra = if records_pass || unattempted {
                match reaped {
                    None => {
                        let skipped = crate::judge_backstop::skipped_for_pending_ci(skip_reason);
                        let refused = crate::judge_backstop::refusal_token(skip_reason);
                        backstop::release_fields(
                            self.me.role,
                            state,
                            refused.as_deref(),
                            |sha| {
                                self.gh
                                    .release_ci_state(self.pr(), sha, skipped)
                                    .exempts(skipped)
                            },
                            claimed_head.as_deref(),
                            owed,
                        )
                    }
                    Some(reason) => backstop::reaped_release_fields(
                        self.me.role,
                        state,
                        reason,
                        claimed_head.as_deref(),
                        owed,
                    ),
                }
            } else {
                String::new()
            };
            let record = crate::judge_backstop::parse(&holder.released_marker_with(&extra));
            // The released marker keeps the lease's own step.
            // A Champion merge step's release records its outcome (#12616).
            // A reap carries one only when the daemon read the dead step's
            // own `CHAMPION-STEP` line (#17033) — the session wrote it and
            // ended without releasing; a step that wrote none keeps `none`,
            // and the `reaped=` field beside it says why the daemon released.
            let typed = backstop::champion_outcome(self.me.role, holder.step, outcome, stop_reason);
            let champion = match &typed {
                Some((word, reason)) => {
                    let mut fields = backstop::format_champion_outcome(word, reason.as_deref());
                    if let Some(reason) = &reap_reason {
                        fields.push_str(&format!(" reaped={reason}"));
                    }
                    fields
                }
                None => String::new(),
            };
            // #14807: the prose is rewritten too — the live record's text
            // says the claim "is held", and no reader of the PR should keep
            // seeing that behind a released marker. The renewal line, if
            // any, goes with it: no reader parses it on a released row.
            let body = format!(
                "{}\n{}",
                holder.released_marker_with(&format!("{extra}{champion}")),
                released_body(&holder, self.pr(), reap_reason.as_deref(), typed.as_ref())
            );
            if self.gh.patch(row.id, &body).is_ok() {
                released += 1;
                // #15967: a no-change record landed (a gate-refused pass is
                // not one); the per-head bound counts it below.
                if let Some(record) = record.filter(|r| r.refused.is_none()) {
                    recorded = Some(record);
                }
                // Ownership ignores step tags so older leases can still be
                // released. Telemetry requires a confirmed merge step on
                // both sides, and a journal belonging to that repository
                // and exact sweep.
                if reaped.is_none()
                    && holder.step == Some(StepRole::ChampionMerge)
                    && self.me.step == holder.step
                {
                    if let Some((word, reason)) = &typed {
                        crate::observability::pick_journal::record_released(
                            &self.gh.root,
                            self.pr(),
                            &holder.sweep,
                            word,
                            reason.as_deref(),
                        );
                    }
                }
            } else {
                patch_failed = true;
            }
        }
        // An interrupted or partially failed release leaves the identity for
        // the daemon to reap. An earlier successful PATCH also confirms release.
        if reaped.is_none() && !patch_failed && released + already_released > 0 {
            if let Some(path) = &self.lease_file {
                crate::pr_lease_reap::forget_in(path, &self.held());
            }
        }
        let verb = if reaped.is_some() {
            "reaped"
        } else {
            "released"
        };
        // #17037: a Judge's pending-CI handback on a head that only unreplaced
        // cancellations hold spends the head's one rerun, or parks the PR.
        // After the rows are released, and never the exit code. A reap is
        // no pass's own handback and spends nothing.
        let skip = if reaped.is_none() { skip_reason } else { None };
        if released > 0 {
            self.cancelled_ci(skip, pr_state.get().and_then(Option::as_ref));
        }
        self.say(&release_summary(verb, released, already_released, stopped));
        self.no_change_hold(pr_state.get().and_then(Option::as_ref), &rows, recorded.as_ref());
        (EXIT_HELD, released)
    }

    /// #17488: what the Judge pass of `holder` still owed the protected second
    /// review at `head` ([`crate::verdict_gate::independent::second_review_debt`]).
    /// Evidence that could not be read is said here — the release's own
    /// stderr — so it never reads as a confirmed miss, and nothing is recorded.
    fn second_review_debt(&self, head: &str, holder: &Identity) -> SecondReviewDebt {
        let debt = self.gh.second_review_debt(
            self.pr(),
            &self.policy,
            head,
            &Reviewer {
                session: &holder.sweep,
                runtime: holder.runtime.as_deref(),
            },
        );
        if let SecondReviewDebt::Unread(why) = &debt {
            self.say(&format!(
                "SECOND_REVIEW: what this pass still owed the protected second review at head \
                 {head} could not be read ({why}); no no-verdict record written (#17488)"
            ));
        }
        debt
    }

    /// #15967: the per-head bound. A no-change record this release wrote at
    /// `head` brings the PR's counted passes at that head to the limit, so
    /// the PR is held for the operator: one comment with the evidence, the
    /// `loom:operator` label, and a `hold.transition` `add` in the pick
    /// journal. Best-effort and never the exit code; a PR already carrying
    /// the operator hold under any name, or `loom:frozen` (a human's hold,
    /// [`crate::judge_backstop::human_hold_in`]), is left as it is.
    fn no_change_hold(
        &self,
        pr_state: Option<&(bool, String, Vec<String>)>,
        rows: &[RoleLeaseRow],
        recorded: Option<&crate::judge_backstop::NoVerdict>,
    ) {
        use crate::judge_backstop as rules;
        use rules::{Hold, Pass};
        let Some(recorded) = recorded.filter(|_| rules::enabled()) else {
            return;
        };
        let Some((true, head, labels)) = pr_state else {
            return;
        };
        let limit = crate::hyperparams::no_change_passes_per_head(&self.gh.root);
        let records = rules::records_from_lease_rows(rows);
        let passes = rules::no_change_passes(&records, head);
        if !rules::reaches_hold(passes.len(), 1, limit) {
            return;
        }
        if let Some(held) = rules::human_hold_in(labels) {
            self.say(&format!(
                "NO_CHANGE_HOLD: {} no-change review passes at head {head} (limit {limit}) but \
                 the PR already carries `{held}`; nothing applied (#15967)",
                passes.len() + 1,
            ));
            return;
        }
        let now = (self.now)();
        let mut evidence: Vec<Pass> = passes.iter().map(|(at, nv)| Pass::of(*at, nv)).collect();
        evidence.push(Pass::of(now, recorded));
        evidence.sort_by_key(|p| p.at);
        let count = evidence.len();
        let ci = self.gh.head_ci(head);
        let hold = Hold {
            head: head.clone(),
            ci: ci
                .as_ref()
                .map_or_else(|| rules::CI_UNREADABLE.to_string(), |c| c.fingerprint.clone()),
            count,
            role: recorded.role,
            label_applied: true,
            released: None,
        };
        // Publish the ownership record only after the label write succeeds.
        let comment = self.gh.post(self.pr(), &rules::hold_reason(&hold));
        let labeled = comment.is_some() && self.gh.add_label(self.pr(), rules::OPERATOR_LABEL);
        crate::observability::pick_journal::record_bound_hold(
            self.pr(),
            hold.role.as_str(),
            count,
            labeled,
        );
        let state = match comment {
            None => "could not post the reason for the hold",
            Some(_) if !labeled => "could not add the operator label",
            Some(id) => {
                // If the explanation disappeared or cannot be edited, the label
                // still needs a durable receipt for automatic and explicit release.
                let body = rules::hold_comment(&hold, &evidence, ci.as_ref(), limit);
                if self.gh.patch(id, &body).is_ok() || self.gh.post(self.pr(), &body).is_some() {
                    "held for the operator"
                } else {
                    "operator label applied but its confirmation could not be recorded"
                }
            }
        };
        self.say(&format!(
            "NO_CHANGE_HOLD: {count} no-change review passes at head {head} (limit {limit}); \
             {state} (#15967)"
        ));
    }

    /// `check`.
    pub(crate) fn check(&self) -> i32 {
        // #15105: keep the final read failure's reason — a probe whose whole
        // contract is "report the state" must not fail silently.
        let (rows, why) = match self.gh.read_rows_retrying_why(self.pr(), &self.policy) {
            Ok(rows) => (Some(rows), None),
            Err(why) => (None, Some(why)),
        };
        if self.state_of(rows.as_deref()) == ClaimState::Unknown {
            // stderr only: stdout stays exactly `PR_LEASE_STATE=unknown`.
            self.say(&unreadable_check_line(why.as_deref()));
        }
        let (lines, code) = self.check_report(rows.as_deref());
        for line in lines {
            println!("{line}");
        }
        code
    }

    /// [`check`](Self::check)'s stdout lines and exit code for a read of
    /// `rows` (`None`: unreadable). Pure.
    fn check_report(&self, rows: Option<&[RoleLeaseRow]>) -> (Vec<String>, i32) {
        let state = self.state_of(rows);
        // #17576: the step's lease comment is deferred and not written yet.
        // The claim is the captain's but the forge holds no record of this
        // claimant, so the state is neither `free` nor `held-self`: a reader
        // that needs the live lease (`post-verdict.sh`'s approval gate,
        // #13055) waits for it rather than mistaking this for a claim that
        // never was.
        if state == ClaimState::Free
            && crate::pr_lease_reap::deferred_for(
                self.lease_file.as_deref(),
                self.pr(),
                self.me.role.as_str(),
            )
        {
            return (vec!["PR_LEASE_STATE=deferred".to_string()], EXIT_HELD);
        }
        if let Some((until, refused)) = rows
            .filter(|_| state == ClaimState::Free)
            .and_then(|rows| self.backstop_hold(rows))
        {
            let mut lines = vec![
                "PR_LEASE_STATE=held-backstop".to_string(),
                format!("PR_LEASE_BACKSTOP_UNTIL={}", until.to_rfc3339()),
            ];
            if let Some(token) = refused {
                lines.push(format!("PR_LEASE_BACKSTOP_REFUSED={token}"));
            }
            return (lines, backstop::EXIT_BACKSTOP);
        }
        let mut lines = vec![format!("PR_LEASE_STATE={}", state.as_str())];
        let code = match state {
            ClaimState::HeldByPeer { holder, .. } => {
                lines.push(format!("PR_LEASE_HOLDER_HOST={}", holder.host));
                lines.push(format!("PR_LEASE_HOLDER_SWEEP={}", holder.sweep));
                EXIT_PEER
            }
            ClaimState::Unknown => EXIT_UNVERIFIED,
            ClaimState::Free | ClaimState::HeldBySelf { .. } => EXIT_HELD,
        };
        (lines, code)
    }
}

#[cfg(test)]
mod tests;
