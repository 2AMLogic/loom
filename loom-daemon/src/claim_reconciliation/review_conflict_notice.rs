//! One notice per base conflict, however many hosts flag it (#17667).
//!
//! Every host runs the base-conflict pass on every workspace, so several
//! hosts find the same conflict within seconds, and each used to post its own
//! notice. Every copy is a changes-requested verdict that a reviewer then had
//! to reconcile by hand.
//!
//! - **Before posting**, the thread is read. A notice already standing for
//!   this head is the notice ([`standing`]): only the labels are written. That
//!   also finishes a flag whose host stopped between its two writes. A notice
//!   whose labels have since been taken off is spent ([`spent_through`]), even
//!   when the thread shows nothing after it (a lagging read, or a clear whose
//!   comment failed).
//! - **After posting**, the thread is read again and every notice but the
//!   oldest is deleted ([`settle`]). This covers hosts that all looked before
//!   any had posted.
//!
//! No claim is taken, so a host that dies holds nothing: the PR is still in
//! the queue, and the next pass on any host flags it.
//!
//! # Why the last read is enough
//!
//! A read must be no older than the pre-post read (its conflict boundary is
//! that one or a later one) and show this host's post when its id is known
//! ([`surplus`]). Otherwise a lagging read could mistake a notice from an
//! earlier conflict at the same head for the one to keep. Within the confirmed conflict, hosts keep the
//! oldest notice and delete only duplicates visible in the thread.

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use super::super::gh_call;
use super::super::merge_sequence::landing::{comment_api, fetch_thread_as, ThreadComment};
use super::{conflict_comment, ConflictComment, CHANGES_REQUESTED, MERGE_CONFLICT};
use crate::forge_identity::FleetLogins;

/// How often [`settle`] reads the thread before it gives up.
const SETTLE_READS: u32 = 4;

/// The pause before each re-read.
const SETTLE_PAUSE: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 2_000 });

/// The PR's trusted comments, oldest first. `None` when they could not be
/// read, which is never "no notice".
pub(super) fn read(gh_bin: &Path, root: &Path, number: u32) -> Option<Vec<ThreadComment>> {
    fetch_thread_as("review_conflict.notices", gh_bin, root, number)
}

pub(super) struct Standing<'a> {
    /// The state change preceding these notices, if one has been recorded.
    pub(super) boundary: Option<&'a ThreadComment>,
    pub(super) notices: Vec<&'a ThreadComment>,
}

/// The notices for the conflict that stands at `head_sha` now, oldest first.
/// A `cleared` marker, a later verdict or a notice for another head ends the
/// conflict that the notices before it describe, so a conflict that comes back
/// at the same head has no standing notice and gets a new one.
pub(super) fn standing<'a>(thread: &'a [ThreadComment], head_sha: &str) -> Standing<'a> {
    let mut notices = Vec::new();
    let mut boundary = None;
    for comment in thread.iter().rev() {
        match conflict_comment(&comment.body) {
            Some(ConflictComment::Flagged(Some(head))) if head == head_sha => {
                notices.push(comment);
            }
            Some(_) => {
                boundary = Some(comment);
                break;
            }
            None => {}
        }
    }
    notices.reverse();
    Standing { boundary, notices }
}

/// The newest of `notices` after which `timeline` shows a flag label taken
/// off: the conflict it, and every notice before it, described has ended.
/// `None` when the timeline does not show every notice, so cannot tell.
fn newest_spent(timeline: &[Value], notices: &[&ThreadComment]) -> Option<Option<u64>> {
    let is = |v: &Value, event: &str| v.get("event").and_then(Value::as_str) == Some(event);
    let mut spent = None;
    for notice in notices {
        let id = notice.id?;
        let at = timeline
            .iter()
            .position(|v| is(v, "commented") && v.get("id").and_then(Value::as_u64) == Some(id))?;
        let unlabelled = timeline[at..].iter().any(|v| {
            is(v, "unlabeled")
                && v.pointer("/label/name")
                    .and_then(Value::as_str)
                    .is_some_and(|l| l == CHANGES_REQUESTED || l == MERGE_CONFLICT)
        });
        if unlabelled {
            spent = spent.max(Some(id));
        }
    }
    Some(spent)
}

