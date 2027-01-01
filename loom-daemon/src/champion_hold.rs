//! Champion's own pull-request holds (#11861): the merge-risk hold
//! (`champion-pr-merge.md`'s `merge-risk` criterion), the critical-file hold
//! (`champion-critical-file-hold.md`, the `critical-files` criterion) and the
//! ratification hold (`champion-ratification-hold.md`, #12992, [`ratification`]).
//!
//! # The shape
//!
//! A held PR keeps `loom:pr` (the Judge's approval stands) and carries:
//!
//! - `loom:blocked` ([`crate::work_finder::BLOCKED_HOLD_LABEL`]);
//! - a reason-only park record in the body
//!   (`<!-- loom:park Blocked by: (unstated) by=champion reason="…" -->`,
//!   [`MERGE_RISK_HOLD_REASON`] / [`CRITICAL_FILE_HOLD_REASON`]); only
//!   Champion or a human releases it;
//! - Champion's hold-state marker comment ([`MERGE_RISK_HOLD_MARKER`] /
//!   [`CRITICAL_FILE_HOLD_MARKER`], carrying `champion:hold-state head=<sha>`).
//!
//! Before #11861 the label was `loom:operator`. That label is now a no-op for
//! every role (only a human removes it), and Champion must keep re-evaluating
//! and releasing its own holds, so they moved to `loom:blocked`.
//!
//! # The one exception to the verdict-label invariant
//!
//! `loom:pr` never coexists with `loom:blocked` (`label-state-machine.md`,
//! "PR verdict-label mutual exclusion") — except in exactly this shape, keyed
//! on a standing hold-state marker ([`standing_hold`]). `merge-pr.sh` still
//! refuses to merge it (the hold is a hold); the exception only stops the
//! janitor from stripping the approval, so a released hold merges without a
//! fresh review.
//! [`classify`] is that janitor rule in code (#11932): it tells this hold
//! from another actor's `loom:blocked` park, which Champion skips silently.
//!
//! The marker strings are a wire format: they live in comments on open PRs.

pub mod calibration;
pub mod capped_routing;
pub mod classify;
pub mod doctor_grant;
pub mod ratification;
pub mod recency;
pub mod review_thrash;
pub mod standing_auth;

use chrono::{DateTime, FixedOffset, Utc};

/// The merge-risk hold notice's first line.
pub const MERGE_RISK_HOLD_MARKER: &str = "<!-- champion:merge-risk-hold -->";
/// The reversal block a merge after a merge-risk hold carries.
pub const MERGE_RISK_CLEARED_MARKER: &str = "<!-- champion:merge-risk-hold-cleared -->";
/// Champion judged a merge-risk hold clear to release on its own confidence
/// (#12950); carried in the pre-merge comment beside the reversal block.
pub const MERGE_RISK_SELF_RELEASE_MARKER: &str = "<!-- champion:merge-risk-self-release -->";
/// The critical-file hold notice's first line.
pub const CRITICAL_FILE_HOLD_MARKER: &str = "<!-- champion:critical-file-hold -->";
/// A critical-file episode closed by a push that narrowed the diff.
pub const CRITICAL_FILE_CLEARED_MARKER: &str = "<!-- champion:critical-file-hold-cleared -->";
/// A human released a critical-file hold (#9016).
pub const CRITICAL_FILE_RELEASED_MARKER: &str = "<!-- champion:critical-file-release-respected -->";

/// The park record `reason` of a merge-risk hold.
pub const MERGE_RISK_HOLD_REASON: &str = "champion merge-risk hold";
/// The park record `reason` of a critical-file hold.
pub const CRITICAL_FILE_HOLD_REASON: &str = "champion critical-file hold";
/// The park record `by` of either hold.
pub const HOLD_BY: &str = "champion";

/// Which of Champion's holds stands on a PR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldKind {
    MergeRisk,
    CriticalFile,
    /// The ratification hold (#12992): merging ratifies a spec/decision record.
    Ratification,
}

impl HoldKind {
    /// The park record `reason` this hold writes.
    #[must_use]
    pub fn reason(self) -> &'static str {
        match self {
            HoldKind::MergeRisk => MERGE_RISK_HOLD_REASON,
            HoldKind::CriticalFile => CRITICAL_FILE_HOLD_REASON,
            HoldKind::Ratification => ratification::HOLD_REASON,
        }
    }

    /// Every kind, strictest first: the order [`standing_hold`] reads them in.
    pub(crate) const STRICTEST_FIRST: [HoldKind; 3] = [
        HoldKind::Ratification,
        HoldKind::CriticalFile,
        HoldKind::MergeRisk,
    ];

    /// The first line of this hold's notice. It ends `hold -->`, so it is never
    /// a prefix of the `hold-cleared -->` marker that ends the episode.
    fn notice_marker(self) -> &'static str {
        match self {
            HoldKind::MergeRisk => MERGE_RISK_HOLD_MARKER,
            HoldKind::CriticalFile => CRITICAL_FILE_HOLD_MARKER,
            HoldKind::Ratification => ratification::HOLD_MARKER,
        }
    }

    /// Whether a trusted comment records the end of this hold's episode.
    fn ended_by(self, body: &str) -> bool {
        match self {
            // Embedded in the pre-merge comment, so matched anywhere in it.
            HoldKind::MergeRisk => body.contains(MERGE_RISK_CLEARED_MARKER),
            HoldKind::CriticalFile => {
                body.starts_with(CRITICAL_FILE_CLEARED_MARKER)
                    || body.starts_with(CRITICAL_FILE_RELEASED_MARKER)
            }
            HoldKind::Ratification => {
                body.starts_with(ratification::CLEARED_MARKER)
                    || body.starts_with(ratification::RELEASED_MARKER)
            }
        }
    }
}

/// The Champion hold standing on a PR, from its **trusted** comment bodies,
/// oldest first (`comment_trust`, #9548: a marker from an untrusted author is
/// prose, not state).
///
/// - Critical-file: the latest of its three markers (`startswith`, #5371) is
///   the hold notice. A `-release-respected` (a human released it) or
///   `-cleared` (the diff left every pattern) after it ends the episode.
/// - Merge-risk: a hold notice (`startswith`) with no reversal block
///   (`contains`: it is embedded in the pre-merge comment) after it.
///
/// - Ratification (#12992): the latest of its three markers, as for the
///   critical-file hold. It is read first and never waived by a standing
///   authorization class. A person's release, the two approving keys (#16711)
///   and the ee key's rejection routed to Doctor (#16715, a released marker
///   with its doctor line) all end the episode on that same marker.
///
/// A critical-file hold wins over merge-risk when both stand: it never
/// auto-merges, so it is the stricter of the two. A ratification hold wins over
/// both: nothing but its own release ends it.
#[must_use]
pub fn standing_hold<S: AsRef<str>>(comments: &[S]) -> Option<HoldKind> {
    HoldKind::STRICTEST_FIRST
        .into_iter()
        .find(|kind| standing_notice(comments, *kind).is_some())
}

/// A trusted notice explains Champion's park record even after the hold ends.
pub(crate) fn latest_notice<S: AsRef<str>>(comments: &[S], kind: HoldKind) -> Option<usize> {
    comments
        .iter()
        .rposition(|c| c.as_ref().starts_with(kind.notice_marker()))
}

/// Where the notice of a standing `kind` hold sits in the trusted `comments`:
/// the newest one, unless that episode has ended ([`standing_hold`]'s rule for
/// one kind). Holds of different kinds can stand together.
pub(crate) fn standing_notice<S: AsRef<str>>(comments: &[S], kind: HoldKind) -> Option<usize> {
    let notice = latest_notice(comments, kind)?;
    (!comments[notice..].iter().any(|c| kind.ended_by(c.as_ref()))).then_some(notice)
}

/// Whether the trusted comments already release the standing `kind` hold by
/// that hold's own rule, before Champion has recorded it (#18136). `notice` is
/// its position in `trusted` ([`standing_notice`]).
///
/// The rules differ, so one list of phrases cannot serve every kind:
/// - Ratification: a person's explicit hold clear ([`ratification::release_due`]).
///   `ok to merge` leaves it in force.
/// - Critical-file: never a comment. The release is the absence of
///   `loom:blocked` (#9016), which the caller reads off the labels.
/// - Merge-risk: a "Sticky holds" release instruction ([`is_merge_risk_release`]).
pub(crate) fn release_pending(
    trusted: &[serde_json::Value],
    kind: HoldKind,
    notice: usize,
) -> bool {
    match kind {
        HoldKind::Ratification => {
            let comments: Vec<_> = trusted
                .iter()
                .filter_map(ratification::Comment::from_record)
                .collect();
            ratification::release_due(&comments)
        }
        HoldKind::CriticalFile => false,
        HoldKind::MergeRisk => trusted[notice + 1..]
            .iter()
            .filter_map(|c| c["body"].as_str())
            .any(is_merge_risk_release),
    }
}

/// Whether a comment after a merge-risk notice releases that hold:
/// `champion-pr-merge.md`'s `RELEASE_DEFS` ("Sticky holds", path b), or the
/// marker that closes an operator release condition (#12594, path f). The
/// phrase opens the leading clause, which is not a question. Champion's own
/// comments never release its hold.
fn is_merge_risk_release(body: &str) -> bool {
    static INSTRUCTION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)^(?:clear|clearing|cleared|lift|lifting|lifted|override|overriding)",
            r"(?:\s+(?:this\s+|the\s+)?hold\b|\s*[:,.\x{2014}-]|\s*$)",
            r"|^merge\s+(?:it\s+)?anyway\b|^ok\s+to\s+merge\b|^proceed\s+with\s+(?:the\s+)?merge\b",
        ))
        .expect("static")
    });
    if body.contains("champion:") || body.contains("Automated by Champion role") {
        return false;
    }
    body.trim_start()
        .starts_with("<!-- loom:release-condition-met -->")
        || ratification::leading_clause(body).is_some_and(|lead| INSTRUCTION.is_match(&lead))
}

/// Whether `labels` + `comments` are a Champion hold: `loom:pr` beside the
/// blocked hold, with a hold standing ([`standing_hold`]). The one shape in
/// which the approval and `loom:blocked` may coexist (#11861).
#[must_use]
pub fn is_champion_hold<L: AsRef<str>, C: AsRef<str>>(labels: &[L], comments: &[C]) -> bool {
    labels.iter().any(|l| l.as_ref() == "loom:pr")
        && crate::work_finder::is_blocked_hold(labels)
        && standing_hold(comments).is_some()
}

/// The blocked hold and no other park (`loom:operator` under any name,
/// `loom:frozen`).
fn only_the_blocked_park<L: AsRef<str>>(labels: &[L]) -> bool {
    crate::work_finder::is_blocked_hold(labels)
        && !labels.iter().any(|l| {
            let l = l.as_ref();
            crate::work_finder::PARK_LABELS.contains(&l)
                && !crate::work_finder::BLOCKED_HOLD_NAMES.contains(&l)
        })
}

