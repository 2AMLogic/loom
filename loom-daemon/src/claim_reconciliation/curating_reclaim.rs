//! Issue-side `loom:curating` claim reconciliation (Issue #14816, parent
//! #14811).
//!
//! The pre-#14815 roll writer requeued an interrupted Curator step through
//! the **Builder** restore: it added `loom:issue`, left `loom:curating`
//! behind, and posted a "the claim was released" comment that was not true
//! of the forge state. Three live instances of that shape (recorded in
//! #14811) then sat undrawn by any role — the work finder's claim gate
//! passes them as `claimed` (`work_finder/step_item.rs`,
//! `PassReason::Claimed`), so a stale Curator claim label is a permanent
//! stall, exactly like a stale `loom:building` one. The writer is fixed
//! (#14815); this module is the recovery path for the claims already on
//! open issues.
//!
//! ## Evidence and decision
//!
//! Discovery is the same ETag-cached REST listing the `loom:building` pass
//! uses, keyed on `loom:curating`. Per issue, the pass needs THREE facts,
//! each with its own failure posture:
//!
//! 1. **The Curator lease** — the role-keyed `lease pr` family
//!    (`<!-- loom:pr-lease role=curator … -->`, `sweep_registry/
//!    step_lease_owner.rs`) the dispatch path takes and renews. This is the
//!    only *trusted* liveness source: liveness is the record's forge-assigned
//!    `updated_at` within the shared lease TTL
//!    ([`super::resolve_lease_ttl_minutes`]), a yield record kills a lease,
//!    and only a **trusted author's** record counts (#9548 — an outsider's
//!    reads as absent, never as a live claim holding the issue). The read
//!    distinguishes *failed* from *found-nothing* exactly like
//!    [`super::forge::LeaseProbe`] does for the Builder lease (#7591).
//! 2. **The claim's age**, from the label's own most recent `labeled`
//!    timeline event (the #4618 lesson: never the issue's aggregate
//!    `updated_at`, which any comment bumps), gated by
//!    [`crate::claim_liveness::stale_after_minutes`] for `loom:curating` —
//!    the registry's 45-minute threshold, the SAME threshold
//!    `claim-staleness.sh` arbitrates the agent-side double-claim race with.
//!    One threshold, both surfaces; the daemon never strips a claim the
//!    agent-side arbitration window still protects. The pass reads it from
//!    the label's whole `labeled`/`unlabeled` history
//!    ([`super::forge::fetch_claim_label_history`]), because the newest
//!    application alone cannot tell the current claim from an earlier one
//!    (#16614, [`classify_pre_label_lease`]).
//! 3. **The current labels**, from the discovery listing (and re-read fresh
//!    immediately before any write).
//!
//! A claim is released only when **both** say so: the lease record is
//! released, expired or yielded during the current claim (the attended
//! Curator path of `curator.md` takes no lease, and `claim-staleness.sh`
//! owns that case), AND the label has been
//! stale past the arbitration threshold. "During the current claim" is the
//! forge's own order: a record the forge observed after the label was
//! applied, or — only when there is none — a record the label history
//! places inside the current claim ([`classify_pre_label_lease`]). Everything
//! else — a live lease, an unverifiable read, no record, a record of an
//! earlier claim, an unknown age, a fresh claim, a frozen issue — keeps the
//! claim untouched. [#11743] applies: a `loom:frozen` issue gets no write at
//! all, not even the claim removal.
//!
//! The Curator claim adds only `loom:curating`. Release that same label
//! with a single-label DELETE. The step selector already draws an ordinary
//! unstaged issue for Curator. Existing triage (including a send-back) keeps
//! its priority, and an approval arriving during recovery can advance the
//! issue to Builder. Adding triage here would override that approval. A
//! failed delete keeps the claim in discovery. If the response is lost after
//! a successful delete there is no second label to restore on restart.
//!
//! ## The captain's record (#18065)
//!
//! In fleet mode a Curator claim may have no lease comment at all
//! (`fleetDispatch.recordOnlyClaims`), so the pass asks the captain's record
//! before the thread: a row keeps the claim, and so does a captain that
//! cannot say. A record-only row that has since ended, with the label applied
//! before that end, is to such a claim what a released record is to a
//! commented one ([`CuratorLeaseEvidence::CaptainEnded`]).
//!
//! ## The re-curation record
//!
//! `loom:issue` on a still-`loom:curating` item is the incident's signature:
//! either a later, earned approval or the roll-requeue's unearned injection,
//! and the label set alone cannot tell them apart. Where history cannot
//! establish whether the approval was earned, the pass **records that the
//! issue needs re-curation** (one marker comment,
//! [`RECURATION_MARKER_PREFIX`]) rather than guessing the pre-claim state —
//! it never removes or adds an approval label. The record must be confirmed
//! before the claim is removed. An unconfirmed record leaves the claim in the
//! listing for the next pass. A confirmed record survives a failed label edit
//! without being posted again; a completed repair leaves the listing.
//!
//! Runs from [`super::pass_loop`] inside the shared reconciliation cadence
//! and its `LOOM_STALE_CLAIM_RECONCILE` kill switch — no separate knob, per
//! #14816's scope (no new config keys or flags) — self-logging like
//! `building_heal` (no stats plumbing).

