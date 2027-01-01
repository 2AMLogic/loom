//! The inputs a PR or Champion issue step saw, as one comparable value.
//!
//! Workers send an [`InputFingerprint`] with each comparable no-progress
//! release and each new claim. The captain can end a hold early when an
//! input changes ([`crate::fleet_dispatch::table`], #16722, #18137).
//!
//! # Fields
//!
//! Each field is `Some(value)` when it was read (an empty set has a value of
//! its own, see [`labels_field`] and [`trusted_field`]) and `None` when it
//! could not be read (a failed or budget-truncated read). The two are never
//! confused: a PR fingerprint with any field the kind uses unread is
//! **incomplete**, and an incomplete fingerprint on either side compares as
//! [`Comparison::Incomparable`], which keeps the time-only behaviour.
//!
//! Issue promotion and re-evaluation share a hold (#18137). Their inputs
//! are the normalized labels and the named blockers' states. A label
//! change is independent of a failed blocker read. Missing states never
//! establish a change or equality.
//!
//! - `head`: the PR head SHA.
//! - `base`: the base branch SHA. Used for the kinds in [`BASE_KINDS`]: the
//!   ordinary merge, where a new base can make a refused merge go, and the
//!   Doctor, whose no-op on an inherited-red base must see the fix land
//!   there. A hold re-evaluation does not read it (#17692, [`BASE_KINDS`]).
//! - `labels`: [`labels_field`] — the PR's labels with retired names read as
//!   their replacement and the claim labels (`kind: claim` in the label
//!   registry: `loom:reviewing`, `loom:treating`, …) left out.
//! - `checks`: the required-check rollup at the head, as
//!   [`crate::judge_backstop::HeadCi::fingerprint`] spells it (pending flag
//!   plus a digest of the failing set).
//! - `trusted`: a versioned value containing the digest of trusted comments
//!   by id, last edit and body (excluding bookkeeping), trusted formal reviews by
//!   id, body and state, and the effective authorization digest for a hold
//!   re-evaluation. Older captains compare this field as an opaque string.
//!   Older workers sent only the comment digest and cannot establish equality.
//!
//! # Where the worker gets them
//!
//! A worker computes a fingerprint at claim time from what its draw already
//! read ([`crate::step_dispatch::gather`]). Its no-progress release uses
//! those inputs ([`release_carries_inputs`]), and only when the claim's own CI
//! read supports the ending ([`release_ci_requirement`]). Claim labels and lease records
//! are bookkeeping. Doctor appends the forge identity of its own evidence
//! comment to the claim-time digest. An independent input that arrived while
//! the run was going still reads as a change on the next claim.
//!
//! Pure: no I/O.

use crate::short_hash::short_sha16 as digest;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// PR step kinds compared by input, also the scope of the PR read counters.
pub const SCOPED_KINDS: [&str; 4] = [
    "judge",
    "doctor",
    "champion_merge",
    "champion_hold_reevaluate",
];

/// Both issue kinds run under the same `champion_promote` role.
pub(crate) fn issue_kind(kind: &str) -> bool {
    matches!(kind, "champion_promote" | "champion_reevaluate")
}

/// The scoped kinds for which the base SHA is an input: the ordinary merge,
/// and the Doctor (a no-op on a red base it inherited waits for the fix to
/// land on that base, #16722).
///
/// A hold re-evaluation is not one (#17692). What ends a Champion hold is on
/// the PR: a new head, a trusted comment or review after the notice, an
/// explicit release, a changed standing authorization
/// (`champion-pr-merge.md`, "Sticky holds"). None of the three hold kinds
/// ([`crate::champion_hold::standing_hold`]) names the base as a release.
/// While it was an input here, every merge to the base branch changed
/// [`InputFingerprint::revision`], and with it the forge rung's `inputs`
/// hash ([`super::reeval_ladder::HoldObservation`]) and both of the
/// captain's checks, so each merge restarted Champion on a held PR whose
/// thread had ever been answered. The one Champion rule that reads base
/// content, the resync waiver's `.github/labels.yml` and `.gitignore` proof,
/// runs inside a pass that something else started; a hold at its recorded
/// head with nothing newer on it was never drawn for a base move
/// (`gather::hold_at_recorded_head` passes it before any comparison).
pub const BASE_KINDS: [&str; 2] = ["doctor", "champion_merge"];

