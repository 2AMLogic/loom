//! What a merge batch writes on the forge (#17954, ADR-0029 §§6 and 8): the
//! candidate PR's record of what was built, the members' reservations, and the
//! notes that end an attempt.
//!
//! Everything here is text to render and text to read back. None of it is
//! authority: a record is a claim that [`super::verify::verify`] re-checks
//! against git objects and fresh member facts, and it is read only from a
//! candidate a trusted author opened on the candidate branch of the repository
//! itself ([`super::publish`] applies both). The same text copied into another
//! PR, a comment or an outsider's candidate is prose.

use super::git::is_oid;
use super::{BatchRecord, Member};
use crate::merge_pr::labels;
use crate::merge_pr::sequence::{self, html_comment_spans, SequenceMarker};

/// Marker that opens a record in the candidate PR's body.
pub const RECORD_PREFIX: &str = "<!-- loom:merge-batch";
/// One member line of a record, in construction order.
pub const MEMBER_PREFIX: &str = "<!-- loom:merge-batch-member";
/// The note that closes an unlanded candidate.
pub const ABORT_PREFIX: &str = "<!-- loom:merge-batch-abort";
/// Written by reconciliation (#17955) once a merged batch is fully reconciled.
/// Until a trusted one is on the merged candidate, the slot stays taken.
pub const RECONCILED_PREFIX: &str = "<!-- loom:merge-batch-reconciled";
/// The one notice that batching paused after repeated aborts.
pub const PAUSED_PREFIX: &str = "<!-- loom:merge-batch-paused";

/// A Champion pass found one PR passing every merge criterion at a head.
pub const OFFER_PREFIX: &str = "<!-- loom:merge-batch-offer";

/// The abort cause of a candidate its Judge review rejected.
pub const REJECTED_CAUSE: &str = "candidate-rejected";

/// The label that asks for the candidate's own Judge review (§1).
pub const REVIEW_REQUESTED: &str = "loom:review-requested";

/// The candidate PR's title.
#[must_use]
pub fn candidate_title(record: &BatchRecord) -> String {
    format!("Merge batch {}: {} approved PRs", record.id, record.members.len())
}

/// The candidate PR's body: the machine record, then the same facts for the
/// reviewer. It names every member without an issue-closing keyword, because
/// linked issues are reconciled per member after landing (§9).
#[must_use]
pub fn candidate_body(record: &BatchRecord, default_branch: &str) -> String {
    let mut out = format!(
        "{RECORD_PREFIX} id={} base={} head={} members={} -->\n",
        record.id,
        record.base,
        record.candidate_head,
        record.members.len()
    );
    for m in &record.members {
        out.push_str(&format!(
            "{MEMBER_PREFIX} n={} head={} merge={} tree={} -->\n",
            m.number, m.head, m.merge_commit, m.tree
        ));
    }
    out.push_str(&format!(
        "\n## Merge batch `{}`\n\n\
         This candidate combines {} individually approved PRs into one branch, one mechanical \
         merge commit per member in the order below (ADR-0029). It needs its own Judge verdict \
         on this exact head and its own CI run: the member approvals only made these PRs \
         eligible. Review the whole combined diff.\n\n\
         - Base: `{}` on `{default_branch}`\n\
         - Candidate head: `{}`\n\n\
         | Order | Member | Head | Merge commit | Expected tree |\n\
         |---|---|---|---|---|\n",
        record.id,
        record.members.len(),
        record.base,
        record.candidate_head
    ));
    for (i, m) in record.members.iter().enumerate() {
        out.push_str(&format!(
            "| {} | #{} | `{}` | `{}` | `{}` |\n",
            i + 1,
            m.number,
            m.head,
            m.merge_commit,
            m.tree
        ));
    }
    out.push_str(
        "\nEvery member is reserved (`loom:sequenced`) while this candidate is open and is not \
         merged on its own. A push to this branch or to a member ends the attempt: a candidate \
         is never repaired in place. Linked issues are handled per member after landing.\n\n\
         ---\n\
         *Automated by loom-daemon merge-pr batch-publish (#17954)*\n",
    );
    out
}

/// The fields of one single-line marker, or `None` when `span` (the text
/// inside an HTML comment) is not the marker `prefix` opens, followed by
/// `key=value` fields only.
fn fields<'a>(span: &'a str, prefix: &str) -> Option<Vec<(&'a str, &'a str)>> {
    let rest = span
        .trim()
        .strip_prefix(prefix.trim_start_matches("<!-- "))?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    rest.split_whitespace().map(|f| f.split_once('=')).collect()
}

fn field<'a>(fields: &[(&'a str, &'a str)], key: &str) -> Option<&'a str> {
    let mut found = fields.iter().filter(|(k, _)| *k == key).map(|(_, v)| *v);
    let value = found.next()?;
    found.next().is_none().then_some(value)
}