use std::path::Path;

use chrono::{DateTime, Utc};

use crate::fleet_dispatch::worker::{self, Held};
use crate::sweep_registry::step_lease_owner::{
    earliest_live_holder, parse_role_lease, RoleLeaseKind, RoleLeaseRow,
};

use super::forge::{self, ClaimLabelEvent};
use super::gh_call;

/// The claim label this pass reconciles (also
/// `StepRole::Curator.claim_label()`).
const CLAIM: &str = "loom:curating";

/// The role token the trusted lease family keys on (`lease pr claim --role
/// curator`); the first token after `role=` in every record of the family.
const ROLE: &str = "curator";

/// Fallback staleness threshold when the label registry has no
/// `stale_after_minutes` for `loom:curating` — it does (45, pinned from
/// `claim-staleness.sh` by `claim_liveness`'s registry test), so this only
/// defends a registry regression from turning into a zero-minute floor.
const DEFAULT_STALE_CURATING_MINUTES: f64 = 45.0;

/// First-line marker of the re-curation record this pass posts. Readers
/// locate it via this literal prefix only, like every marker convention in
/// this module family.
pub(super) const RECURATION_MARKER_PREFIX: &str = "<!-- loom:recuration-needed";

// ---------------------------------------------------------------------------
// Pure: lease evidence
// ---------------------------------------------------------------------------

/// What the trusted Curator-lease read established about one claim. The
/// forge-side read-failure case is handled by the caller BEFORE
/// classification (never an enum arm here), mirroring
/// [`super::forge::LeaseProbe::ReadFailed`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum CuratorLeaseEvidence {
    /// A trusted, in-TTL, un-yielded `role=curator` lease exists — the
    /// holder is live on some host. The claim is never touched.
    Live { age_minutes: f64 },
    /// The newest trusted record says `released` — the holder finished and
    /// the claim outlived its release.
    Released { age_minutes: f64 },
    /// A lease record exists but has not been renewed within the TTL — the
    /// holder is presumed gone by the one signal every host shares.
    Expired { age_minutes: f64 },
    /// The claimant stood down to an earlier holder and no live lease
    /// remains.
    Yielded,
    /// The thread shows nothing for this claim, and the captain's record says
    /// a record-only claim on the item ended after the label was applied
    /// (#18065).
    CaptainEnded { age_minutes: f64 },
    /// No trusted lease evidence for this claim. The attended Curator path
    /// takes no lease, and `claim-staleness.sh` arbitrates that case on the next dispatch.
    Absent,
    /// A trusted record exists but cannot be placed in the current claim:
    /// the `loom:curating` label history is unreadable, inconsistent, or
    /// leaves the order of a removal and the record unknown (#16614).
    ClaimBoundaryUnknown,
}

impl std::fmt::Display for CuratorLeaseEvidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Live { age_minutes } => {
                write!(f, "curator_lease=live (renewed {age_minutes:.1}m ago)")
            }
            Self::Released { age_minutes } => {
                write!(f, "curator_lease=released (record updated {age_minutes:.1}m ago)")
            }
            Self::Expired { age_minutes } => write!(
                f,
                "curator_lease=expired (last renewed {age_minutes:.1}m ago, past the TTL)"
            ),
            Self::Yielded => write!(f, "curator_lease=yielded (claimant stood down)"),
            Self::CaptainEnded { age_minutes } => write!(
                f,
                "curator_lease=none (the captain's record-only claim ended {age_minutes:.1}m ago)"
            ),
            Self::Absent => write!(
                f,
                "curator_lease=absent (no trusted role=curator record for this claim — not evidence of \
                 abandonment; claim-staleness.sh owns the no-lease case)"
            ),
            Self::ClaimBoundaryUnknown => write!(
                f,
                "curator_lease=unknown (a trusted role=curator record predates the label and the \
                 loom:curating history cannot place it in the current claim — kept, #16614)"
            ),
        }
    }
}