/// Comment markers the dispatch itself writes while it holds or gives back
/// an item. A comment carrying one is the run's own bookkeeping, never a new
/// input: a step's lease record, renewal or release must not read as a
/// change to the PR.
pub const BOOKKEEPING_MARKERS: [&str; 6] = [
    "<!-- loom:lease",
    "<!-- loom:pr-lease",
    "<!-- loom:claim-activity",
    "<!-- loom:standdown",
    "<!-- loom:roll-step-release",
    "<!-- loom:roll-requeue",
];

/// What the claim's own CI read showed at the head. A worker-local
/// observation: it never travels and is never compared. It decides whether a
/// release that turns on CI may send the claim's inputs
/// ([`release_ci_requirement`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CiSeen {
    /// Not recorded (a fingerprint off the wire, or one built by hand).
    #[default]
    Unknown,
    /// Settled, nothing failing.
    Green,
    /// Still running.
    Pending,
    /// Settled with a failure, or any state not named above.
    Other,
}

impl CiSeen {
    /// From a worklist check summary's state.
    #[must_use]
    pub fn from_summary_state(state: &str) -> Self {
        match state.trim().to_ascii_lowercase().as_str() {
            "success" => Self::Green,
            "pending" => Self::Pending,
            _ => Self::Other,
        }
    }
}

/// The inputs one step saw. See the module docs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InputFingerprint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<String>,
    /// Sorted, repository-qualified blocker identities and confirmed states.
    /// An observed empty set has a digest. An incomplete read has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blockers: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted: Option<String>,
    /// Champion observed a release of a recorded hold, with or without the
    /// blocking label still present. May accompany a head-only claim.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub released_hold: bool,
    /// Which release Champion evaluated. Absent on older workers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_observation: Option<super::reeval_ladder::HoldObservation>,
    /// The CI state behind `checks`, kept on the claiming worker only.
    #[serde(skip)]
    pub ci: CiSeen,
    /// The sequencing label was present in the worker's claim-time label set.
    /// Like `ci`, this only decides whether a release may use those inputs.
    #[serde(skip)]
    pub sequenced: bool,
}

/// Equality covers the wire fields. The worker uses `ci` and `sequenced`
/// locally to decide which releases may send the claim's inputs.
impl PartialEq for InputFingerprint {
    fn eq(&self, other: &Self) -> bool {
        self.released_hold == other.released_hold
            && self.blockers == other.blockers
            && self.hold_observation == other.hold_observation
            && (&self.head, &self.base, &self.labels, &self.checks, &self.trusted)
                == (&other.head, &other.base, &other.labels, &other.checks, &other.trusted)
    }
}

impl Eq for InputFingerprint {}

/// How two fingerprints of one kind compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Comparison {
    /// Every input the kind uses was read on both sides, and all match.
    Equal,
    /// A comparable input differs.
    Changed,
    /// The kind is out of scope, or an input was not read on one side: the
    /// fingerprints prove nothing either way.
    Incomparable,
}

/// Whether `kind` is compared by input.
#[must_use]
pub fn is_scoped(kind: &str) -> bool {
    SCOPED_KINDS.contains(&kind) || issue_kind(kind)
}

/// Whether `kind`'s base SHA is an input ([`BASE_KINDS`]).
#[must_use]
pub fn needs_base(kind: &str) -> bool {
    BASE_KINDS.contains(&kind)
}