/// Whether a trusted comment is an operator release of a hold: it *starts*
/// with one of the instructions `champion-pr-merge.md` ("Sticky holds") names,
/// or with the `loom:release-condition-met` marker that closes an operator
/// release condition (#12594) — a held-at-head PR must be redrawn so Champion
/// re-reads the condition. Phrasing that merely mentions them does not match.
fn is_operator_release(comment: &str) -> bool {
    let c = comment.trim_start().to_ascii_lowercase();
    [
        "clear the hold",
        "cleared:",
        "override:",
        "merge anyway",
        "ok to merge",
        "<!-- loom:release-condition-met -->",
    ]
    .iter()
    .any(|p| c.starts_with(p))
}

/// The head SHA a Champion hold recorded (`champion:hold-state head=<sha>`),
/// while nothing has released it (#12900). `trusted` is the PR's trusted
/// comment bodies, oldest first. `None` when no comment records a head, or
/// when a comment after the newest record is a release signal: a trusted
/// operator release ([`is_operator_release`]) or a Judge verdict
/// ([`crate::claim_reconciliation::VERDICT_MARKER_PREFIX`]). Either means the
/// hold should be re-read at the same head, so the caller draws it again.
#[must_use]
pub fn unreleased_hold_head<C: AsRef<str>>(trusted: &[C]) -> Option<String> {
    unreleased_hold(trusted).map(|(head, _)| head)
}

/// [`unreleased_hold_head`] plus the standing-authorization digest the same
/// record carries (`auth=<digest>`, #12933): `Some((head, None))` is a legacy
/// hold. Only trusted bodies are read, so an untrusted quote of the marker
/// supplies neither. A hold whose run could not establish the set (#17695,
/// [`standing_auth::UNRESOLVED_MARKER`]) reads as
/// [`standing_auth::UNRESOLVED_DIGEST`], which no current digest equals.
#[must_use]
pub fn unreleased_hold<C: AsRef<str>>(trusted: &[C]) -> Option<(String, Option<String>)> {
    let at = trusted
        .iter()
        .rposition(|c| crate::merge_pr::hold_state::recorded_head(c.as_ref()).is_some())?;
    let released = trusted[at + 1..].iter().any(|c| {
        let c = c.as_ref();
        is_operator_release(c) || c.contains(crate::claim_reconciliation::VERDICT_MARKER_PREFIX)
    });
    if released {
        return None;
    }
    let body = trusted[at].as_ref();
    let head = crate::merge_pr::hold_state::recorded_head(body)?;
    let auth = crate::merge_pr::hold_state::recorded_auth(body).or_else(|| {
        body.lines()
            .any(|line| line == standing_auth::UNRESOLVED_MARKER)
            .then(|| standing_auth::UNRESOLVED_DIGEST.to_owned())
    });
    Some((head, auth))
}

/// The head the newest hold record still covers for a conflict repair
/// (#18136). A Judge verdict makes [`unreleased_hold_head`] `None` so Champion
/// reads the hold again, and a recheck that leaves the hold in place need not
/// write a new record. An approval of the recorded head therefore keeps the
/// coverage here. Any other verdict ends it until an approval of the recorded
/// head supersedes that verdict. Releases are each hold's own rule
/// ([`release_pending`]).
pub(crate) fn repairable_hold_head<C: AsRef<str>>(trusted: &[C]) -> Option<String> {
    use crate::claim_reconciliation::{verdict_marker_regex, VerdictKind, VERDICT_MARKER_PREFIX};
    let at = trusted
        .iter()
        .rposition(|c| crate::merge_pr::hold_state::recorded_head(c.as_ref()).is_some())?;
    let head = crate::merge_pr::hold_state::recorded_head(trusted[at].as_ref())?;
    let newest = trusted[at + 1..]
        .iter()
        .rev()
        .map(AsRef::as_ref)
        .find(|c| c.contains(VERDICT_MARKER_PREFIX));
    if let Some(verdict) = newest {
        // Every marker in the comment must approve this head.
        let approvals = verdict_marker_regex(VerdictKind::Approved)?
            .captures_iter(verdict)
            .filter(|c| c[1].eq_ignore_ascii_case(&head))
            .count();
        if approvals != verdict.matches(VERDICT_MARKER_PREFIX).count() {
            return None;
        }
    }
    Some(head)
}

/// Champion starts a notice with a marker or ends it with its signature.
/// The forge may append a dashboard link after that signature.
pub(crate) fn is_champion_output(comment: &str) -> bool {
    let mut lines = comment.lines().filter(|line| !line.trim().is_empty());
    let first = lines.clone().next().unwrap_or_default();
    if first
        .strip_prefix("<!-- champion:")
        .and_then(|s| s.strip_suffix(" -->"))
        .is_some_and(|marker| !marker.is_empty() && !marker.contains("-->"))
    {
        return true;
    }
    const SIGNATURE: &str = "*Automated by Champion role*";
    match lines.next_back() {
        Some(crate::forge_comment::FOOTER_MARKER) => {
            lines
                .next_back()
                .is_some_and(|link| link.starts_with("[loom dashboard](") && link.ends_with(')'))
                && lines.next_back() == Some(SIGNATURE)
        }
        last => last == Some(SIGNATURE),
    }
}

/// Whether a trusted comment opens with one of Champion's hold notices
/// ([`standing_hold`]'s `held` rows). The release acknowledgement of a hold
/// carries the same `champion:hold-state` record but is no hold (#17697).
pub(crate) fn is_hold_notice(body: &str) -> bool {
    body.starts_with(MERGE_RISK_HOLD_MARKER)
        || body.starts_with(CRITICAL_FILE_HOLD_MARKER)
        || body.starts_with(ratification::HOLD_MARKER)
}

/// Whether the latest ratification notice is a hold whose Doctor handoff is
/// still pending (`champion:ratification-doctor-pending`). Champion retries
/// that handoff at the same head; a label write that fails again leaves the
/// notice, the labels and every other input unchanged, so the retry is paced
/// by time and never by an input comparison (#16722).
pub(crate) fn ratification_handoff_pending<C: AsRef<str>>(trusted: &[C]) -> bool {
    matches!(
        ratification::latest_episode(trusted.iter().map(AsRef::as_ref)),
        Some((
            ratification::Episode::Held {
                retry_pending: true,
                ..
            },
            _
        ))
    )
}

/// Whether `body` opens with a ratification key marker. Those are weighed by
/// [`ratification_reviews`], edits included.
pub(crate) fn is_key_marker(body: &str) -> bool {
    let first = body.lines().next().unwrap_or_default();
    (first.starts_with("<!-- RATIFY-KEY:") || first.starts_with("<!-- ratify:key="))
        && !crate::role_runner::ratification_lane::scan_markers(first).is_empty()
}

/// Whether a trusted input written before the hold recorded at `hold_at` was
/// edited at or after it. The forge keeps a comment's place in creation
/// order when it is edited, so the reverse scan in [`hold_inputs`] never
/// reaches it; its `updated_at` does. An edit in the hold's own second is
/// ambiguous and counts: the draw then offers the PR to the captain, which
/// compares the comment body as well as its id and edit time.
fn edited_since(records: &[serde_json::Value], hold_at: DateTime<Utc>) -> bool {
    records.iter().any(|record| {
        let Some(body) = record["body"].as_str() else {
            return false;
        };
        let updated = ["updated_at", "updatedAt"]
            .iter()
            .find_map(|k| record.get(*k)?.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok());
        updated.is_some_and(|at| at >= hold_at)
            && !is_champion_output(body)
            && !crate::step_dispatch::input_fingerprint::is_bookkeeping_comment(body)
            && !is_key_marker(body)
    })
}

/// The newest machine-written hold record's creation time and whether a
/// trusted person or reviewer spoke after it, in a new comment or in an edit
/// to an older one ([`edited_since`]). One reverse scan keeps both
/// observations tied to the same record. Doctor's handback uses each hold's
/// own release rule in [`release_pending`].
pub(crate) fn hold_inputs(records: &[serde_json::Value]) -> (Option<DateTime<Utc>>, bool) {
    let mut newer_input = false;
    let mut newer_key = false;
    for (index, record) in records.iter().enumerate().rev() {
        let Some(body) = record["body"].as_str() else {
            continue;
        };
        if is_champion_output(body) {
            if crate::merge_pr::hold_state::recorded_head(body).is_some() {
                // An existing ratification episode evaluates scoped key markers
                // in ratification_reviews (including edits and operator releases).
                // A key for another PR must not bypass that decision as prose.
                let new_key_input = newer_key
                    && ratification::latest_episode(
                        records.iter().filter_map(|r| r["body"].as_str()),
                    )
                    .is_none();
                let hold_at = crate::comment_trust::records::created_at(record);
                let edited = hold_at.is_some_and(|at| edited_since(&records[..index], at));
                return (hold_at, newer_input || new_key_input || edited);
            }
        } else if !crate::step_dispatch::input_fingerprint::is_bookkeeping_comment(body) {
            if is_key_marker(body) {
                newer_key = true;
            } else {
                newer_input = true;
            }
        }
    }
    (None, false)
}

/// Whether the dispatcher should redraw a standing hold even at its recorded head.
#[derive(PartialEq, Eq)]
pub(crate) enum ProtectedHold {
    /// A legacy notice still needs Champion to classify this hold.
    Assess,
    /// Evidence can arrive without a push (CI, Judge approvals, or the revert watch).
    Waiting(String),
    /// A separate release condition or an operator decision still binds.
    /// `Some(head)` is the head a trusted `champion:protected-merge` marker
    /// bound; it binds only there, so a live head elsewhere (a rollback to
    /// the notice's head after a recheck at a discarded commit) is a change
    /// Champion must reassess.
    Bound(Option<String>),
}

/// The first line of a hold's notice and of a later protected-merge update to
/// it. A ratification hold has neither: its own keys release it.
pub(crate) fn protected_markers(kind: HoldKind) -> Option<(&'static str, &'static str)> {
    match kind {
        HoldKind::MergeRisk => {
            Some((MERGE_RISK_HOLD_MARKER, "<!-- champion:protected-assessment kind=merge-risk -->"))
        }
        HoldKind::CriticalFile => Some((
            CRITICAL_FILE_HOLD_MARKER,
            "<!-- champion:protected-assessment kind=critical-file -->",
        )),
        HoldKind::Ratification => None,
    }
}