/// Classify one issue's trusted Curator-lease records. Pure; the liveness
/// rule (in-TTL `Lease` record not followed by a later yield of the same
/// identity) is [`earliest_live_holder`]'s, reused rather than restated.
/// `history` is the claim label's `labeled`/`unlabeled` events
/// ([`forge::fetch_claim_label_history`]), consulted only when no record
/// postdates the label ([`classify_pre_label_lease`]).
pub(super) fn classify_curator_lease(
    rows: &[RoleLeaseRow],
    claim_labeled_at: DateTime<Utc>,
    history: Option<&[ClaimLabelEvent]>,
    now: DateTime<Utc>,
    ttl_minutes: f64,
) -> CuratorLeaseEvidence {
    let ttl = chrono::Duration::seconds((ttl_minutes * 60.0) as i64);
    let age_of = |r: &RoleLeaseRow| (now - r.updated_at).num_seconds() as f64 / 60.0;
    let of_role = |r: &RoleLeaseRow| parse_role_lease(&r.body).is_some_and(|p| p.role == ROLE);
    if earliest_live_holder(rows, ROLE, now, ttl).is_some() {
        // The freshest in-TTL lease row names the age (cosmetic — for the
        // log line only; the live/not-live answer above is the authority,
        // and it guarantees at least one such row exists).
        let age_minutes = rows
            .iter()
            .filter(|r| of_role(r))
            .filter(|r| parse_role_lease(&r.body).is_some_and(|p| p.kind == RoleLeaseKind::Lease))
            .map(age_of)
            .filter(|age| *age < ttl_minutes)
            .fold(f64::INFINITY, f64::min);
        return CuratorLeaseEvidence::Live { age_minutes };
    }
    // Any live holder protects the claim. A stale record can authorize removal only
    // if the forge observed it after this label was applied. Events within the
    // same second have no known ordering.
    let after_label = rows
        .iter()
        .filter(|r| r.updated_at > claim_labeled_at)
        .filter(|r| of_role(r))
        .max_by_key(|r| (r.updated_at, r.id));
    match after_label {
        Some(newest) => {
            let age_minutes = age_of(newest);
            match parse_role_lease(&newest.body).map(|p| p.kind) {
                Some(RoleLeaseKind::Released) => CuratorLeaseEvidence::Released { age_minutes },
                Some(RoleLeaseKind::Yield) => CuratorLeaseEvidence::Yielded,
                _ => CuratorLeaseEvidence::Expired { age_minutes },
            }
        }
        None => classify_pre_label_lease(rows, claim_labeled_at, history, now, ttl),
    }
}

/// Where the current `loom:curating` claim begins, from the label's own
/// history (#16614).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaimStart {
    /// The history is readable, chronological, alternates, and ends with the
    /// application the decision is about. `removed_at` names the removal
    /// that ended the previous claim; `None` for a first claim.
    After { removed_at: Option<DateTime<Utc>> },
    /// An unreadable, empty, out-of-order or non-alternating history, or one
    /// that does not end in that application.
    Unknown,
}

/// Establish the current claim's boundary from its label history. Pure.
fn claim_start(history: Option<&[ClaimLabelEvent]>, claim_labeled_at: DateTime<Utc>) -> ClaimStart {
    use ClaimStart as S;
    let Some(events) = history else {
        return S::Unknown;
    };
    let Some((first, last)) = events.first().zip(events.last()) else {
        return S::Unknown;
    };
    let consistent = first.labeled
        && last.labeled
        && last.at == claim_labeled_at
        && events
            .windows(2)
            .all(|w| w[0].at <= w[1].at && w[0].labeled != w[1].labeled);
    if !consistent {
        return S::Unknown;
    }
    // Alternation makes the event before the final application the removal
    // that ended the previous claim, when there was one.
    let removed_at = events
        .iter()
        .rev()
        .nth(1)
        .filter(|e| !e.labeled)
        .map(|e| e.at);
    S::After { removed_at }
}