/// The no-progress releases whose inputs a worker sends, per kind
/// (`(kind, release outcome, outcome-line reason)`; `*` matches any reason).
/// Only a clean outcome whose writes can be accounted for. A failure, a peer's claim, a moved head or
/// any reason not listed sends none, and its hold stays time-only. The
/// captain's [`crate::fleet_dispatch::table::INPUT_HOLD_OUTCOMES`] is the
/// backstop for an older or misbehaving worker.
///
/// The Judge's Stale-Read Gate ending (`gate-refused:stale-read`, a run that
/// stopped because the linked issue changed under it) is deliberately absent:
/// the next Judge dispatch must start after the change, and the linked
/// issue's comments and body are not an input here.
///
/// The Doctor's `no_fix_needed` ending found nothing to repair in the
/// feedback it read. Its release needs a receipt for the proof it posted.
/// Champion issue steps send on a `blocked` verdict. Their park and
/// rung are outside the fingerprint. Champion PR steps send on a `requeued`
/// stop at a gate whose wait ends on an input the fingerprint reads
/// ([`INPUT_GATES`]; the gate rides beside the outcome word, so
/// [`release_carries_inputs`] takes it apart), and a hold re-evaluation that
/// kept the hold (`held`: the notice already stands at that head, so the run
/// posts nothing). A first hold, a `skipped` stop and a `requeued` stop at
/// any other gate write to the PR or turn on a read, a placement or a wait
/// no input records, so they send none.
pub const INPUT_RELEASES: [(&str, &str, &str); 9] = [
    ("champion_promote", "noop", "blocked"),
    ("champion_reevaluate", "noop", "blocked"),
    // CI was still running at the head (`ci_pending`): the captain's flat
    // `ci_wait` hold, lifted by the rollup changing.
    ("judge", "ci_wait", "ci_pending"),
    // A verdict already stands at this head (gate 2).
    ("judge", "noop", "already_judged"),
    // `judge-fallback-guard.sh` declined the fallback review.
    ("judge", "noop", "fallback_skip"),
    // The Judge feedback named nothing to repair.
    ("doctor", "noop", "no_fix_needed"),
    // CI is still running, or the claim observed the sequencing label.
    ("champion_merge", "ci_wait", "requeued"),
    ("champion_hold_reevaluate", "ci_wait", "requeued"),
    // The hold stands at its recorded head: no notice, no label change.
    ("champion_hold_reevaluate", "noop", "held"),
];

/// The Champion `requeued` gates whose wait ends on an input the fingerprint
/// reads (#16722): CI still running at the head, or a confirmed sequencing
/// hold whose label was present in the claim. A sequencing label added during
/// the run can be removed again without changing any claim-time input.
/// Exit 5 checks the required contexts. A missing context turning green
/// can leave the observed rollup green, so that wait stays time-only. A
/// generic exit 7 may be an unavailable merge queue and also stays timed. Every
/// other gate is a read that failed (`facts_unread`), a placement or guard
/// miss (`broker_unavailable`, `host_checkout_required`, `pin_missing`,
/// `guard_refused`), a wait that
/// ends on time alone (`mergeable_unknown`), a moved head, or a mixed class
/// (`janitor_rc3`, `verdict_rc11`): an incomplete read or a host-specific
/// failure does not establish an unchanged PR, so none of them sends inputs.
pub const INPUT_GATES: [&str; 2] = ["ci_pending", "sequenced_hold"];

/// Whether a `kind` step that released `outcome` with outcome-line `reason`
/// sends its inputs ([`INPUT_RELEASES`]). `gate` is the bounded gate a
/// Champion `requeued` / `skipped` line named (`champion-targeted.md`), which
/// decides for a Champion wait ([`INPUT_GATES`]); no other kind has one.
/// Pure.
#[must_use]
pub fn release_carries_inputs(
    kind: &str,
    outcome: &str,
    reason: Option<&str>,
    gate: Option<&str>,
) -> bool {
    let reason = reason.map(|r| r.trim().replace('-', "_"));
    let listed = INPUT_RELEASES.iter().any(|(k, o, r)| {
        *k == kind && *o == outcome.trim() && (*r == "*" || reason.as_deref() == Some(*r))
    });
    let champion_wait = kind.starts_with("champion_") && reason.as_deref() == Some("requeued");
    listed && (!champion_wait || gate.is_some_and(|g| INPUT_GATES.contains(&g.trim())))
}