pub(crate) fn protected_hold<C: AsRef<str>>(trusted: &[C], kind: HoldKind) -> ProtectedHold {
    let Some((notice, update)) = protected_markers(kind) else {
        return ProtectedHold::Bound(None);
    };
    let Some(start) = trusted.iter().rposition(|c| c.as_ref().starts_with(notice)) else {
        return ProtectedHold::Bound(None);
    };
    let recorded = crate::merge_pr::hold_state::recorded_head(trusted[start].as_ref());
    for c in trusted[start..].iter().rev() {
        let body = c.as_ref();
        let is_notice = body.starts_with(notice);
        if !is_notice && body.lines().next() != Some(update) {
            continue;
        }
        let pinned = is_notice.then_some(recorded.as_deref()).flatten();
        for line in body.lines() {
            let Some((state, sha)) = line
                .strip_prefix("<!-- champion:protected-merge state=")
                .and_then(|s| s.strip_suffix(" -->"))
                .and_then(|s| s.split_once(" head="))
            else {
                continue;
            };
            if !(7..=40).contains(&sha.len())
                || !sha.bytes().all(|b| b.is_ascii_hexdigit())
                || pinned.is_some_and(|h| !crate::verdict_gate::same_sha(sha, h))
            {
                continue;
            }
            match state {
                "waiting" => return ProtectedHold::Waiting(sha.into()),
                "operator" | "independent" => return ProtectedHold::Bound(Some(sha.into())),
                _ => {}
            }
        }
    }
    ProtectedHold::Assess
}

/// The scoped key pair and whether the standing notice still covers it.
pub(crate) struct RatificationReviews {
    pub stamp: String,
    pub changed: bool,
}

/// A pending Doctor handoff needs a timed retry, but its notice still records
/// which keys Champion evaluated. Compare those keys on every held draw.
pub(crate) fn ratification_reviews(
    bodies: &[String],
    records: &[serde_json::Value],
    nwo: &str,
    pr: u32,
    recorded_head: &str,
) -> Option<RatificationReviews> {
    use ratification::Episode;
    let (episode, notice) = ratification::latest_episode(bodies.iter().map(String::as_str))?;
    let head = match &episode {
        Episode::Held { head, .. } | Episode::KeysReleased { head } => head.as_deref(),
        _ => return None,
    };
    let keys = ratification::trusted_key_status(nwo, u64::from(pr), recorded_head, records);
    // A failed status read cannot lift an active handoff timer.
    if keys.is_none()
        && matches!(
            episode,
            Episode::Held {
                retry_pending: true,
                ..
            }
        )
    {
        return None;
    }
    let stamp = ratification::review_stamp(keys.as_ref());
    let covered = head == Some(recorded_head)
        && match episode {
            Episode::Held { .. } => ratification::notice_covers_reviews(notice, &stamp),
            _ => keys.is_some_and(|keys| {
                crate::role_runner::ratification_gate::evaluate_gate(&keys).passes()
            }),
        };
    Some(RatificationReviews {
        stamp,
        changed: !covered,
    })
}

/// A short digest of the effective `champion.standingAuthorizations` for the
/// repo at `root` (#12933): the first 16 hex of the sha256 of its canonical
/// JSON (object keys sorted; array order kept). Absent, null and non-array
/// values digest as `[]`, the empty set the prompts also treat them as.
/// Champion records it in the hold marker (`auth=<digest>`); a later change to
/// the set differs from it and releases the hold for one redraw.
#[must_use]
pub fn standing_auth_digest(root: &std::path::Path) -> String {
    let effective = crate::config_resolver::resolve_effective_config(root);
    let set = crate::config_resolver::get_path(&effective, standing_auth::KEY);
    digest_of(set)
}

/// [`standing_auth_digest`] of a set already in hand.
#[must_use]
pub fn digest_of(set: Option<&serde_json::Value>) -> String {
    use sha2::{Digest, Sha256};
    fn canonical(v: &serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::Object(m) => {
                let sorted: std::collections::BTreeMap<_, _> =
                    m.iter().map(|(k, v)| (k.clone(), canonical(v))).collect();
                serde_json::Value::Object(sorted.into_iter().collect())
            }
            serde_json::Value::Array(a) => {
                serde_json::Value::Array(a.iter().map(canonical).collect())
            }
            other => other.clone(),
        }
    }
    let canon = match set {
        Some(v @ serde_json::Value::Array(_)) => canonical(v),
        _ => serde_json::Value::Array(Vec::new()),
    };
    let sum = Sha256::digest(canon.to_string().as_bytes());
    hex::encode(sum)[..16].to_string()
}

/// The label shape of a Champion-held PR that Champion sent to Doctor
/// (#11861): `loom:changes-requested` beside the blocked hold, and no other
/// park. Doctor may work it **only** when a standing trusted hold marker
/// confirms it ([`doctor_may_work`]); the same labels without one are a
/// Doctor-cycle-cap park or another actor's, which Doctor skips.
/// `loom:blocked` stays on throughout the round trip (Doctor, then Judge), so
/// the PR is never a plain approval while the hold stands.
#[must_use]
pub fn doctor_shape<L: AsRef<str>>(labels: &[L]) -> bool {
    labels
        .iter()
        .any(|l| l.as_ref() == "loom:changes-requested")
        && only_the_blocked_park(labels)
}

/// [`doctor_shape`] for a PR an operator's cycle grant admits (#17447,
/// [`doctor_grant`]): the `loom:operator` the Capped-PR Recovery Pass
/// routed it with (#11905) may stand beside the blocked hold, because the
/// grant supersedes that routing and the consumption takes the label off
/// before Doctor's own gate reads it. Every other park still excludes the
/// PR, and the caller decides whether the operator label is that routing
/// ([`capped_hold_routed`]) or an independent hold.
#[must_use]
pub fn doctor_shape_granted<L: AsRef<str>>(labels: &[L]) -> bool {
    labels
        .iter()
        .any(|l| l.as_ref() == "loom:changes-requested")
        && crate::work_finder::is_blocked_hold(labels)
        && !labels.iter().any(|l| {
            let l = l.as_ref();
            crate::work_finder::PARK_LABELS.contains(&l)
                && !crate::work_finder::BLOCKED_HOLD_NAMES.contains(&l)
                && !crate::work_finder::OPERATOR_HOLD_NAMES.contains(&l)
        })
}

/// The label shape of a Champion-held PR that Doctor handed back for review
/// (#11861): `loom:review-requested` (or Judge's `loom:reviewing` claim)
/// beside the blocked hold, and no other park. Judge reviews it only when a
/// standing trusted hold marker confirms it ([`judge_may_review`]); both
/// verdicts leave `loom:blocked` on, so an approval lands as `loom:pr` +
/// `loom:blocked`, Champion's hold again.
#[must_use]
pub fn judge_shape<L: AsRef<str>>(labels: &[L]) -> bool {
    labels
        .iter()
        .any(|l| matches!(l.as_ref(), "loom:review-requested" | "loom:reviewing"))
        && only_the_blocked_park(labels)
        // A held stale-approval handback adds the queue label first so it
        // stays retryable. Do not let Judge claim until approval is retired.
        && !labels.iter().any(|l| l.as_ref() == "loom:pr")
}

/// The durable record the sweep's Doctor-cycle cap writes (#11861): one
/// comment opening with this marker when it parks a PR
/// (`sweep-wave-lifecycle.md`, `sweep-mode-c-lifecycle.md`).
pub const DOCTOR_CYCLE_CAP_MARKER: &str = "<!-- loom:doctor-cycle-cap -->";

/// The phrase older cap parks logged ("PR #P blocked: doctor cycle exhausted
/// after <k> Doctor→Judge round(s)"); a cap reason in body park records
/// ([`body_declares_doctor_cap`]). Legacy comment records are recognised by
/// their terminal report format ([`legacy_doctor_cap_line`], #14862), not by
/// this bare phrase.
pub const DOCTOR_CYCLE_CAP_PHRASE: &str = "doctor cycle exhausted";

/// `s` minus its leading ASCII digits (`Some("")` when all of `s` is digits);
/// `None` when `s` does not open with at least one digit.
fn strip_digits(s: &str) -> Option<&str> {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    (end > 0).then(|| &s[end..])
}

/// Match the terminal record from the sweep prompts and historical reports
/// with a terminal period (#5397), a blocked-label lead-in (#4519), or a
/// sweep run and a grace-cycle sentence (#10406). In the last form the report
/// may continue after the terminal sentence. Each form is anchored at the
/// start of the line so an audit that quotes the phrase (#14862) stays prose.
fn legacy_doctor_cap_line(line: &str) -> bool {
    let line = line.trim().to_ascii_lowercase();
    let (record, sweep_report) = if let Some(report) = line.strip_prefix("sweep (run sweep-") {
        let Some((run_id, record)) = report.split_once("): ") else {
            return false;
        };
        if run_id.is_empty()
            || !run_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return false;
        }
        (record, true)
    } else {
        (
            line.strip_prefix("marking `loom:blocked`. ")
                .unwrap_or(&line),
            false,
        )
    };
    let tail = record
        .strip_prefix("pr #")
        .and_then(strip_digits)
        .and_then(|s| s.strip_prefix(" blocked: doctor cycle exhausted after "))
        .and_then(strip_digits)
        .and_then(|s| s.strip_prefix(" doctor→judge "));
    if sweep_report {
        return tail
            .and_then(|s| {
                s.strip_prefix("rounds (one grace cycle granted); human attention required.")
            })
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '));
    }
    matches!(
        tail.map(|s| s.strip_suffix('.').unwrap_or(s)),
        Some("round(s)" | "round(s); human attention required")
    )
}

/// Whether the Doctor-cycle cap was hit after the latest hold notice: a
/// trusted comment carrying [`DOCTOR_CYCLE_CAP_MARKER`] (or a legacy
/// terminal cap line, [`legacy_doctor_cap_line`]), later than the newest
/// hold marker. Doctor stops working such a PR; the Capped-PR Recovery Pass
/// posts one recommendation for a human and leaves `loom:blocked` on
/// (#11861 review).
#[must_use]
pub fn doctor_cycle_capped<C: AsRef<str>>(trusted: &[C]) -> bool {
    let hold = trusted.iter().rposition(|c| {
        let c = c.as_ref();
        c.starts_with(MERGE_RISK_HOLD_MARKER)
            || c.starts_with(CRITICAL_FILE_HOLD_MARKER)
            || c.starts_with(ratification::HOLD_MARKER)
    });
    trusted
        .iter()
        .enumerate()
        .any(|(i, c)| hold.is_none_or(|h| i > h) && is_doctor_cap_record(c.as_ref()))
}

/// Whether one trusted comment is a cap record: it opens with
/// [`DOCTOR_CYCLE_CAP_MARKER`], or carries a legacy terminal cap line
/// ([`legacy_doctor_cap_line`]).
pub(crate) fn is_doctor_cap_record(body: &str) -> bool {
    body.starts_with(DOCTOR_CYCLE_CAP_MARKER) || body.lines().any(legacy_doctor_cap_line)
}