/// The pre-label fallback (#16614). The dispatch path takes the lease
/// **before** the Curator session applies `loom:curating`
/// (`sweep_registry/step_spawn/lease.rs`, #11906), so a step that dies
/// before its first renewal leaves a trusted `Lease` record older than the
/// label — never renewed, never released. Read as absent, that stranded 13
/// fleet claims for weeks behind a record that was in fact dead.
///
/// Such a record is evidence for the current claim only when the label's
/// own history ties it to that claim:
///
/// - the history establishes the claim's boundary ([`claim_start`]);
/// - the newest trusted record lies strictly after the removal that ended
///   the previous claim (when there was one) and strictly before this
///   application — a same-second tie at either edge has no known order;
/// - it is a `Lease` that no later yield names and whose TTL still covered
///   the application.
///
/// Then it is [`CuratorLeaseEvidence::Expired`]: nothing renewed, released
/// or yielded it across the claim. A record of an earlier claim, one
/// released, yielded or aged out before the application, leaves the claim
/// with no lease evidence ([`CuratorLeaseEvidence::Absent`]: the attended
/// label-only path, `claim-staleness.sh`'s). Anything the history cannot
/// establish keeps the claim ([`CuratorLeaseEvidence::ClaimBoundaryUnknown`]).
/// Pure.
fn classify_pre_label_lease(
    rows: &[RoleLeaseRow],
    claim_labeled_at: DateTime<Utc>,
    history: Option<&[ClaimLabelEvent]>,
    now: DateTime<Utc>,
    ttl: chrono::Duration,
) -> CuratorLeaseEvidence {
    use CuratorLeaseEvidence as E;
    let newest = rows
        .iter()
        .filter_map(|r| parse_role_lease(&r.body).map(|p| (r, p)))
        .filter(|(_, p)| p.role == ROLE)
        .max_by_key(|(r, _)| (r.updated_at, r.id));
    let Some((newest, record)) = newest else {
        return E::Absent;
    };
    let removed_at = match claim_start(history, claim_labeled_at) {
        ClaimStart::After { removed_at } => removed_at,
        ClaimStart::Unknown => return E::ClaimBoundaryUnknown,
    };
    let at = newest.updated_at;
    // Strictly inside the current claim: after the removal that ended the
    // previous one, before this application. A same-second tie at either
    // edge has no known order and cannot authorize removal.
    if at == claim_labeled_at || removed_at.is_some_and(|r| r == at) {
        return E::ClaimBoundaryUnknown;
    }
    if removed_at.is_some_and(|r| r > at) {
        return E::Absent;
    }
    match record.kind {
        RoleLeaseKind::Lease if at + ttl > claim_labeled_at => {
            // The liveness rule's yield check (`earliest_live_holder`): a
            // later yield of the same identity ended this lease.
            let yielded = rows.iter().any(|y| {
                parse_role_lease(&y.body).is_some_and(|q| {
                    q.kind == RoleLeaseKind::Yield
                        && y.id > newest.id
                        && q.host == record.host
                        && q.sweep == record.sweep
                })
            });
            if yielded {
                return E::Absent;
            }
            E::Expired {
                age_minutes: (now - at).num_seconds() as f64 / 60.0,
            }
        }
        // Released or yielded before the application, or a lease whose TTL
        // had already ended by then: not this claim's lease.
        _ => E::Absent,
    }
}

// ---------------------------------------------------------------------------
// Pure: the decision
// ---------------------------------------------------------------------------

/// Why a `loom:curating` claim was left alone. Every variant is a
/// deliberate keep — none of the uncertain or live cases permits stripping
/// another Curator's claim. (The unreadable-lease case is refused by the
/// forge-side caller BEFORE the decision, never an enum arm here — the same
/// place [`super::forge::LeaseProbe::ReadFailed`] is handled for the
/// building pass. An unreadable label history is dropped the same way; only
/// a history that is inconsistent, or ties a record to the claim boundary,
/// reaches the decision, as [`Self::ClaimBoundaryUnknown`].)
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum CuratingKeepReason {
    /// `loom:frozen`: no write at all, not even the claim removal (#11743).
    FrozenItem,
    /// A trusted, live Curator lease backs the claim.
    LeaseLive { age_minutes: f64 },
    /// No trusted lease record exists (the attended path takes none).
    NoLeaseRecord,
    /// A trusted record predates the label and the label history cannot
    /// place it in the current claim (#16614).
    ClaimBoundaryUnknown,
    /// The claim's `labeled` timestamp could not be read.
    ClaimAgeUnknown,
    /// The claim is younger than the arbitration threshold
    /// (`stale_after_minutes`), stale lease or not.
    ClaimTooFresh {
        age_minutes: f64,
        stale_minutes: f64,
    },
    /// The claim label is gone from the (fresh) label set — a concurrent
    /// repair already completed; nothing to do.
    ClaimAlreadyGone,
}