/// The CI state a claim must itself have seen for its release to send
/// inputs, for the endings whose answer turns on CI the fingerprint may not
/// hold (#16722). `None`: no such condition.
///
/// - A `ci_pending` wait (the Judge's, and a Champion `requeued` at that
///   gate) stores the claim's `checks`. Unless that value is the pending
///   state the role saw, CI concluding moves nothing: a claim drawn on a
///   green summary before a re-run started would compare equal after the
///   re-run ends. Such a release sends none and keeps the flat timer.
/// - A Doctor `no_fix_needed` beside CI that is not green may rest on a
///   failure inherited from the base branch. A re-run there changes no
///   input, so the retry stays timed.
#[must_use]
pub fn release_ci_requirement(
    kind: &str,
    reason: Option<&str>,
    gate: Option<&str>,
) -> Option<CiSeen> {
    let reason = reason.map(|r| r.trim().replace('-', "_"));
    match (kind, reason.as_deref()) {
        ("judge", Some("ci_pending")) => Some(CiSeen::Pending),
        ("doctor", Some("no_fix_needed")) => Some(CiSeen::Green),
        (k, Some("requeued"))
            if k.starts_with("champion_") && gate.map(str::trim) == Some("ci_pending") =>
        {
            Some(CiSeen::Pending)
        }
        _ => None,
    }
}

impl InputFingerprint {
    /// The inputs a PR kind uses, in a fixed order.
    fn pr_inputs(&self, kind: &str) -> Vec<Option<&str>> {
        let mut v = vec![
            self.head.as_deref(),
            self.labels.as_deref(),
            self.checks.as_deref(),
            self.trusted.as_deref(),
        ];
        if needs_base(kind) {
            v.push(self.base.as_deref());
        }
        if kind == "champion_merge" && self.released_hold {
            v.push(Some("released_hold"));
        }
        v
    }

    /// Whether every input `kind` uses was read. An empty head or base SHA
    /// is a malformed read, not an observation.
    #[must_use]
    pub fn is_complete_for(&self, kind: &str) -> bool {
        if issue_kind(kind) {
            return self.labels.is_some() && self.blockers.is_some();
        }
        let shas_ok = self.head.as_deref().is_some_and(|h| !h.is_empty())
            && (!needs_base(kind) || self.base.as_deref().is_some_and(|b| !b.is_empty()));
        let components = if kind == "champion_hold_reevaluate" {
            3
        } else {
            2
        };
        let trusted_read = self
            .trusted
            .as_deref()
            .and_then(|v| v.strip_prefix(TRUSTED_VERSION))
            .is_some_and(|v| {
                v.split('/')
                    .take(components)
                    .filter(|s| !s.is_empty())
                    .count()
                    == components
            });
        shas_ok && trusted_read && self.pr_inputs(kind).iter().all(Option::is_some)
    }

    /// Compact identity for a worker-side cooldown. Include exactly the fields
    /// the captain compares, plus the kind (two Champion kinds share a role).
    pub(crate) fn revision(&self, kind: &str) -> Option<u64> {
        if issue_kind(kind) {
            // Labels are comparable even when blocker state was unavailable.
            return revision(&(kind, self.labels.as_ref()?, self.blockers));
        }
        if !is_scoped(kind) || !self.is_complete_for(kind) {
            return None;
        }
        revision(&(kind, self.pr_inputs(kind)))
    }

    /// Identity of a claim for the worker's cached captain refusal. A
    /// release-only claim gets one recheck even after an unread claim.
    pub(crate) fn claim_revision(&self, kind: &str) -> Option<u64> {
        // A park's release alone omits the label changes the captain sees.
        if let Some(seen) = self.hold_observation.filter(|_| !issue_kind(kind)) {
            return revision(&(kind, &self.head, seen));
        }
        self.revision(kind).or_else(|| {
            if self.verified_hold_release(kind) {
                revision(&(kind, &self.head, "released_hold"))
            } else {
                None
            }
        })
    }