/// Whether Doctor must stop working a PR (#11861, #17167): the Doctor-cycle
/// cap stands after the latest hold notice ([`doctor_cycle_capped`]), or the
/// multi-reviewer thrash bound fired on the same comments — the last
/// `thrash_heads` reviewed heads each drew a blocking verdict
/// ([`review_thrash::read`]; `0` leaves the bound off). The bound is read,
/// not written: it holds Doctor from the verdict that completes the streak,
/// before the cap record lands and whatever becomes of that write, and it
/// outlives the fresh hold notice a new head posts.
#[must_use]
pub fn doctor_stopped<C: AsRef<str>>(trusted: &[C], thrash_heads: usize) -> bool {
    doctor_cycle_capped(trusted) || review_thrash::read(trusted, thrash_heads).thrash.is_some()
}

/// The Capped-PR Recovery Pass's one recommendation on a Champion-held PR
/// whose Doctor cycle is capped (`champion-pr-merge.md`). Posted once, with
/// `loom:operator`, which routes the PR to the operator inbox (#11905).
pub const CAPPED_HOLD_RECOMMENDATION_MARKER: &str = "<!-- champion:capped-hold-recommendation -->";

/// Whether a capped-hold recommendation stands on a held PR (#11905): a
/// trusted comment opening with [`CAPPED_HOLD_RECOMMENDATION_MARKER`] after
/// the newest hold marker. This is the step gather's body-only reading, which
/// adds the grant close's restoration from the record times itself
/// (`StepMarkers::with_cycle_grant`). Whether `loom:operator` is a routing or
/// stray is [`capped_routing::routing_stands`], the rule the pass routes by.
#[must_use]
pub fn capped_hold_routed<C: AsRef<str>>(trusted: &[C]) -> bool {
    let hold = trusted.iter().rposition(|c| {
        let c = c.as_ref();
        c.starts_with(MERGE_RISK_HOLD_MARKER)
            || c.starts_with(CRITICAL_FILE_HOLD_MARKER)
            || c.starts_with(ratification::HOLD_MARKER)
    });
    trusted.iter().enumerate().any(|(i, c)| {
        hold.is_none_or(|h| i > h) && c.as_ref().starts_with(CAPPED_HOLD_RECOMMENDATION_MARKER)
    })
}

/// A trusted comment as the capped-routing rule reads it
/// ([`capped_routing::routing_stands`]): its body and, when the caller holds
/// the forge record ([`Record`]), when it was posted and last edited. A bare
/// body has no times, so a restored grant receipt is placed where it was
/// posted, before the cycle it closed.
pub trait Comment: AsRef<str> {
    /// When the comment was posted.
    fn created(&self) -> Option<DateTime<Utc>> {
        None
    }
    /// When the comment was last edited.
    fn edited(&self) -> Option<DateTime<Utc>> {
        None
    }
}

impl Comment for String {}
impl Comment for &str {}

/// A trusted comment's forge record, with the times a restoration is placed by.
#[derive(Debug, Clone, Copy)]
pub struct Record<'a>(pub &'a serde_json::Value);

impl AsRef<str> for Record<'_> {
    fn as_ref(&self) -> &str {
        self.0["body"].as_str().unwrap_or_default()
    }
}

impl Comment for Record<'_> {
    fn created(&self) -> Option<DateTime<Utc>> {
        crate::comment_trust::records::created_at(self.0)
    }

    fn edited(&self) -> Option<DateTime<Utc>> {
        self.0["updated_at"].as_str().and_then(|s| s.parse().ok())
    }
}

/// The park record reasons the sweep's Doctor-cycle cap writes
/// (`sweep-*-lifecycle.md`: `doctor cycle exhausted`;
/// `sweep-execution-model.md`: `doctor cap`), compared lowercased.
const DOCTOR_CAP_REASONS: [&str; 2] = [DOCTOR_CYCLE_CAP_PHRASE, "doctor cap"];

/// Whether a PR body declares a Doctor-cycle-cap park (#11905): a park
/// record whose reason opens with a cap reason, or the cap marker itself. A
/// listing-only hint, like [`body_declares_hold`], used only to skip a gate
/// read that could not serve the PR.
#[must_use]
pub fn body_declares_doctor_cap(body: &str) -> bool {
    body.contains(DOCTOR_CYCLE_CAP_MARKER)
        || crate::park_record::parse(body).iter().any(|r| {
            r.reason.as_deref().is_some_and(|x| {
                let x = x.to_ascii_lowercase();
                DOCTOR_CAP_REASONS.iter().any(|c| x.starts_with(c))
            })
        })
}

/// The label shape of a Champion hold at `loom:pr` (#11905): the approval
/// beside the blocked hold and no operator hold, so a count of it never
/// overlaps a `loom:operator` count. This is the label shape only: no code
/// strips `loom:pr` from the pair, so a markerless pair (another actor's park
/// at approval, #11932) is counted too. Telling them apart needs the trusted
/// hold marker ([`is_champion_hold`]), a per-PR comment read.
#[must_use]
pub fn held_approval_shape<L: AsRef<str>>(labels: &[L]) -> bool {
    labels.iter().any(|l| l.as_ref() == "loom:pr")
        && crate::work_finder::is_blocked_hold(labels)
        && !crate::work_finder::is_operator_hold(labels)
}

/// Whether Doctor may work a PR (#11861) at the default streak length
/// ([`review_thrash::DEFAULT_HEADS`]): [`doctor_may_work_bounded`].
#[must_use]
pub fn doctor_may_work<L: AsRef<str>, C: AsRef<str>>(
    labels: &[L],
    trusted: &[C],
    body: Option<&str>,
) -> bool {
    doctor_may_work_bounded(labels, trusted, body, review_thrash::DEFAULT_HEADS)
}

/// Whether Doctor may work a PR (#11861): [`doctor_shape`] labels, a Champion
/// hold standing in its **trusted** comments, Doctor not stopped on it
/// ([`doctor_stopped`]: the cycle cap, or the thrash bound at `thrash_heads`,
/// #17167), and no park record in the PR body superseding that hold
/// ([`superseding_park`], #17037). `body` is the PR description; `None`
/// reads none, so the trusted comments alone decide.
#[must_use]
pub fn doctor_may_work_bounded<L: AsRef<str>, C: AsRef<str>>(
    labels: &[L],
    trusted: &[C],
    body: Option<&str>,
    thrash_heads: usize,
) -> bool {
    doctor_may_work_since_release(labels, trusted, body, thrash_heads, None)
}

pub(crate) fn doctor_may_work_since_release<L: AsRef<str>, C: AsRef<str>>(
    labels: &[L],
    trusted: &[C],
    body: Option<&str>,
    thrash_heads: usize,
    released_at: Option<DateTime<Utc>>,
) -> bool {
    doctor_shape(labels)
        && standing_hold(trusted).is_some()
        && !doctor_stopped(trusted, thrash_heads)
        && !body.is_some_and(|b| superseding_park_since(b, released_at))
}

/// Whether one park record is a Champion hold's own reason-only record.
pub(crate) fn is_hold_record(r: &crate::park_record::ParkRecord) -> bool {
    r.blocker.is_none() && r.reason.as_deref().is_some_and(is_hold_reason)
}

pub(crate) fn is_hold_reason(reason: &str) -> bool {
    matches!(
        reason,
        MERGE_RISK_HOLD_REASON | CRITICAL_FILE_HOLD_REASON | ratification::HOLD_REASON
    )
}

fn dated(r: &crate::park_record::ParkRecord) -> Option<DateTime<FixedOffset>> {
    r.at.as_deref()
        .and_then(|a| DateTime::parse_from_rfc3339(a.trim()).ok())
}

/// Champion posts a critical-file release acknowledgement after observing the
/// operator remove the shared blocked label. A new hold notice alone, or the
/// end of a hold that may leave the label applied, cannot retire a human park.
pub(crate) fn blocked_release_at(trusted: &[serde_json::Value]) -> Option<DateTime<Utc>> {
    let release = trusted.iter().rfind(|c| {
        c["body"].as_str().and_then(|b| b.lines().next()) == Some(CRITICAL_FILE_RELEASED_MARKER)
    })?;
    crate::comment_trust::records::created_at(release)
}

/// Whether `body` carries a park record that supersedes the Champion hold in
/// it (#17037): a reason-only, non-transient record of any other kind, newer
/// than the newest hold record — the `by=human` park an operator writes over
/// a held PR ("parked until after …"). Newer is by `at=` when both records
/// carry a parseable one (the #16111 rule, `park-record.md`), else by
/// position: `park-record apply` appends.
///
/// Only a reason-only record counts. A `Blocked by:` record keeps its own
/// release path (Guide's dependency sweep), Champion's evidence-gate record
/// included, and a `--transient` one expires on its own. A body with no hold
/// record, or whose newest park is the hold itself, supersedes nothing. The
/// label does the rest: both dispatch surfaces ask this of a PR that already
/// carries `loom:blocked`, so a leftover record on an unblocked PR is never
/// read.
#[must_use]
pub fn superseding_park(body: &str) -> bool {
    superseding_park_since(body, None)
}

/// Ignore parks known to predate removal of the blocked label. Re-arming
/// the same Champion reason can leave its original record in the PR body.
pub(crate) fn superseding_park_since(body: &str, released_at: Option<DateTime<Utc>>) -> bool {
    let records = crate::park_record::parse(body);
    let holds: Vec<_> = records
        .iter()
        .enumerate()
        .filter(|(_, r)| is_hold_record(r))
        .map(|(i, r)| (i, dated(r)))
        .collect();
    let Some((hold_pos, _)) = holds.last() else {
        return false;
    };
    let hold_at = holds.iter().filter_map(|(_, t)| *t).max();
    records.iter().enumerate().any(|(i, r)| {
        if is_hold_record(r) || r.blocker.is_some() || r.transient.is_some() {
            return false;
        }
        let park_at = dated(r);
        if park_at
            .zip(released_at)
            .is_some_and(|(park, release)| park < release)
        {
            return false;
        }
        match (park_at, hold_at) {
            (Some(t), Some(h)) => t > h,
            _ => i > *hold_pos,
        }
    })
}

/// When the trusted thread last ended each kind of Champion hold (#17778):
/// the creation time of the newest release or clear marker of that kind, the
/// markers [`standing_hold`] reads. A release leaves the hold's park record in
/// the PR body, and the body is author-editable, so whether such a record is
/// a leftover is read here, never off the body.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HoldReleases {
    /// A comment carrying the merge-risk reversal block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_risk: Option<DateTime<Utc>>,
    /// A `critical-file-hold-cleared` or `-release-respected` notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub critical_file: Option<DateTime<Utc>>,
    /// A `ratification-hold-cleared` or `-release-respected` notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ratification: Option<DateTime<Utc>>,
}