/// What the pass does with one discovered `loom:curating` claim.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum CuratingAction {
    Keep(CuratingKeepReason),
    /// Remove `loom:curating` only; `recuration_record` says whether the
    /// approval-provenance record must be posted.
    RemoveClaim {
        recuration_record: bool,
    },
}

/// Decide one claim. Pure, total, fully unit-testable — the forge-side
/// caller supplies the inputs and re-derives the write against a fresh
/// label read before touching anything.
///
/// `labels` are the issue's current labels (from the discovery listing),
/// `claim_labeled_at` the claim label's own most recent `labeled` event
/// (`None` when unreadable), `lease` the classified trusted-lease evidence,
/// `stale_minutes` the resolved `stale_after_minutes` for `loom:curating`.
pub(super) fn decide_curating_claim(
    labels: &[String],
    claim_labeled_at: Option<DateTime<Utc>>,
    lease: CuratorLeaseEvidence,
    now: DateTime<Utc>,
    stale_minutes: f64,
) -> CuratingAction {
    use CuratingAction as A;
    use CuratingKeepReason as K;
    if crate::work_finder::is_frozen(labels) {
        return A::Keep(K::FrozenItem);
    }
    match lease {
        CuratorLeaseEvidence::Live { age_minutes } => {
            return A::Keep(K::LeaseLive { age_minutes });
        }
        CuratorLeaseEvidence::Absent => return A::Keep(K::NoLeaseRecord),
        CuratorLeaseEvidence::ClaimBoundaryUnknown => return A::Keep(K::ClaimBoundaryUnknown),
        // Released / Expired / Yielded fall through to the age gate.
        _ => {}
    }
    let Some(labeled_at) = claim_labeled_at else {
        return A::Keep(K::ClaimAgeUnknown);
    };
    let age_minutes = (now - labeled_at).num_seconds() as f64 / 60.0;
    if age_minutes < stale_minutes {
        return A::Keep(K::ClaimTooFresh {
            age_minutes,
            stale_minutes,
        });
    }
    if labels.iter().any(|label| label == CLAIM) {
        A::RemoveClaim {
            recuration_record: needs_recuration(labels),
        }
    } else {
        A::Keep(K::ClaimAlreadyGone)
    }
}

/// Whether the approval's provenance on a released claim cannot be
/// established from the label set: an `loom:issue` without the
/// `loom:curated` a completed curation leaves behind is either a later,
/// earned approval or the #14811 requeue's unearned injection, and the
/// labels alone cannot tell them apart. (`loom:triage` beside them is an
/// unrelated earlier label and changes nothing.)
fn needs_recuration(labels: &[String]) -> bool {
    let has = |name: &str| labels.iter().any(|l| l == name);
    has("loom:issue") && !has("loom:curated")
}

/// The re-curation record's body. Posted BEFORE the label edit so a partial
/// repair (record posted, edit failed) retries the edit without duplicating
/// the record on the next pass.
fn recuration_record_body(lease: &CuratorLeaseEvidence, now: DateTime<Utc>) -> String {
    format!(
        "{RECURATION_MARKER_PREFIX} claim={CLAIM} -->\n\
         Loom's claim reconciliation found a stale `{CLAIM}` claim on this issue at \
         {now} ({lease}).\n\n\
         The issue also carries `loom:issue`, and the claim's history cannot establish \
         whether that approval was earned before the claim went stale. The reconciler does not \
         change approval labels. **A Curator must re-run curation, or a \
         maintainer must confirm the approval, before this issue is built.**\n\n\
         See #14816 (parent #14811) for the incident and the recovery design."
    )
}

// ---------------------------------------------------------------------------
// Forge glue
// ---------------------------------------------------------------------------