    pub(crate) fn verified_hold_release(&self, kind: &str) -> bool {
        matches!(kind, "champion_merge" | "champion_hold_reevaluate")
            && self.released_hold
            && self.head.as_deref().is_some_and(|head| !head.is_empty())
    }

    /// Compare `self` with `other` for a step of `kind` (module docs).
    #[must_use]
    pub fn compare(&self, other: &Self, kind: &str) -> Comparison {
        if issue_kind(kind) {
            return match (&self.labels, &other.labels, self.blockers, other.blockers) {
                (Some(a), Some(b), _, _) if a != b => Comparison::Changed,
                (Some(_), Some(_), Some(a), Some(b)) if a == b => Comparison::Equal,
                (Some(_), Some(_), Some(_), Some(_)) => Comparison::Changed,
                _ => Comparison::Incomparable,
            };
        }
        if !is_scoped(kind) || !self.is_complete_for(kind) || !other.is_complete_for(kind) {
            return Comparison::Incomparable;
        }
        if self.pr_inputs(kind) == other.pr_inputs(kind) {
            Comparison::Equal
        } else {
            Comparison::Changed
        }
    }
}

// Legacy workers sent `t<count>:<digest>`. A new captain treats those
// fingerprints as incomplete, including when both sides came from old workers.
const TRUSTED_VERSION: &str = "v2/";

/// All trusted inputs travel in the field the original captain compares.
/// Each component is already a digest produced from a complete observation.
pub(crate) fn trusted_inputs(comments: &str, reviews: &str, hold_auth: Option<&str>) -> String {
    let mut field = format!("{TRUSTED_VERSION}{comments}/{reviews}");
    if let Some(auth) = hold_auth {
        field.push('/');
        field.push_str(auth);
    }
    field
}

/// Hash structured inputs with their boundaries intact.
pub(crate) fn revision(value: &impl Serialize) -> Option<u64> {
    let bytes = serde_json::to_vec(value).ok()?;
    Some(u64::from_be_bytes(Sha256::digest(bytes)[..8].try_into().ok()?))
}

/// Whether `name` is a claim label: the dispatch's own bookkeeping while a
/// step runs, never an input.
#[must_use]
pub fn is_bookkeeping_label(name: &str) -> bool {
    crate::label_registry::Registry::embedded()
        .with_kind("claim")
        .contains(&name)
}

/// The `labels` field for an item carrying `labels`: retired names read as their
/// replacement (a retired label with none is dropped), claim labels left out,
/// then sorted and de-duplicated, so the order the forge lists them in and an
/// unmigrated alias never read as a change. No labels at all is an observed
/// value of its own.
#[must_use]
pub fn labels_field<'a>(labels: impl IntoIterator<Item = &'a str>) -> String {
    let reg = crate::label_registry::Registry::embedded();
    let mut names: Vec<String> = labels
        .into_iter()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .filter_map(|n| match reg.get_retired(n) {
            Some(r) => r.replaced_by.clone(),
            None => Some(n.to_string()),
        })
        .filter(|n| !is_bookkeeping_label(n))
        .collect();
    names.sort();
    names.dedup();
    format!("l{}:{}", names.len(), digest(&names.join("\n")))
}

/// Whether a comment `body` is the dispatch's own bookkeeping: it carries a
/// [`BOOKKEEPING_MARKERS`] marker as markup. A marker a person quotes (inside
/// a fenced code block, on a `>` quote line, or in an inline code span) does
/// not count, so a human comment that quotes a lease record is still an
/// input.
#[must_use]
pub fn is_bookkeeping_comment(body: &str) -> bool {
    crate::merge_pr::refs::strip_fenced_code_blocks(body)
        .lines()
        .filter(|line| !line.trim_start().starts_with('>'))
        .any(|line| {
            BOOKKEEPING_MARKERS.iter().any(|m| {
                line.match_indices(m)
                    .any(|(at, _)| !line[..at].ends_with('`'))
            })
        })
}