/// [`newest_spent`] on the PR's timeline as it is now. `None` when it could
/// not be read.
pub(super) fn spent_through(
    gh_bin: &Path,
    root: &Path,
    number: u32,
    notices: &[&ThreadComment],
) -> Option<Option<u64>> {
    let path = format!("repos/{{owner}}/{{repo}}/issues/{number}/timeline?per_page=100");
    let stdout =
        gh_call::ok_stdout(gh_call::read("review_conflict.label_timeline", gh_bin, root).args([
            "api",
            &path,
            "--paginate",
        ]))?;
    newest_spent(&crate::comment_trust::parse_listing(&stdout)?, notices)
}

/// The id of the comment `gh pr comment` just posted, from the URL it prints.
pub(super) fn posted_id(stdout: &[u8]) -> Option<u64> {
    let stdout = String::from_utf8_lossy(stdout);
    let (_, id) = stdout.trim().rsplit_once("#issuecomment-")?;
    id.parse().ok()
}

/// The notices to delete so that only the oldest standing one is left, given
/// that this host posted `own` (`None`: posted, but `gh` printed no id).
/// Another host's copy is deleted only when `fleet` knows its author.
///
/// `None` if the read is older than the post or than the pre-post read.
fn surplus(
    thread: &[ThreadComment],
    head_sha: &str,
    before_post: Option<&ThreadComment>,
    own: Option<u64>,
    fleet: impl Fn(&str) -> bool,
) -> Option<Vec<u64>> {
    let Standing { boundary, notices } = standing(thread, head_sha);
    if before_post.is_some_and(|c| c.id.is_none())
        || boundary.map(|c| c.id) < before_post.map(|c| c.id)
        || own.is_some_and(|id| !notices.iter().any(|c| c.id == Some(id)))
    {
        return None;
    }
    let keep = notices.iter().filter_map(|c| c.id).min()?;
    let mut delete: Vec<u64> = notices
        .iter()
        .filter(|c| {
            own.is_some_and(|id| c.id == Some(id)) || c.author.as_deref().is_some_and(&fleet)
        })
        .filter_map(|c| c.id)
        .filter(|id| *id != keep)
        .collect();
    delete.sort_unstable();
    delete.dedup();
    Some(delete)
}

/// This host just posted a notice for `head_sha`: leave one on the thread.
/// See the module docs. Best effort: the conflict is already flagged, so a
/// failure here costs a duplicate, never the flag.
pub(super) fn settle(
    gh_bin: &Path,
    root: &Path,
    number: u32,
    head_sha: &str,
    before_post: Option<&ThreadComment>,
    own: Option<u64>,
) {
    let fleet = FleetLogins::for_root(root);
    for attempt in 0..SETTLE_READS {
        if attempt > 0 {
            std::thread::sleep(SETTLE_PAUSE);
        }
        let Some(delete) = read(gh_bin, root, number).and_then(|mut thread| {
            let notices = standing(&thread, head_sha).notices;
            if notices.len() > 1 {
                // A spent notice is history, never the one to keep.
                let spent = spent_through(gh_bin, root, number, &notices)?;
                thread.retain(|c| {
                    c.id > spent
                        || !matches!(conflict_comment(&c.body), Some(ConflictComment::Flagged(_)))
                });
            }
            surplus(&thread, head_sha, before_post, own, |login| fleet.contains(login))
        }) else {
            continue;
        };
        let failed = delete
            .iter()
            .filter(|id| !delete_notice(gh_bin, root, number, **id))
            .count();
        if failed == 0 {
            return;
        }
    }
    log::warn!(
        "claim_reconciliation: PR #{number} in {}: could not confirm that its base-conflict \
         notice at {head_sha} is the only one; a duplicate may remain (#17667)",
        root.display()
    );
}

/// Delete notice `id`. A notice another host deleted first is gone, which is
/// all that was asked.
fn delete_notice(gh_bin: &Path, root: &Path, number: u32, id: u64) -> bool {
    match comment_api(gh_bin, root, "review_conflict.notice_delete", id, &["DELETE"]) {
        Ok(()) => {
            log::info!(
                "claim_reconciliation: PR #{number} in {}: deleted duplicate base-conflict \
                 notice {id} (#17667)",
                root.display()
            );
            true
        }
        Err(e) if crate::forge_listing::is_404_error(&e.to_string()) => true,
        Err(e) => {
            log::warn!("claim_reconciliation: PR #{number} in {}: {e}", root.display());
            false
        }
    }
}

#[cfg(test)]
#[path = "review_conflict_notice_tests.rs"]
mod tests;