/// One trusted-lease comments read: the `role=curator` records of the
/// `loom:pr-lease` family, plus whether a re-curation record already exists.
pub(super) enum CuratorLeaseRead {
    Records {
        rows: Vec<RoleLeaseRow>,
        recuration_recorded: bool,
    },
    /// The comments read itself failed — carries no information about the
    /// lease (never treated as absence).
    ReadFailed,
}

/// Read one issue's trusted Curator-lease records and any existing
/// re-curation record in a single REST comments walk. Only a trusted
/// author's records count (#9548); an untrusted record reads as absent.
fn fetch_curator_lease_read(
    gh_bin: &Path,
    root: &Path,
    issue: u32,
    claim_labeled_at: DateTime<Utc>,
) -> CuratorLeaseRead {
    let path = format!("repos/{{owner}}/{{repo}}/issues/{issue}/comments?per_page=100");
    let jq = format!(
        ".[] | select(.body | startswith(\"<!-- loom:pr-lease role={ROLE}\") or \
         startswith(\"<!-- loom:pr-lease-yield role={ROLE}\") or \
         startswith(\"<!-- loom:pr-lease-released role={ROLE}\") or \
         startswith(\"{RECURATION_MARKER_PREFIX}\")) | {{id, created_at, updated_at, body, {}}}",
        crate::comment_trust::records::AUTHOR_JQ
    );
    let Some(stdout) =
        gh_call::ok_stdout(gh_call::read("claim.curating_comments", gh_bin, root).args([
            "api",
            &path,
            "--paginate",
            "--jq",
            &jq,
        ]))
    else {
        return CuratorLeaseRead::ReadFailed;
    };
    let Some(trusted) = crate::comment_trust::TrustPolicy::for_root(root).trusted_records(&stdout)
    else {
        return CuratorLeaseRead::ReadFailed;
    };
    let mut rows = Vec::new();
    let mut recuration_recorded = false;
    for v in trusted {
        let Some(body) = v.get("body").and_then(|b| b.as_str()) else {
            continue;
        };
        if body.starts_with(RECURATION_MARKER_PREFIX) {
            // Later edits to an earlier claim's note do not document this repair.
            recuration_recorded |= v["created_at"]
                .as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .is_some_and(|at| at > claim_labeled_at);
            continue;
        }
        let (Some(id), Some(at)) = (
            v.get("id").and_then(|i| i.as_u64()),
            v.get("updated_at")
                .and_then(|s| s.as_str())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok()),
        ) else {
            continue;
        };
        rows.push(RoleLeaseRow {
            id,
            updated_at: at.with_timezone(&Utc),
            body: body.to_string(),
        });
    }
    CuratorLeaseRead::Records {
        rows,
        recuration_recorded,
    }
}

/// The claim's most recent application from its label history — the value
/// [`forge::fetch_claim_labeled_at`] returns, from the read this pass makes
/// instead (#16614). `None` when the history is unreadable or names no
/// application.
fn latest_application(history: Option<&[ClaimLabelEvent]>) -> Option<DateTime<Utc>> {
    history?.iter().filter(|e| e.labeled).map(|e| e.at).max()
}