/// The `trusted` field for the trusted comments and reviews `entries`, each
/// `(id, body)`: the caller has already kept only trusted authors, and names
/// each entry so comment and review ids cannot collide (e.g. `c123`,
/// `r456`). Bookkeeping comments are left out; the rest are sorted by id, so
/// any new trusted input (a review at the same head included) changes the
/// value and a lease renewal does not. None at all is an observed value of
/// its own.
#[must_use]
pub fn trusted_field<'a>(entries: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let mut ids: Vec<&str> = entries
        .into_iter()
        .filter(|(_, body)| !is_bookkeeping_comment(body))
        .map(|(id, _)| id)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    format!("t{}:{}", ids.len(), digest(&ids.join("\n")))
}

/// The `trusted` field for the trusted comment objects `comments` (REST
/// issue comments, already filtered to trusted authors): each named
/// by ID, update time and body digest. Two edits can share a forge timestamp.
/// `None` (unread) when a comment carries no id or body: a listing that
/// cannot be read whole proves nothing. Pure.
#[must_use]
pub fn trusted_from_comments<'a>(
    comments: impl IntoIterator<Item = &'a serde_json::Value>,
) -> Option<String> {
    let entries = comments
        .into_iter()
        .map(|c| {
            let id = c.get("id")?.as_u64()?;
            let body = c.get("body")?.as_str()?;
            let edited = c
                .get("updated_at")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            Some((format!("c{id}@{edited}:{}", digest(body)), body))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(trusted_field(entries.iter().map(|(id, body)| (id.as_str(), *body))))
}

/// A Champion re-evaluation can post a new hold notice itself. Only inputs
/// external to that run can release its new rung.
pub(crate) fn hold_comments(
    comments: &[serde_json::Value],
    ratification_stamp: Option<&str>,
) -> Option<String> {
    let thread = trusted_from_comments(comments.iter().filter(|c| {
        !c["body"].as_str().is_some_and(|body| {
            crate::champion_hold::is_champion_output(body)
                || (ratification_stamp.is_some() && crate::champion_hold::is_key_marker(body))
        })
    }))?;
    // Only the effective, scoped keys can release a ratification episode.
    Some(match ratification_stamp {
        Some(stamp) => format!("{thread}/{stamp}"),
        None => thread,
    })
}

/// Which release of a hold an ordinary merge evaluates (#17697). Removing
/// `loom:blocked` leaves nothing the tick can read, so two releases at one
/// head are told apart by the trusted thread around them: Champion's hold
/// notices, and the trusted comments that are not Champion's own output
/// (bookkeeping left out, as everywhere). A hold notice is kept because the
/// run a release bought may post one before it holds the PR again; the
/// acknowledgement it posts for the release is not, because the run that
/// posts it must not buy a second run for the same release. `None` (unread)
/// when a comment carries no id or body. Pure.
pub(crate) fn release_thread(comments: &[serde_json::Value]) -> Option<u64> {
    let thread = trusted_from_comments(comments.iter().filter(|c| {
        !c["body"].as_str().is_some_and(|body| {
            crate::champion_hold::is_champion_output(body)
                && !crate::champion_hold::is_hold_notice(body)
        })
    }))?;
    revision(&thread)
}

/// A Doctor writes a proof comment after it claims. Hash the observed
/// thread in creation order, so its release can append the exact POST
/// receipt without absorbing any concurrent comment or fetching the thread.
pub(crate) fn doctor_comments(comments: &[serde_json::Value]) -> Option<String> {
    let mut entries = Vec::new();
    for c in comments {
        let id = c["id"].as_u64()?;
        let body = c["body"].as_str()?;
        if !is_bookkeeping_comment(body) {
            entries.push((id, c["updated_at"].as_str().unwrap_or_default(), digest(body)));
        }
    }
    entries.sort_unstable();
    entries.dedup();
    Some(
        entries
            .into_iter()
            .fold("d0".to_string(), |previous, (id, edited, body_digest)| {
                append_doctor_comment(&previous, id, edited, &body_digest)
            }),
    )
}

fn append_doctor_comment(previous: &str, id: u64, edited: &str, body_digest: &str) -> String {
    format!("d{}", digest(&format!("{previous}\n{id}@{edited}:{body_digest}")))
}

impl InputFingerprint {
    /// Extend only the comment component of the Doctor's claim. Its CI,
    /// reviews and other inputs stay exactly as observed before the run.
    pub(crate) fn append_doctor_proof(
        &mut self,
        id: u64,
        edited: &str,
        body_digest: &str,
    ) -> Option<()> {
        let (comments, reviews) = self
            .trusted
            .as_deref()?
            .strip_prefix(TRUSTED_VERSION)?
            .split_once('/')?;
        if !comments.starts_with('d') || reviews.contains('/') {
            return None;
        }
        self.trusted = Some(trusted_inputs(
            &append_doctor_comment(comments, id, edited, body_digest),
            reviews,
            None,
        ));
        Some(())
    }
}

/// The reviews component for the trusted formal reviews `entries`, each
/// `(id, state)`: the caller has already kept only trusted authors. The
/// entries are sorted by id, so a new review at the same head is a change,
/// and so is one dismissed or changed in state, since the state is part of
/// the entry. None at all is an observed value of its own.
#[must_use]
pub fn reviews_field<'a>(entries: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let mut named: Vec<String> = entries
        .into_iter()
        .map(|(id, state)| format!("{id}@{}", state.trim().to_ascii_lowercase()))
        .collect();
    named.sort_unstable();
    named.dedup();
    format!("r{}:{}", named.len(), digest(&named.join("\n")))
}

/// The reviews component for the trusted formal reviews: the numeric id,
/// body digest, state and, when the forge supplies it, the last edit time. `None`
/// (unread) when a review carries no id or state: a listing that cannot be
/// read whole proves nothing. Pure.
#[must_use]
pub fn trusted_from_reviews(reviews: &[serde_json::Value]) -> Option<String> {
    let entries = reviews
        .iter()
        .map(|r| {
            let id = r.get("id")?.as_u64()?;
            let state = r.get("state")?.as_str()?.trim();
            if state.is_empty() {
                return None;
            }
            let body = r.get("body").and_then(serde_json::Value::as_str);
            let mut revision = format!("r{id}:{}", digest(body.unwrap_or_default().trim()));
            if let Some(edited) = r.get("last_edited_at").and_then(serde_json::Value::as_str) {
                revision.push('@');
                revision.push_str(edited);
            }
            Some((revision, state))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(reviews_field(entries.iter().map(|(id, state)| (id.as_str(), *state))))
}

/// The `checks` field from a snapshot's check summary at the head: its
/// state, whether it still holds a Judge step (pending and started inside
/// the 6 h window, the draw's own rule), and the newest run's start stamp.
/// The last two only distinguish anything when the worklist sends
/// `started_at`; the mirror's worklist sends `checks` as `{state, runs}`
/// today, so the stamp is empty and the hold bit is always clear. A re-run
/// at the same head that ends in the state it started from, or CI going
/// stale, therefore compares equal: none of the Judge endings that carry
/// inputs turns on either, and a `ci_wait` hold on equal inputs is bounded
/// by the captain (`fleet_dispatch::table::CI_WAIT_INPUT_CAP`). Pure.
#[must_use]
pub fn checks_field(state: &str, holds: bool, started_at: Option<&str>) -> String {
    let state = state.trim().to_ascii_lowercase();
    let started = started_at.unwrap_or_default();
    format!("s{}:{}", u8::from(holds), digest(&format!("{state}\n{started}")))
}

/// The `checks` field on the direct backend (#16781), from the facts the
/// draw's own Judge CI hold read at the head
/// ([`crate::pr_planning::CiGateFacts`]): `None` unless CI there is
/// settled, every row was read ([`CiGateFacts::complete`]) and there is at
/// least one row. Stuck CI and a head with no rows are the worklist's `none`
/// case ([`crate::step_dispatch::gather::summary_checks`]): the Judge's
/// answer there turns on the head's age, which no input records. The value
/// carries the row count and the per-row conclusion digest, so a settled
/// head that goes from green to red with the same counts reads as a change;
/// its `d` prefix keeps it from ever equalling a worklist value
/// ([`checks_field`], `s0:`/`s1:`), so a host that changes backend reads
/// `Changed`, never `Equal`. Pure.
///
/// [`CiGateFacts::complete`]: crate::pr_planning::CiGateFacts::complete
#[must_use]
pub fn checks_field_direct(facts: &crate::pr_planning::CiGateFacts) -> Option<String> {
    let rows = facts.check_runs + facts.statuses;
    (facts.state == Some(crate::judge_backstop::CiState::Settled)
        && !facts.settled_red
        && facts.complete
        && rows > 0)
        .then(|| format!("d{rows}:{:016x}", facts.rows_digest))
}

/// Why a drawn scoped step got no inputs (#16781): a closed set, one
/// counter each on the dispatch tick span
/// (`loom.dispatch.<kind>_inputs.skip.<reason>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepInputSkip {
    /// No CI source for the backend at all.
    BackendDirect,
    /// No check summary, and no fresh, whole CI read at the head this pass.
    NoChecks,
    /// CI there is `none`, empty or stuck: the answer turns on head age.
    ChecksUndecided,
    /// The PR has no issue-listing row.
    NoRow,
    /// The open-PR listing named no head.
    NoHead,
    /// No cached comment listing for the row's `updated_at`.
    NoListing,
    /// The cached listing's total differs from the row's comment count.
    CountMismatch,
    /// A trusted comment could not be read whole.
    UntrustedListing,
    /// The fingerprint misses an input the kind uses.
    Incomplete,
    /// An independent second review (#16709): time-only by design.
    SecondReview,
}

impl StepInputSkip {
    /// Every reason, in counter order.
    pub const ALL: [Self; 10] = [
        Self::BackendDirect,
        Self::NoChecks,
        Self::ChecksUndecided,
        Self::NoRow,
        Self::NoHead,
        Self::NoListing,
        Self::CountMismatch,
        Self::UntrustedListing,
        Self::Incomplete,
        Self::SecondReview,
    ];

    /// The reason's wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BackendDirect => "backend_direct",
            Self::NoChecks => "no_checks",
            Self::ChecksUndecided => "checks_undecided",
            Self::NoRow => "no_row",
            Self::NoHead => "no_head",
            Self::NoListing => "no_listing",
            Self::CountMismatch => "count_mismatch",
            Self::UntrustedListing => "untrusted_listing",
            Self::Incomplete => "incomplete",
            Self::SecondReview => "second_review",
        }
    }

    fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|r| *r == self)
            .unwrap_or_default()
    }
}

/// How many drawn steps of one kind got inputs, and why the rest did not
/// ([`StepInputSkip`]), summed over a tick's repos (#16781).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StepInputStats {
    pub set: u64,
    skip: [u64; StepInputSkip::ALL.len()],
}

/// Dispatch counters by scoped step wire name.
pub type InputCounts = std::collections::BTreeMap<&'static str, StepInputStats>;

impl StepInputStats {
    /// Count one step that got no inputs, for `reason`.
    pub fn note_skip(&mut self, reason: StepInputSkip) {
        self.skip[reason.index()] += 1;
    }

    /// How many steps got no inputs for `reason`.
    #[must_use]
    pub fn skipped(&self, reason: StepInputSkip) -> u64 {
        self.skip[reason.index()]
    }

    /// Add `other`'s counts to these.
    pub fn add(&mut self, other: &Self) {
        self.set += other.set;
        for (a, b) in self.skip.iter_mut().zip(other.skip) {
            *a += b;
        }
    }
}

#[cfg(test)]
#[path = "input_fingerprint_tests.rs"]
mod tests;