fn oid(fields: &[(&str, &str)], key: &str) -> Option<String> {
    field(fields, key).filter(|v| is_oid(v)).map(str::to_string)
}

/// A `batch-<8 hex>` id.
#[must_use]
pub fn is_batch_id(s: &str) -> bool {
    s.strip_prefix("batch-")
        .is_some_and(|hex| hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Read the record out of a candidate body. `None` unless there is exactly one
/// well-formed header and as many well-formed member lines as it announces:
/// two records, a truncated one or a hand-edited one are all "no record". The
/// caller decides whether the body's author is to be believed at all.
#[must_use]
pub fn parse_record(body: &str) -> Option<BatchRecord> {
    let mut header = None;
    let mut members = Vec::new();
    for span in body.lines().flat_map(html_comment_spans) {
        if let Some(f) = fields(span, MEMBER_PREFIX) {
            members.push(Member {
                number: field(&f, "n")?.parse::<u32>().ok().filter(|n| *n > 0)?,
                head: oid(&f, "head")?,
                merge_commit: oid(&f, "merge")?,
                tree: oid(&f, "tree")?,
            });
        } else if let Some(f) = fields(span, RECORD_PREFIX) {
            if header.is_some() {
                return None;
            }
            let count = field(&f, "members")?.parse::<usize>().ok()?;
            let id = field(&f, "id").filter(|id| is_batch_id(id))?.to_string();
            header = Some((id, oid(&f, "base")?, oid(&f, "head")?, count));
        }
    }
    let (id, base, candidate_head, count) = header?;
    (members.len() == count).then_some(BatchRecord {
        id,
        base,
        candidate_head,
        members,
    })
}

/// The reservation one member carries while its batch is in flight: the
/// `loom:sequenced` primitive (#9378), sequenced behind the candidate at its
/// recorded head, with the batch id as the plan.
///
/// It has no `source=pass`, so it is a **hard** hold: the ordering pass never
/// expires, stall-releases or retires it. It ends when the candidate lands at
/// the recorded head (the ordering pass releases it), when either pin moves
/// (void), or when the attempt is aborted (released here).
#[must_use]
pub fn reservation(candidate_pr: u32, record: &BatchRecord, member: &Member) -> SequenceMarker {
    SequenceMarker {
        after: candidate_pr,
        pred_head: record.candidate_head.clone(),
        follower_head: member.head.clone(),
        plan: record.id.clone(),
        source: None,
    }
}

/// The comment that writes `marker` on a member.
#[must_use]
pub fn reservation_comment(marker: &SequenceMarker) -> String {
    format!(
        "**Reserved by merge batch `{}`** (ADR-0029)\n\n\
         This PR is a member of batch candidate #{}. While that candidate is open this PR \
         carries `{}` and is not merged on its own: the candidate gets one Judge review and one \
         CI run for the whole batch. This PR's own approval and labels are unchanged. If the \
         candidate lands, this PR is marked merged with it. If the attempt ends first, the \
         reservation is released and this PR is an ordinary approved PR again.\n\n\
         {}\n\n\
         ---\n\
         *Automated by loom-daemon merge-pr batch-publish (#17954)*",
        marker.plan,
        marker.after,
        labels::SEQUENCED,
        sequence::marker_text(marker)
    )
}

/// The comment that releases batch `id`'s reservation on a member. Its first
/// line is the tombstone [`sequence::parse_live`] honours.
#[must_use]
pub fn release_comment(id: &str, cause: &str) -> String {
    format!(
        "{}\n\
         **Merge batch `{id}` released this reservation** ({cause}). This PR is back in the \
         ordinary merge pipeline with its approval and labels as they were.\n\n\
         ---\n\
         *Automated by loom-daemon merge-pr batch-publish (#17954)*",
        sequence::release_marker_text(id)
    )
}

/// Where batch `expected`'s reservation stands on one member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reservation {
    /// The exact reservation is the member's live hold.
    Live,
    /// Never written: publication stopped before reaching this member.
    Missing,
    /// Written, and no longer the live hold: the label is gone, a tombstone
    /// followed it, or another marker superseded it. Never re-applied.
    Lost,
}

/// Classify `expected` against a member's labels and its trusted comment
/// bodies, oldest first.
#[must_use]
pub fn reservation_state(
    member_labels: &[String],
    trusted: &[String],
    expected: &SequenceMarker,
) -> Reservation {
    let held = member_labels.iter().any(|l| l.trim() == labels::SEQUENCED);
    let written = trusted
        .iter()
        .any(|b| b.contains(&sequence::marker_text(expected)));
    if held && sequence::parse_live(trusted).as_ref() == Some(expected) {
        Reservation::Live
    } else if written {
        Reservation::Lost
    } else {
        Reservation::Missing
    }
}

/// A live batch membership, for a reader that must tell a reserved member from
/// ordinary approved backlog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Membership {
    pub batch: String,
    pub candidate_pr: u32,
    pub candidate_head: String,
    /// The member head the reservation pins.
    pub member_head: String,
}