/// One reconciliation pass over one workspace's open `loom:curating`
/// claims. Best-effort and bounded exactly like the issue-side building
/// pass: any `gh` failure for one issue is logged at `warn` and skipped,
/// never propagated (one repo's forge hiccup must not block the daemon).
/// Self-logging; returns nothing (see the module docs for why).
pub(super) fn reconcile_curating_claims(gh_bin: &Path, root: &Path) {
    let listing = crate::forge_listing::list_issues_only_cached_as(
        "claim_reconciliation",
        gh_bin,
        Some(root),
        None,
        CLAIM,
        "open",
    );
    let issues = match listing {
        Ok(v) => v,
        Err(e) => {
            log::warn!("claim_reconciliation: curating pass {}: {e}", root.display());
            crate::rate_limit_breaker::global_observe_failure(
                &e.to_string(),
                "claim_reconciliation",
            );
            return;
        }
    };
    // Defense in depth against a claim-label backlog turning one tick into a
    // `gh`-API storm — same bound as the building pass.
    let issues: Vec<(u32, Vec<String>)> = issues
        .into_iter()
        .take(super::MAX_ISSUES_PER_WORKSPACE as usize)
        .map(|r| (r.number, r.labels))
        .collect();
    if issues.is_empty() {
        return;
    }
    let now = Utc::now();
    let stale_minutes =
        crate::claim_liveness::stale_after_minutes(CLAIM).unwrap_or(DEFAULT_STALE_CURATING_MINUTES);
    let ttl_minutes = super::resolve_lease_ttl_minutes();
    let mut checked = 0usize;
    let mut released = 0usize;
    for (number, labels) in issues {
        checked += 1;
        if !labels.iter().any(|label| label == CLAIM) || crate::work_finder::is_frozen(&labels) {
            continue;
        }
        let history = forge::fetch_claim_label_history(gh_bin, root, number, CLAIM);
        let Some(labeled_at) = latest_application(history.as_deref()) else {
            continue;
        };
        if (now - labeled_at).num_seconds() as f64 / 60.0 < stale_minutes {
            continue;
        }
        let confirm =
            || read_current_release(gh_bin, root, number, labeled_at, stale_minutes, ttl_minutes);
        let Some(release) = confirm() else {
            continue;
        };
        if release.record_needed {
            if let Err(e) = post_recuration_record(gh_bin, root, number, &release.lease, now) {
                log::warn!(
                    "claim_reconciliation: could not confirm the re-curation record for \
                     #{number} in {}: {e}; keeping {CLAIM} for retry (#14816)",
                    root.display(),
                );
                continue;
            }
            // The comment POST can race a renewal, a new claim, or a hold.
            if confirm().is_none() {
                continue;
            }
        }
        match remove_claim(gh_bin, root, number) {
            Ok(()) => {
                released += 1;
                log::warn!(
                    "claim_reconciliation: released stale {CLAIM} from #{number} in {} \
                     ({}) (#14816)",
                    root.display(),
                    release.lease,
                );
            }
            Err(e) => {
                log::warn!(
                    "claim_reconciliation: failed to release {CLAIM} from #{number} in {}: {e}",
                    root.display(),
                );
            }
        }
    }
    if released > 0 {
        log::info!(
            "claim_reconciliation: curating pass checked {checked} {CLAIM} issue(s) in {}, \
             released {released} stale claim(s) (#14816)",
            root.display(),
        );
    } else {
        log::debug!(
            "claim_reconciliation: curating pass checked {checked} {CLAIM} issue(s) in {}, \
             nothing to release",
            root.display(),
        );
    }
}

/// What the captain's record allows this pass to do with one claim (#18065).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptainVerdict {
    /// A row stands, or the captain could not say: touch nothing.
    Keep,
    /// The thread decides, as ever; with the end of the item's last
    /// record-only claim when the captain remembers one.
    Forge(Option<DateTime<Utc>>),
}

/// Read the captain's answer for one claim. `fleet` is whether this host is
/// in fleet mode: outside it there is nothing to ask, and no answer is not a
/// reason to keep. Pure.
fn captain_verdict(fleet: bool, held: Option<&Held>, now: DateTime<Utc>) -> CaptainVerdict {
    if !fleet {
        return CaptainVerdict::Forge(None);
    }
    match held {
        None | Some(Held::Row { .. } | Held::Rebuilding) => CaptainVerdict::Keep,
        Some(Held::Free) => CaptainVerdict::Forge(None),
        Some(Held::Lapsed { ended_ago_s }) => CaptainVerdict::Forge(
            i64::try_from(*ended_ago_s)
                .ok()
                .and_then(chrono::Duration::try_seconds)
                .map(|ago| now - ago),
        ),
    }
}