impl HoldReleases {
    /// No release or clear marker stands on the thread.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.merge_risk.is_none() && self.critical_file.is_none() && self.ratification.is_none()
    }

    /// Whether the thread ended, after `record` was written, the hold its
    /// reason names. An undated record, or a record postdating every such
    /// marker, is not shown to be a leftover.
    fn retires(&self, record: &crate::park_record::ParkRecord) -> bool {
        let Some(written) = dated(record) else {
            return false;
        };
        let ended = match record.reason.as_deref() {
            Some(MERGE_RISK_HOLD_REASON) => self.merge_risk,
            Some(CRITICAL_FILE_HOLD_REASON) => self.critical_file,
            Some(ratification::HOLD_REASON) => self.ratification,
            _ => None,
        };
        ended.is_some_and(|ended| written < ended)
    }
}

/// [`HoldReleases`] off a PR's trusted comment records, oldest first.
pub(crate) fn hold_releases(trusted: &[serde_json::Value]) -> HoldReleases {
    let newest = |kind: HoldKind| {
        trusted
            .iter()
            .rev()
            .find(|c| c["body"].as_str().is_some_and(|b| kind.ended_by(b)))
            .and_then(|c| crate::comment_trust::records::created_at(c))
    };
    HoldReleases {
        merge_risk: newest(HoldKind::MergeRisk),
        critical_file: newest(HoldKind::CriticalFile),
        ratification: newest(HoldKind::Ratification),
    }
}

/// Why the PR body's park records keep a cycle grant from a PR (#17778):
/// `None` when they do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParkRefusal {
    /// A park the grant does not lift: a person's own park, one naming a
    /// blocker, or a transient one.
    IndependentPark,
    /// A Champion hold's record that no release of its kind on the trusted
    /// thread postdates.
    UnreleasedHold,
    /// No Champion hold stands and nothing in the body is the sweep's own.
    NoSweepPark,
}

/// A cycle grant can lift the sweep's own park. Independent active parks
/// still bind, including an undated human park on a PR with no Champion record.
/// A released hold's leftover record is the sweep's own too, once a trusted
/// release of its kind postdates it ([`HoldReleases::retires`]).
pub(crate) fn park_refusal(
    body: &str,
    champion_hold: bool,
    released_at: Option<DateTime<Utc>>,
    releases: &HoldReleases,
) -> Option<ParkRefusal> {
    let records = crate::park_record::parse(body);
    let mut own = false;
    let last_hold = records
        .iter()
        .rposition(is_hold_record)
        .filter(|_| champion_hold);
    let hold_at = records
        .iter()
        .filter(|r| is_hold_record(r))
        .filter_map(dated)
        .max();
    for (i, park) in records.iter().enumerate() {
        let when = dated(park);
        let retired = !champion_hold && is_hold_record(park) && releases.retires(park);
        if !retired
            && when
                .zip(released_at)
                .is_some_and(|(at, released)| at < released)
        {
            continue;
        }
        if park.blocker.is_some() || park.transient.is_some() {
            return Some(ParkRefusal::IndependentPark);
        }
        if champion_hold && is_hold_record(park) {
            continue;
        }
        if retired {
            own = true;
            continue;
        }
        if last_hold.is_some_and(|pos| when.zip(hold_at).map_or(i < pos, |(at, hold)| at < hold)) {
            continue;
        }
        if park.by.as_deref() == Some("sweep")
            && park
                .reason
                .as_deref()
                .is_some_and(|r| DOCTOR_CAP_REASONS.contains(&r))
        {
            own = true;
            continue;
        }
        return Some(if is_hold_record(park) {
            ParkRefusal::UnreleasedHold
        } else {
            ParkRefusal::IndependentPark
        });
    }
    if own || champion_hold {
        None
    } else {
        Some(ParkRefusal::NoSweepPark)
    }
}

/// [`park_refusal`] as the draw's yes or no.
pub(crate) fn grantable_park(
    body: &str,
    champion_hold: bool,
    released_at: Option<DateTime<Utc>>,
    releases: &HoldReleases,
) -> bool {
    park_refusal(body, champion_hold, released_at, releases).is_none()
}

/// Whether Judge may review a PR (#11861): [`judge_shape`] labels and a
/// Champion hold standing in its **trusted** comments.
#[must_use]
pub fn judge_may_review<L: AsRef<str>, C: AsRef<str>>(labels: &[L], trusted: &[C]) -> bool {
    judge_shape(labels) && standing_hold(trusted).is_some()
}