/// The batch a PR is a live member of, from durable state alone: it carries
/// `loom:sequenced`, and its live trusted sequencing marker is a batch plan.
/// A released, voided or superseded reservation is not a membership, and
/// neither is a `cons-` or an ordering hold.
#[must_use]
pub fn live_membership(member_labels: &[String], trusted: &[String]) -> Option<Membership> {
    if !member_labels.iter().any(|l| l.trim() == labels::SEQUENCED) {
        return None;
    }
    let marker = sequence::parse_live(trusted).filter(|m| is_batch_id(&m.plan))?;
    Some(Membership {
        batch: marker.plan,
        candidate_pr: marker.after,
        candidate_head: marker.pred_head,
        member_head: marker.follower_head,
    })
}

/// The note that closes an unlanded candidate, with the abort cause.
#[must_use]
pub fn abort_comment(id: &str, cause: &str, detail: &str) -> String {
    format!(
        "{ABORT_PREFIX} id={id} cause={cause} -->\n\
         **Merge batch `{id}` aborted** ({cause}): {detail}\n\n\
         This candidate is withdrawn and is never repaired in place. Its members keep their \
         own approvals and labels; only this batch's reservations are released. A later batch \
         is a new candidate with a new head, its own CI run and its own Judge verdict.\n\n\
         ---\n\
         *Automated by loom-daemon merge-pr batch-publish (#17954)*"
    )
}

/// The durable form of `--passed <PR>@<head>`. A dispatched Champion step judges
/// one PR, so several of them together are what fills a batch.
#[must_use]
pub fn offer_comment(head: &str) -> String {
    format!(
        "{OFFER_PREFIX} head={head} -->\n\
         **Eligible for a merge batch** at `{head}`: a Champion pass found every merge criterion \
         passing at this head. This holds nothing and authorizes no merge. The PR still merges \
         on its own as usual, and every criterion that can be read is read again before a batch \
         takes it (ADR-0029).\n\n\
         ---\n\
         *Automated by loom-daemon merge-pr batch-publish (#17954)*"
    )
}

/// Whether a trusted comment offers this exact head.
#[must_use]
pub fn offered_at(trusted: &[String], head: &str) -> bool {
    trusted
        .iter()
        .flat_map(|b| b.lines())
        .flat_map(html_comment_spans)
        .filter_map(|span| fields(span, OFFER_PREFIX))
        .any(|f| oid(&f, "head").as_deref() == Some(head))
}

/// Whether a trusted comment already records an abort of batch `id`.
#[must_use]
pub fn abort_recorded(trusted: &[String], id: &str) -> bool {
    has_marker(trusted, ABORT_PREFIX, id)
}

/// Whether a trusted comment records that batch `id` ended because its
/// candidate's review requested changes (§8): that set is not batched again
/// until its heads change.
#[must_use]
pub fn rejection_recorded(trusted: &[String], id: &str) -> bool {
    trusted
        .iter()
        .flat_map(|b| b.lines())
        .flat_map(html_comment_spans)
        .filter_map(|span| fields(span, ABORT_PREFIX))
        .any(|f| field(&f, "id") == Some(id) && field(&f, "cause") == Some(REJECTED_CAUSE))
}

/// Whether a trusted comment says batch `id` is fully reconciled.
#[must_use]
pub fn reconciled(trusted: &[String], id: &str) -> bool {
    has_marker(trusted, RECONCILED_PREFIX, id)
}

fn has_marker(trusted: &[String], prefix: &str, id: &str) -> bool {
    trusted
        .iter()
        .flat_map(|b| b.lines())
        .flat_map(html_comment_spans)
        .filter_map(|span| fields(span, prefix))
        .any(|f| field(&f, "id") == Some(id))
}

/// The one notice that batching is paused, posted on the newest aborted
/// candidate.
#[must_use]
pub fn paused_comment(aborts: usize, until: &str) -> String {
    format!(
        "{PAUSED_PREFIX} until={until} -->\n\
         **Merge batching is paused until {until}**: the last {aborts} batch candidates were \
         aborted in a row (`champion.mergeBatch.maxConsecutiveAborts`). Ordinary per-PR merging \
         continues, and no PR is held by the pause.\n\n\
         ---\n\
         *Automated by loom-daemon merge-pr batch-publish (#17954)*"
    )
}

/// Whether the pause notice is already on the thread.
#[must_use]
pub fn pause_noticed(trusted: &[String]) -> bool {
    trusted
        .iter()
        .flat_map(|b| b.lines())
        .flat_map(html_comment_spans)
        .any(|span| fields(span, PAUSED_PREFIX).is_some())
}