/// The evidence of a claim the thread shows nothing for, when a record-only
/// claim `ended` after the label was applied; any other evidence stands.
/// Pure.
fn with_captain_end(
    lease: CuratorLeaseEvidence,
    claim_labeled_at: DateTime<Utc>,
    ended: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> CuratorLeaseEvidence {
    match ended {
        Some(end) if lease == CuratorLeaseEvidence::Absent && claim_labeled_at < end => {
            CuratorLeaseEvidence::CaptainEnded {
                age_minutes: (now - end).num_seconds() as f64 / 60.0,
            }
        }
        _ => lease,
    }
}

struct CurrentRelease {
    lease: CuratorLeaseEvidence,
    record_needed: bool,
}

/// Recheck the same claim and read current trusted lease evidence just
/// before a write. A new claim, renewed lease, uncertain read or frozen
/// item keeps the claim discoverable for another pass. The label history is
/// re-read here too: a removal or a new application since discovery moves
/// the claim boundary the decision rests on (#16614).
fn read_current_release(
    gh_bin: &Path,
    root: &Path,
    issue: u32,
    expected_labeled_at: DateTime<Utc>,
    stale_minutes: f64,
    ttl_minutes: f64,
) -> Option<CurrentRelease> {
    // #18065: the captain's record first: a row spares every forge read.
    let fleet = worker::host_endpoint(root).is_some();
    let held = fleet.then(|| worker::held(root, issue)).flatten();
    let CaptainVerdict::Forge(record_only_end) = captain_verdict(fleet, held.as_ref(), Utc::now())
    else {
        log::debug!(
            "claim_reconciliation: keeping {CLAIM} on #{issue} in {} — the captain holds it or \
             cannot say ({held:?}) (#18065)",
            root.display(),
        );
        return None;
    };
    let labels = match forge::issue_label_names(gh_bin, root, issue) {
        Ok(labels) => labels,
        Err(error) => {
            log::warn!(
                "claim_reconciliation: could not read #{issue} in {} before releasing \
                 {CLAIM}: {error}; retrying next pass (#14816)",
                root.display(),
            );
            return None;
        }
    };
    if !labels.iter().any(|label| label == CLAIM) || crate::work_finder::is_frozen(&labels) {
        return None;
    }
    let history = forge::fetch_claim_label_history(gh_bin, root, issue, CLAIM);
    if latest_application(history.as_deref()) != Some(expected_labeled_at) {
        return None;
    }
    let CuratorLeaseRead::Records {
        rows,
        recuration_recorded,
    } = fetch_curator_lease_read(gh_bin, root, issue, expected_labeled_at)
    else {
        log::warn!(
            "claim_reconciliation: could not verify the Curator lease on #{issue} in {} before \
             releasing {CLAIM}; retrying next pass (#14816)",
            root.display(),
        );
        return None;
    };
    let now = Utc::now();
    let lease =
        classify_curator_lease(&rows, expected_labeled_at, history.as_deref(), now, ttl_minutes);
    let lease = with_captain_end(lease, expected_labeled_at, record_only_end, now);
    match decide_curating_claim(&labels, Some(expected_labeled_at), lease, now, stale_minutes) {
        CuratingAction::Keep(reason) => {
            log::debug!(
                "claim_reconciliation: keeping {CLAIM} on #{issue} in {} — {reason:?} ({lease}) (#14816)",
                root.display(),
            );
            None
        }
        CuratingAction::RemoveClaim { recuration_record } => Some(CurrentRelease {
            lease,
            record_needed: recuration_record && !recuration_recorded,
        }),
    }
}

fn remove_claim(gh_bin: &Path, root: &Path, issue: u32) -> anyhow::Result<()> {
    let path = format!("repos/{{owner}}/{{repo}}/issues/{issue}/labels/loom%3Acurating");
    let out = gh_call::output(
        gh_call::write("claim.curating_release", gh_bin, root).args(["api", "-X", "DELETE", &path]),
    )?;
    if !out.status.success() {
        let (root, err) = (root.display(), gh_call::stderr(&out));
        anyhow::bail!("removing {CLAIM} failed for #{issue} in {root}: {err}");
    }
    Ok(())
}

/// Post the re-curation record and require its Forge-assigned comment ID.
fn post_recuration_record(
    gh_bin: &Path,
    root: &Path,
    issue: u32,
    lease: &CuratorLeaseEvidence,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let path = format!("repos/{{owner}}/{{repo}}/issues/{issue}/comments");
    let body = recuration_record_body(lease, now);
    let out = gh_call::output(
        gh_call::write("claim.curating_recuration_comment", gh_bin, root)
            .args(["api", "-X", "POST", &path, "-f", &format!("body={body}")])
            .args(["--jq", ".id"]),
    )?;
    if !out.status.success() {
        let (root, err) = (root.display(), gh_call::stderr(&out));
        anyhow::bail!("re-curation record post failed for #{issue} in {root}: {err}");
    }
    if !String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .is_ok_and(|id| id > 0)
    {
        anyhow::bail!("re-curation record post returned no comment ID for #{issue}");
    }
    Ok(())
}

#[cfg(test)]
#[path = "curating_reclaim_tests.rs"]
mod tests;