/// Whether a PR body carries a Champion hold's park record (#11861). A cheap,
/// listing-only hint (the body is author-editable), used only to decide that
/// a Doctor run is worth launching; [`doctor_may_work`] on trusted comments
/// decides what Doctor actually works.
#[must_use]
pub fn body_declares_hold(body: &str) -> bool {
    crate::park_record::parse(body).iter().any(is_hold_record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_self_release_rides_the_reversal_block_and_is_never_a_hold() {
        let hold = format!("{MERGE_RISK_HOLD_MARKER}\n<!-- champion:hold-state head=abc -->");
        // The self-release block is embedded in the pre-merge comment beside
        // the reversal block (#12950): that, not the self-release marker, ends
        // the episode.
        let merge =
            format!("{MERGE_RISK_CLEARED_MARKER}\n{MERGE_RISK_SELF_RELEASE_MARKER}\nconf 0.93");
        assert_eq!(standing_hold(&[hold.as_str(), merge.as_str()]), None);
        // The self-release marker alone neither opens nor closes a hold.
        let lone = format!("{MERGE_RISK_SELF_RELEASE_MARKER}\nconf 0.93");
        assert_eq!(standing_hold(&[lone.as_str()]), None);
        assert_eq!(standing_hold(&[hold.as_str(), lone.as_str()]), Some(HoldKind::MergeRisk));
    }

    #[test]
    fn a_merge_risk_hold_stands_until_a_reversal() {
        let hold = format!("{MERGE_RISK_HOLD_MARKER}\n<!-- champion:hold-state head=abc -->");
        assert_eq!(standing_hold(&[hold.as_str()]), Some(HoldKind::MergeRisk));
        let reversal = format!("Merging.\n{MERGE_RISK_CLEARED_MARKER}\n**Reversing**");
        assert_eq!(standing_hold(&[hold.as_str(), reversal.as_str()]), None);
        // A later hold re-opens it.
        assert_eq!(
            standing_hold(&[hold.as_str(), reversal.as_str(), hold.as_str()]),
            Some(HoldKind::MergeRisk)
        );
    }

    #[test]
    fn a_quoted_marker_is_not_a_hold() {
        let quoted = format!("As the notice says, {MERGE_RISK_HOLD_MARKER} is up.");
        assert_eq!(standing_hold(&[quoted.as_str()]), None);
        assert_eq!(standing_hold::<&str>(&[]), None);
    }

    #[test]
    fn a_critical_file_hold_follows_its_latest_marker() {
        let hold = format!("{CRITICAL_FILE_HOLD_MARKER}\nheld");
        let cleared = format!("{CRITICAL_FILE_CLEARED_MARKER}\ncleared");
        let released = format!("{CRITICAL_FILE_RELEASED_MARKER}\nreleased");
        assert_eq!(standing_hold(&[hold.as_str()]), Some(HoldKind::CriticalFile));
        assert_eq!(standing_hold(&[hold.as_str(), cleared.as_str()]), None);
        assert_eq!(standing_hold(&[hold.as_str(), released.as_str()]), None);
        assert_eq!(
            standing_hold(&[released.as_str(), hold.as_str()]),
            Some(HoldKind::CriticalFile)
        );
    }

    #[test]
    fn critical_file_wins_when_both_stand() {
        let mr = format!("{MERGE_RISK_HOLD_MARKER}\nx");
        let cf = format!("{CRITICAL_FILE_HOLD_MARKER}\ny");
        assert_eq!(standing_hold(&[cf.as_str(), mr.as_str()]), Some(HoldKind::CriticalFile));
    }

    #[test]
    fn a_ratification_hold_outranks_the_others_and_ends_only_on_its_markers() {
        use ratification::{CLEARED_MARKER, HOLD_MARKER, RELEASED_MARKER};
        let rt = format!("{HOLD_MARKER}\nmerging ratifies");
        let cf = format!("{CRITICAL_FILE_HOLD_MARKER}\ny");
        let mr = format!("{MERGE_RISK_HOLD_MARKER}\nx");
        assert_eq!(
            standing_hold(&[cf.as_str(), mr.as_str(), rt.as_str()]),
            Some(HoldKind::Ratification)
        );
        let released = format!("{RELEASED_MARKER}\nreleased");
        let cleared = format!("{CLEARED_MARKER}\ncleared");
        assert_eq!(standing_hold(&[rt.as_str(), released.as_str()]), None);
        assert_eq!(standing_hold(&[rt.as_str(), cleared.as_str()]), None);
        // The hold is a Champion hold: the janitor leaves `loom:pr` beside it,
        // and the capped-PR pass sees it as the hold it must not outlive.
        assert!(is_champion_hold(&["loom:pr", "loom:blocked"], &[rt.as_str()]));
        assert!(body_declares_hold(&crate::park_record::render_park(
            &[],
            Some(HOLD_BY),
            Some("2026-10-21T00:00:00Z"),
            Some(HoldKind::Ratification.reason()),
        )));
    }

    #[test]
    fn the_exception_needs_approval_blocked_and_a_standing_marker() {
        let hold = format!("{MERGE_RISK_HOLD_MARKER}\nx");
        let c = [hold.as_str()];
        assert!(is_champion_hold(&["loom:pr", "loom:blocked"], &c));
        assert!(!is_champion_hold(&["loom:pr"], &c), "no park: not held");
        assert!(!is_champion_hold(&["loom:blocked"], &c), "no approval: not this shape");
        assert!(!is_champion_hold::<&str, &str>(&["loom:pr", "loom:blocked"], &[]));
        assert!(!is_champion_hold(&["loom:pr", "loom:operator"], &c), "the old label");
    }

    #[test]
    fn doctor_works_a_champion_held_pr_only_with_a_trusted_marker() {
        let hold = format!("{MERGE_RISK_HOLD_MARKER}\nx");
        let shape = ["loom:changes-requested", "loom:blocked"];
        assert!(doctor_may_work(&shape, &[hold.as_str()], None));
        // No standing marker: a Doctor-cycle-cap park, not Doctor's.
        assert!(!doctor_may_work::<&str, &str>(&shape, &[], None));
        // Another park beside it, or no changes requested: never.
        for extra in ["loom:operator", "loom:operator-only", "loom:frozen"] {
            let l = ["loom:changes-requested", "loom:blocked", extra];
            assert!(!doctor_may_work(&l, &[hold.as_str()], None), "{extra}");
        }
        assert!(!doctor_may_work(&["loom:pr", "loom:blocked"], &[hold.as_str()], None));
    }

    /// #17037: a park record newer than the Champion hold — the `by=human`
    /// park an operator writes over a held PR (gf180-antifuse#640) — takes the
    /// PR out of Doctor's hands; the verified hold alone keeps its round trip.
    #[test]
    fn a_park_newer_than_the_hold_supersedes_it_for_doctor() {
        let hold = format!("{MERGE_RISK_HOLD_MARKER}\nx");
        let shape = ["loom:changes-requested", "loom:blocked"];
        let rec = |by: &str, at: &str, reason: &str| {
            crate::park_record::render_park(&[], Some(by), Some(at), Some(reason))
        };
        let champion = rec(HOLD_BY, "2026-11-30T22:59:34Z", ratification::HOLD_REASON);
        let human =
            rec("human", "2026-12-05T04:27:21Z", "parked until after the Run 3 GDS (2026-12-16)");
        let superseded = format!("A change.\n\n{champion}\n\n{human}\n");
        assert!(superseding_park(&superseded));
        assert!(!doctor_may_work(&shape, &[hold.as_str()], Some(&superseded)));
        // The verified hold alone, or no body to read, stays Doctor work.
        let alone = format!("A change.\n\n{champion}\n");
        assert!(!superseding_park(&alone));
        assert!(doctor_may_work(&shape, &[hold.as_str()], Some(&alone)));
        assert!(doctor_may_work(&shape, &[hold.as_str()], None));
        // Newer is `at=` first, wherever each record sits in the body: a
        // human park from before the hold is an older leftover, and a later
        // one supersedes the hold even when it is pasted above it.
        let earlier = rec("human", "2026-11-29T00:00:00Z", "wait");
        let later = rec("human", "2026-12-01T00:00:00Z", "wait");
        for older in [
            format!("A change.\n\n{earlier}\n\n{champion}\n"),
            format!("A change.\n\n{champion}\n\n{earlier}\n"),
        ] {
            assert!(!superseding_park(&older), "{older}");
            assert!(doctor_may_work(&shape, &[hold.as_str()], Some(&older)), "{older}");
        }
        assert!(superseding_park(&format!("A change.\n\n{later}\n\n{champion}\n")));
        // An undated record is placed by position: appended after the hold
        // it supersedes, written before it does not.
        let undated = r#"<!-- loom:park Blocked by: (unstated) by=human reason="hold" -->"#;
        assert!(superseding_park(&format!("{alone}\n{undated}")));
        assert!(!superseding_park(&format!("{undated}\n{alone}")));
        // Champion's evidence-gate record and a transient park keep their own
        // release paths: neither supersedes the hold, whatever their date.
        let gate = crate::park_record::render_park(
            &[crate::park_record::BlockerRef::local(8301)],
            Some(HOLD_BY),
            Some("2026-12-05T04:27:21Z"),
            Some("champion merge-risk hold: human evidence gate"),
        );
        assert!(!superseding_park(&format!("{alone}\n{gate}")));
        let transient = crate::park_record::render(&crate::park_record::ParkRecord {
            blocker: None,
            by: Some("builder".into()),
            at: Some("2026-12-05T04:27:21Z".into()),
            reason: None,
            transient: Some(crate::park_record::Transient {
                cause: "capacity:batch".into(),
                attempt: 1,
                until: Some("2026-12-06T00:00:00Z".into()),
            }),
        });
        assert!(!superseding_park(&format!("{alone}\n{transient}")));
        // No hold record at all, or no record: nothing to supersede.
        assert!(!superseding_park(&human));
        assert!(!superseding_park("no record"));
    }

    /// #17778: a release leaves the hold's park record in the PR body. A
    /// cycle grant lifts that record only when the trusted thread shows a
    /// release of its kind after the record was written; the body alone never
    /// retires it, and an independent park beside it still binds.
    #[test]
    fn a_released_hold_s_leftover_record_is_the_sweep_s_own_park_only_on_trusted_evidence() {
        use crate::champion_hold::ratification::{DOCTOR_LINE, RELEASED_MARKER};
        use crate::park_record::{render, render_park, BlockerRef, ParkRecord, Transient};
        use serde_json::json;
        let rec =
            |by: &str, at: &str, reason: &str| render_park(&[], Some(by), Some(at), Some(reason));
        let at = |id: u64, body: &str, created: &str| json!({"id": id, "body": body, "created_at": created});
        let time = |s: &str| Some(s.parse::<DateTime<Utc>>().unwrap());
        let leftover = rec(HOLD_BY, "2026-12-22T15:11:22Z", ratification::HOLD_REASON);
        let body = format!("A change.\n\n{leftover}\n");
        let parsed = crate::park_record::parse(&leftover);
        let record = &parsed[0];
        let routed = at(
            7,
            &format!("{RELEASED_MARKER}\n{DOCTOR_LINE} head=abc -->"),
            "2026-12-22T15:21:18Z",
        );
        let releases = hold_releases(std::slice::from_ref(&routed));
        assert_eq!(releases.ratification, time("2026-12-22T15:21:18Z"));
        assert!(releases.critical_file.is_none() && releases.merge_risk.is_none());
        assert!(releases.retires(record));
        // No hold stands and no sweep park: the record alone refused before.
        let none = HoldReleases::default();
        assert!(none.is_empty());
        assert_eq!(park_refusal(&body, false, None, &none), Some(ParkRefusal::UnreleasedHold));
        assert!(!grantable_park(&body, false, None, &none));
        assert_eq!(park_refusal(&body, false, None, &releases), None);
        assert!(grantable_park(&body, false, None, &releases));
        // A standing hold never needed the evidence.
        assert!(grantable_park(&body, true, None, &none));
        // The evidence must be of the record's kind, and after the record.
        let other = hold_releases(&[at(8, CRITICAL_FILE_CLEARED_MARKER, "2026-12-23T00:00:00Z")]);
        assert_eq!(park_refusal(&body, false, None, &other), Some(ParkRefusal::UnreleasedHold));
        let earlier = hold_releases(&[at(7, RELEASED_MARKER, "2026-12-22T15:00:00Z")]);
        assert_eq!(
            park_refusal(&body, false, None, &earlier),
            Some(ParkRefusal::UnreleasedHold),
            "a release that predates the record covers an earlier episode"
        );
        // A record with no date, or a marker with no time, shows nothing.
        let undated = format!(
            "A change.\n\n{}\n",
            r#"<!-- loom:park Blocked by: (unstated) by=champion reason="champion ratification hold" -->"#
        );
        assert_eq!(
            park_refusal(&undated, false, None, &releases),
            Some(ParkRefusal::UnreleasedHold)
        );
        let unstamped = hold_releases(&[json!({"id": 7, "body": routed["body"]})]);
        assert!(unstamped.is_empty());
        assert_eq!(park_refusal(&body, false, None, &unstamped), Some(ParkRefusal::UnreleasedHold));
        // Each kind reads the markers that end it.
        for (reason, rendered, ends) in [
            (
                MERGE_RISK_HOLD_REASON,
                rec(HOLD_BY, "2026-11-01T00:00:00Z", MERGE_RISK_HOLD_REASON),
                vec![format!("{MERGE_RISK_CLEARED_MARKER}\nconf 0.93")],
            ),
            (
                CRITICAL_FILE_HOLD_REASON,
                rec(HOLD_BY, "2026-11-01T00:00:00Z", CRITICAL_FILE_HOLD_REASON),
                vec![
                    format!("{CRITICAL_FILE_CLEARED_MARKER}\n"),
                    format!("{CRITICAL_FILE_RELEASED_MARKER}\n"),
                ],
            ),
        ] {
            let parsed = crate::park_record::parse(&rendered);
            let own = &parsed[0];
            assert!(!none.retires(own), "{reason}");
            for end in ends {
                let releases = hold_releases(&[at(9, &end, "2026-11-02T00:00:00Z")]);
                assert!(releases.retires(own), "{reason}: {end}");
            }
        }
        // An independent park beside the leftover still binds.
        let transient = render(&ParkRecord {
            blocker: None,
            by: Some("builder".into()),
            at: Some("2026-12-23T04:27:21Z".into()),
            reason: None,
            transient: Some(Transient {
                cause: "capacity:batch".into(),
                attempt: 1,
                until: Some("2026-12-24T00:00:00Z".into()),
            }),
        });
        for independent in [
            rec("human", "2026-12-23T04:27:21Z", "parked until after the tapeout"),
            render_park(
                &[BlockerRef::local(81)],
                Some("human"),
                Some("2026-12-23T04:27:21Z"),
                Some("waiting for data"),
            ),
            transient,
        ] {
            assert_eq!(
                park_refusal(&format!("{body}{independent}\n"), false, None, &releases),
                Some(ParkRefusal::IndependentPark),
                "{independent}"
            );
        }
        // With no hold and no record there is nothing of the sweep's to lift.
        assert_eq!(
            park_refusal("no record", false, None, &releases),
            Some(ParkRefusal::NoSweepPark)
        );
    }

    #[test]
    fn judge_reviews_a_champion_hold_handed_back_only_with_a_trusted_marker() {
        let hold = format!("{MERGE_RISK_HOLD_MARKER}\nx");
        for stage in ["loom:review-requested", "loom:reviewing"] {
            assert!(judge_may_review(&[stage, "loom:blocked"], &[hold.as_str()]), "{stage}");
            assert!(!judge_may_review::<&str, &str>(&[stage, "loom:blocked"], &[]), "{stage}");
            assert!(!judge_may_review(&[stage, "loom:blocked", "loom:operator"], &[hold.as_str()]));
        }
        assert!(!judge_may_review(&["loom:changes-requested", "loom:blocked"], &[hold.as_str()]));
    }

    #[test]
    fn a_capped_held_pr_is_not_doctor_work() {
        let hold = format!("{MERGE_RISK_HOLD_MARKER}\nx");
        let cap = "PR #7 blocked: doctor cycle exhausted after 3 Doctor→Judge round(s)";
        let shape = ["loom:changes-requested", "loom:blocked"];
        assert!(!doctor_may_work(&shape, &[hold.as_str(), cap], None));
        // A cap from before the current hold episode does not count.
        assert!(doctor_may_work(&shape, &[cap, hold.as_str()], None));
        // The durable marker is the cap record (#11861).
        let marked = format!("{DOCTOR_CYCLE_CAP_MARKER}\nPR #7 parked");
        assert!(!doctor_may_work(&shape, &[hold.as_str(), marked.as_str()], None));
        // The emitted terminal line with its optional human-attention suffix
        // (`sweep-wave-lifecycle.md`, `sweep-mode-c-lifecycle.md`) is a cap in
        // either episode position.
        let attention =
            "PR #7 blocked: doctor cycle exhausted after 3 Doctor→Judge round(s); human attention required";
        assert!(!doctor_may_work(&shape, &[hold.as_str(), attention], None));
        assert!(doctor_may_work(&shape, &[attention, hold.as_str()], None));
    }

    /// #17167: a held PR whose last five reviewed heads each drew a blocking
    /// verdict stops Doctor with no cap record on the thread. The default
    /// reader and the configured one agree, `0` turns the bound off, and a
    /// head every reviewer approves ends the streak.
    #[test]
    fn a_thrashing_held_pr_is_not_doctor_work() {
        let hold = format!("{MERGE_RISK_HOLD_MARKER}\nx");
        let shape = ["loom:changes-requested", "loom:blocked"];
        let key = |verdict: &str, head: usize| {
            format!(
                "<!-- RATIFY-KEY: ee verdict={verdict} block=o/r#7 sha={head:040x} \
                 reviewer=ratification-ee date=2026-12-06T00:00:00Z -->"
            )
        };
        // A cap record from before this hold episode stops nothing.
        let mut thread = vec![
            format!("{DOCTOR_CYCLE_CAP_MARKER}\nparked last episode"),
            hold,
        ];
        for head in 0..4 {
            thread.push(key("request-changes", head));
        }
        assert!(doctor_may_work(&shape, &thread, None), "four blocked heads");
        thread.push(key("request-changes", 4));
        assert!(!doctor_may_work(&shape, &thread, None), "five: the bound holds Doctor");
        assert!(doctor_may_work_bounded(&shape, &thread, None, 0), "0: off");
        assert!(doctor_may_work_bounded(&shape, &thread, None, 6), "six: not enough heads");
        assert!(doctor_stopped(&thread, review_thrash::DEFAULT_HEADS));
        // The marker-based cap alone does not stop Doctor: nothing wrote a
        // record for this streak.
        assert!(!doctor_cycle_capped(&thread));
        assert!(review_thrash::read(&thread, review_thrash::DEFAULT_HEADS).record_due);
        // A head every reviewer approves ends the streak.
        thread.push(key("approve", 5));
        assert!(!doctor_stopped(&thread, review_thrash::DEFAULT_HEADS));
        assert!(doctor_may_work(&shape, &thread, None));
    }

    #[test]
    fn historical_terminal_reports_cap_only_the_current_hold_episode() {
        let hold = format!("{MERGE_RISK_HOLD_MARKER}\nx");
        let shape = ["loom:changes-requested", "loom:blocked"];
        let retained_reports = [
            // https://github.com/2AMLogic/loom/pull/5397#issuecomment-5189526465
            "PR #5397 blocked: doctor cycle exhausted after 2 Doctor→Judge round(s); human attention required.",
            // https://github.com/2AMLogic/loom/pull/4519#issuecomment-5128197289
            "Marking `loom:blocked`. PR #4519 blocked: doctor cycle exhausted after 2 Doctor→Judge round(s); human attention required.",
            // https://github.com/2AMLogic/loom/pull/10406#issuecomment-5993105200
            "Sweep (run sweep-20261005T094112Z-3364552-5dbe0b3b): PR #10406 blocked: doctor cycle exhausted after 2 Doctor→Judge rounds (one grace cycle granted); human attention required. Two Judges disagreed at head 7c03fea1c.",
        ];
        for report in retained_reports {
            assert!(!doctor_may_work(&shape, &[hold.as_str(), report], None), "{report}");
            assert!(doctor_may_work(&shape, &[report, hold.as_str()], None), "{report}");
            assert!(
                doctor_may_work(&shape, &[hold.as_str(), &format!("> {report}")], None),
                "{report}"
            );
        }
    }

    #[test]
    fn trusted_prose_quoting_the_cap_phrase_is_not_a_cap() {
        let hold = format!("{MERGE_RISK_HOLD_MARKER}\nx");
        let shape = ["loom:changes-requested", "loom:blocked"];
        assert!(doctor_may_work(&shape, &[hold.as_str()], None));
        // #14862: a trusted audit denies a cap while quoting the legacy
        // phrase — the capped-PR recovery pass did not apply, so the PR keeps
        // its Doctor round trip under the standing hold.
        let audit = "Audit: no Doctor cap exists on this PR. The phrase \"doctor cycle exhausted\" was quoting the cap rule, not recording one, so the capped-PR recovery pass did not apply.";
        assert!(doctor_may_work(&shape, &[hold.as_str(), audit], None));
        // Prose carrying the record's words mid-line, not as the record, is
        // prose: the whole line must be the terminal record.
        let quoted = "The earlier sweep logged PR #7 blocked: doctor cycle exhausted after 3 Doctor→Judge round(s) before this hold episode began.";
        assert!(doctor_may_work(&shape, &[hold.as_str(), quoted], None));
        // A bare mention of the phrase alone is not a record either.
        assert!(doctor_may_work(&shape, &[hold.as_str(), "doctor cycle exhausted"], None));
    }

    #[test]
    fn a_capped_hold_recommendation_counts_only_after_the_current_hold() {
        let hold = format!("{MERGE_RISK_HOLD_MARKER}\nx");
        let rec = format!("{CAPPED_HOLD_RECOMMENDATION_MARKER}\nreview, close or release");
        assert!(capped_hold_routed(&[hold.as_str(), rec.as_str()]));
        assert!(!capped_hold_routed(&[rec.as_str(), hold.as_str()]), "a new hold episode");
        assert!(!capped_hold_routed(&[hold.as_str()]));
        let quoted = format!("see {CAPPED_HOLD_RECOMMENDATION_MARKER}");
        assert!(!capped_hold_routed(&[hold.as_str(), quoted.as_str()]), "quoted");
    }

    #[test]
    fn a_body_doctor_cap_is_recognised_by_reason_or_marker() {
        let rec = |reason: &str| {
            crate::park_record::render_park(
                &[],
                Some("sweep"),
                Some("2026-10-14T00:00:00Z"),
                Some(reason),
            )
        };
        assert!(body_declares_doctor_cap(&rec("doctor cycle exhausted")));
        assert!(body_declares_doctor_cap(&rec("doctor cap")));
        assert!(body_declares_doctor_cap(&format!("body\n{DOCTOR_CYCLE_CAP_MARKER}")));
        assert!(!body_declares_doctor_cap(&rec(MERGE_RISK_HOLD_REASON)));
        assert!(!body_declares_doctor_cap(&rec("rebase budget exhausted")));
        assert!(!body_declares_doctor_cap("no record"));
    }

    #[test]
    fn the_held_approval_shape_excludes_operator_holds() {
        assert!(held_approval_shape(&["loom:pr", "loom:blocked"]));
        assert!(held_approval_shape(&["loom:pr", "loom:needs-capability"]), "retired name");
        assert!(!held_approval_shape(&["loom:pr"]));
        assert!(!held_approval_shape(&["loom:blocked", "loom:changes-requested"]));
        for op in ["loom:operator", "loom:operator-only"] {
            assert!(!held_approval_shape(&["loom:pr", "loom:blocked", op]), "{op}");
        }
    }

    #[test]
    fn a_body_hold_record_is_recognised_by_reason() {
        let rec = |reason: &str| {
            crate::park_record::render_park(
                &[],
                Some(HOLD_BY),
                Some("2026-10-14T00:00:00Z"),
                Some(reason),
            )
        };
        assert!(body_declares_hold(&rec(MERGE_RISK_HOLD_REASON)));
        assert!(body_declares_hold(&rec(CRITICAL_FILE_HOLD_REASON)));
        assert!(!body_declares_hold(&rec("doctor cycle cap")));
        assert!(!body_declares_hold("no record"));
    }

    #[test]
    fn reasons_are_distinct_and_render_into_a_reason_only_record() {
        assert_ne!(HoldKind::MergeRisk.reason(), HoldKind::CriticalFile.reason());
        let line = crate::park_record::render_park(
            &[],
            Some(HOLD_BY),
            Some("2026-10-14T00:00:00Z"),
            Some(MERGE_RISK_HOLD_REASON),
        );
        let records = crate::park_record::parse(&line);
        assert_eq!(records.len(), 1);
        assert!(records[0].blocker.is_none(), "reason-only: the release pass skips it");
        assert_eq!(records[0].reason.as_deref(), Some(MERGE_RISK_HOLD_REASON));
    }

    fn hold_note(head: &str) -> String {
        format!("{MERGE_RISK_HOLD_MARKER}\n<!-- champion:hold-state head={head} -->\nHolding")
    }

    #[test]
    fn a_hold_records_its_head_until_something_releases_it() {
        let hold = hold_note("abc1234");
        assert_eq!(unreleased_hold_head(&[hold.as_str()]), Some("abc1234".into()));
        let empty: [&str; 0] = [];
        assert_eq!(unreleased_hold_head(&empty), None, "no record fails open");
        assert_eq!(unreleased_hold_head(&["just prose"]), None);
        // The latest record wins.
        let later = hold_note("def5678");
        assert_eq!(unreleased_hold_head(&[hold.as_str(), later.as_str()]), Some("def5678".into()));
        // Unrelated chatter after the hold does not release it.
        assert_eq!(
            unreleased_hold_head(&[hold.as_str(), "do not clear the hold yet"]),
            Some("abc1234".into())
        );
    }

    #[test]
    fn an_operator_clear_or_a_judge_verdict_after_the_hold_releases_it() {
        let hold = hold_note("abc1234");
        for release in [
            "clear the hold \u{2014} QA signed off",
            "  Cleared: fine",
            "merge anyway, it is urgent",
            "<!-- loom:verdict-sha sha=abc1234 verdict=approved -->\n**Approved**",
            // #12594: closing an operator release condition must redraw the PR.
            "<!-- loom:release-condition-met -->\npredecessor merged, healthy on every host",
        ] {
            assert_eq!(unreleased_hold_head(&[hold.as_str(), release]), None, "{release}");
        }
        // The condition itself, or a notice quoting the -met marker, is not a release.
        assert_eq!(
            unreleased_hold_head(&[
                hold.as_str(),
                "<!-- loom:release-condition -->\nrelease after #12000 merges",
                "Not merging: it closes when a comment opens with `<!-- loom:release-condition-met -->`",
            ]),
            Some("abc1234".into())
        );
        // A release that predates a fresh hold record does not carry over.
        let fresh = hold_note("def5678");
        assert_eq!(
            unreleased_hold_head(&[hold.as_str(), "clear the hold", fresh.as_str()]),
            Some("def5678".into())
        );
    }

    /// #16722: a trusted comment after the record that is neither the
    /// dispatch's own bookkeeping nor Champion's own output is a new input
    /// for the draw's re-read. `unreleased_hold_head` and the Doctor
    /// handback's `repairable_hold_head` ignore it: chatter does not release
    /// a hold.
    #[test]
    fn a_newer_trusted_comment_is_a_new_hold_input() {
        let newer_hold_input = |bodies: &[&str]| {
            let records: Vec<_> = bodies
                .iter()
                .map(|body| serde_json::json!({"body": body}))
                .collect();
            hold_inputs(&records).1
        };
        let hold = hold_note("abc1234");
        let empty: [&str; 0] = [];
        assert!(!newer_hold_input(&empty));
        assert!(
            !newer_hold_input(&["just prose"]),
            "no record: the head-only rule draws it anyway"
        );
        assert!(!newer_hold_input(&[hold.as_str()]));
        assert!(newer_hold_input(&[hold.as_str(), "do not clear the hold yet"]));
        assert!(newer_hold_input(&[
            hold.as_str(),
            "<!-- loom:verdict-sha sha=abc1234 verdict=approved -->\n**Approved**",
        ]));
        // The dispatch's own bookkeeping changes on every run and is no input.
        for bookkeeping in [
            "<!-- loom:pr-lease role=champion host=h sweep=s -->",
            "<!-- loom:pr-lease-released role=curator host=h -->",
            "<!-- loom:claim-activity sweep=s -->",
            "<!-- loom:lease host=h sweep=s -->",
        ] {
            assert!(!newer_hold_input(&[hold.as_str(), bookkeeping]), "{bookkeeping}");
        }
        // Nor is Champion's own output: it must not release its own hold.
        for own in [
            "<!-- champion:capped-hold-recommendation -->\nHeld for 7 days",
            "Held-PR health: nothing changed.\n\n---\n*Automated by Champion role*",
        ] {
            assert!(is_champion_output(own), "{own}");
            assert!(!newer_hold_input(&[hold.as_str(), own]), "{own}");
        }
        for human in [
            "Please investigate the champion:merge-risk-hold decision after my review.",
            "I mean `<!-- champion:merge-risk-hold -->`.",
            "The `<!-- champion:hold-state head=abc1234 -->` marker needs a second look.",
            "> <!-- champion:merge-risk-hold -->",
            "The text says *Automated by Champion role*.",
        ] {
            assert!(newer_hold_input(&[hold.as_str(), human]), "{human}");
        }
        assert!(is_champion_output("Still held.\n\n*Automated by Champion role*\n\n[loom dashboard](https://example.org/pr/1)\n<!-- loom:dashboard-link -->"));
        // A re-record moves the record past what came before it.
        assert!(!newer_hold_input(&[
            hold.as_str(),
            "please look",
            hold_note("abc1234").as_str(),
        ]));
        // The Doctor handback's rule is unchanged.
        assert_eq!(unreleased_hold_head(&[hold.as_str(), "please look"]), Some("abc1234".into()));
        assert_eq!(repairable_hold_head(&[hold.as_str(), "please look"]), Some("abc1234".into()));
    }

    /// #18136: merge-risk's release phrases, as `champion-pr-merge.md` lists
    /// them ("Sticky holds"), and the near misses it says do not release.
    #[test]
    fn a_merge_risk_release_opens_with_the_instruction() {
        for release in [
            "clear the hold \u{2014} verified",
            "lift this hold: fine",
            "@champion please, override hold",
            "  Cleared: fine",
            "override: reviewed on staging",
            "merge anyway, it is urgent",
            "ok to merge \u{2014} checked",
            "Proceed with the merge.",
            "<!-- loom:release-condition-met -->\nhealthy on every host",
        ] {
            assert!(is_merge_risk_release(release), "{release}");
        }
        for chatter in [
            "do not merge anyway",
            "Do not clear the hold yet",
            "is it ok to merge?",
            "ok to merge?",
            "looks fine, clear the hold",
            "clearance is pending",
            "<!-- champion:note -->\nclear the hold",
            "clear the hold\n\n*Automated by Champion role*",
        ] {
            assert!(!is_merge_risk_release(chatter), "{chatter}");
        }
    }

    /// #16722: the draw compares trusted reviews with the newest record
    /// comment's own `created_at`.
    #[test]
    fn the_record_time_comes_from_the_newest_hold_notice() {
        let hold_recorded_at = |records: &[serde_json::Value]| hold_inputs(records).0;
        let record =
            |body: &str, at: &str| serde_json::json!({"id": 1, "body": body, "created_at": at});
        let none: [serde_json::Value; 0] = [];
        assert_eq!(hold_recorded_at(&none), None);
        assert_eq!(hold_recorded_at(&[record("prose", "2026-12-03T09:00:00Z")]), None);
        let hold = hold_note("abc1234");
        let fresh = hold_note("def5678");
        assert_eq!(
            hold_recorded_at(&[
                record(&hold, "2026-12-03T09:00:00Z"),
                record("please look", "2026-12-03T09:05:00Z"),
            ]),
            Some("2026-12-03T09:00:00Z".parse().unwrap())
        );
        assert_eq!(
            hold_recorded_at(&[
                record(&hold, "2026-12-03T09:00:00Z"),
                record(&fresh, "2026-12-03T10:00:00Z"),
            ]),
            Some("2026-12-03T10:00:00Z".parse().unwrap())
        );
        // A record comment that carries no timestamp names none.
        assert_eq!(hold_recorded_at(&[serde_json::json!({"id": 1, "body": hold})]), None);
    }

    /// #16722: the forge keeps an edited comment in its place in creation
    /// order, so an input older than the record that is edited after it is
    /// found by its edit time, never by the reverse scan.
    #[test]
    fn an_edit_after_the_record_to_an_older_trusted_comment_is_a_new_hold_input() {
        const BEFORE: &str = "2026-12-03T09:00:00Z";
        const HOLD: &str = "2026-12-03T10:00:00Z";
        const AFTER: &str = "2026-12-03T10:30:00Z";
        let record = |id: u64, body: &str, created: &str, updated: &str| serde_json::json!({"id": id, "body": body, "created_at": created, "updated_at": updated});
        let hold = hold_note("abc1234");
        let newer = |body: &str, updated: &str| {
            hold_inputs(&[
                record(1, body, BEFORE, updated),
                record(2, &hold, HOLD, HOLD),
            ])
            .1
        };
        let finding = "Finding: the retry never backs off.";
        assert!(!newer(finding, BEFORE), "never edited");
        assert!(!newer(finding, "2026-12-03T09:30:00Z"), "edited before the record");
        assert!(newer(finding, AFTER), "edited after the record");
        assert!(newer(finding, HOLD), "an edit in the record's own second is ambiguous");
        assert!(!newer(finding, "unreadable"), "no edit time is no observation");
        // A renewed lease and Champion's own earlier notice are no inputs.
        assert!(!newer("<!-- loom:pr-lease role=judge host=h sweep=s -->", AFTER));
        assert!(!newer("<!-- champion:capped-hold-recommendation -->\nHeld for 7 days", AFTER));
        // The record itself, edited in place, does not release itself.
        assert!(!hold_inputs(&[record(2, &hold, HOLD, AFTER)]).1);
        // A record written after the edit covers it.
        assert!(
            !hold_inputs(&[
                record(1, finding, BEFORE, AFTER),
                record(2, &hold, HOLD, HOLD),
                record(3, &hold, "2026-12-03T11:00:00Z", "2026-12-03T11:00:00Z"),
            ])
            .1
        );
    }

    /// #16722: a ratification hold whose Doctor handoff is still pending is
    /// told apart from one that merely stands.
    #[test]
    fn a_pending_ratification_handoff_is_read_from_the_latest_notice() {
        use ratification::{HOLD_MARKER, RELEASED_MARKER};
        let hold = format!("{HOLD_MARKER}\n<!-- champion:hold-state head=abc1234 -->");
        let pending = format!("{hold}\n<!-- champion:ratification-doctor-pending -->");
        let routed = format!(
            "{RELEASED_MARKER}\n<!-- champion:hold-state head=abc1234 -->\n\
             <!-- champion:ratification-doctor head=abc1234 -->"
        );
        let none: [&str; 0] = [];
        assert!(!ratification_handoff_pending(&none));
        assert!(!ratification_handoff_pending(&[hold.as_str()]));
        assert!(ratification_handoff_pending(&[hold.as_str(), pending.as_str()]));
        // A person quoting the marker in prose records nothing.
        assert!(!ratification_handoff_pending(&[
            hold.as_str(),
            "Why does it say `<!-- champion:ratification-doctor-pending -->`?",
        ]));
        // Once the handoff lands, or a plain hold replaces the notice, it is over.
        assert!(!ratification_handoff_pending(&[pending.as_str(), routed.as_str()]));
        assert!(!ratification_handoff_pending(&[pending.as_str(), hold.as_str()]));
    }

    #[test]
    fn a_hold_records_its_standing_authorization_digest() {
        let with = format!(
            "{MERGE_RISK_HOLD_MARKER}\n<!-- champion:hold-state head=abc1234 auth=0123456789abcdef -->"
        );
        assert_eq!(
            unreleased_hold(&[with.as_str()]),
            Some(("abc1234".into(), Some("0123456789abcdef".into())))
        );
        // Legacy marker: head only.
        let legacy = hold_note("abc1234");
        assert_eq!(unreleased_hold(&[legacy.as_str()]), Some(("abc1234".into(), None)));
        assert_eq!(unreleased_hold_head(&[with.as_str()]), Some("abc1234".into()));
        // The newest record's digest wins, not an older one's.
        assert_eq!(
            unreleased_hold(&[with.as_str(), legacy.as_str()]),
            Some(("abc1234".into(), None))
        );
        // A run that could not establish the set says so (#17695); the record
        // a later run posts at the same head supersedes it.
        let unresolved = format!("{legacy}\n{}", standing_auth::UNRESOLVED_MARKER);
        assert_eq!(
            unreleased_hold(&[unresolved.as_str()]),
            Some(("abc1234".into(), Some(standing_auth::UNRESOLVED_DIGEST.into())))
        );
        assert_eq!(
            unreleased_hold(&[unresolved.as_str(), with.as_str()]),
            Some(("abc1234".into(), Some("0123456789abcdef".into())))
        );
        // A release after the hold drops the digest with the head.
        assert_eq!(unreleased_hold(&[with.as_str(), "clear the hold"]), None);
    }

    #[test]
    fn the_digest_ignores_key_order_and_treats_absent_as_empty() {
        use serde_json::json;
        let a = json!([{"id": "x", "classes": ["a"]}]);
        let b = json!([{"classes": ["a"], "id": "x"}]);
        assert_eq!(digest_of(Some(&a)), digest_of(Some(&b)));
        assert_ne!(digest_of(Some(&a)), digest_of(Some(&json!([{"id": "y"}]))));
        let empty = digest_of(Some(&json!([])));
        assert_eq!(digest_of(None), empty);
        assert_eq!(digest_of(Some(&json!(null))), empty);
        assert_eq!(empty.len(), 16);
    }
}
