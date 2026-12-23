//! One notice per base conflict, however many hosts flag it (#17667).
//!
//! Every host runs the base-conflict pass on every workspace, so several
//! hosts find the same conflict within seconds, and each used to post its own
//! notice. Every copy is a changes-requested verdict that a reviewer then had
//! to reconcile by hand.
//!
//! - **Before posting**, the thread is read. A notice already standing for
//!   this head is the notice ([`standing`]): only the labels are written. That
//!   also finishes a flag whose host stopped between its two writes.
//! - **After posting**, the thread is read again and every notice but the
//!   oldest is deleted ([`settle`]). This covers hosts that all looked before
//!   any had posted.
//!
//! No claim is taken, so a host that dies holds nothing: the PR is still in
//! the queue, and the next pass on any host flags it.
//!
//! # Why the last read is enough
//!
//! A read decides only once it shows this host's own notice or an older one
//! ([`surplus`]); until then it is a replica that lags the post, and is
//! repeated. Of any two notices, the host whose post landed second therefore
//! reads a thread holding both, and deletes the newer. The oldest is never
//! deleted, because no host reads one older than it.

use std::path::Path;
use std::time::Duration;

use super::super::merge_sequence::landing::{comment_api, fetch_thread_as, ThreadComment};
use super::super::VERDICT_MARKER_PREFIX;
use super::{carries_state_marker, BASE_CONFLICT_MARKER};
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

/// Is `comment` a notice this pass wrote for `head_sha`? It must open with the
/// marker: a comment that quotes a notice is not one (and is never deleted).
fn is_notice_for(comment: &ThreadComment, head_sha: &str) -> bool {
    let body = comment.body.trim_start();
    body.starts_with(BASE_CONFLICT_MARKER)
        && body.contains(&format!("{VERDICT_MARKER_PREFIX}{head_sha} "))
}

/// The notices for the conflict that stands at `head_sha` now, oldest first.
/// A `cleared` marker, a later verdict or a notice for another head ends the
/// conflict that the notices before it describe, so a conflict that comes back
/// at the same head has no standing notice and gets a new one.
pub(super) fn standing<'a>(thread: &'a [ThreadComment], head_sha: &str) -> Vec<&'a ThreadComment> {
    let mut notices: Vec<_> = thread
        .iter()
        .rev()
        .filter(|c| carries_state_marker(&c.body))
        .take_while(|c| is_notice_for(c, head_sha))
        .collect();
    notices.reverse();
    notices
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
/// `None` when `thread` shows neither `own` nor an older notice: it was read
/// before this host's post reached it, so it may be missing others too.
fn surplus(
    thread: &[ThreadComment],
    head_sha: &str,
    own: Option<u64>,
    fleet: impl Fn(&str) -> bool,
) -> Option<Vec<u64>> {
    let notices = standing(thread, head_sha);
    let oldest = notices.iter().filter_map(|c| c.id).min();
    let keep = match (oldest, own) {
        (Some(oldest), Some(own)) if oldest > own => return None,
        (None, Some(_)) => return None,
        (None, None) => return Some(Vec::new()),
        (Some(oldest), _) => oldest,
    };
    let mut delete: Vec<u64> = notices
        .iter()
        .filter(|c| c.author.as_deref().is_some_and(&fleet))
        .filter_map(|c| c.id)
        .chain(own)
        .filter(|id| *id != keep)
        .collect();
    delete.sort_unstable();
    delete.dedup();
    Some(delete)
}

/// This host just posted a notice for `head_sha`: leave one on the thread.
/// See the module docs. Best effort: the conflict is already flagged, so a
/// failure here costs a duplicate, never the flag.
pub(super) fn settle(gh_bin: &Path, root: &Path, number: u32, head_sha: &str, own: Option<u64>) {
    let fleet = FleetLogins::for_root(root);
    for attempt in 0..SETTLE_READS {
        if attempt > 0 {
            std::thread::sleep(SETTLE_PAUSE);
        }
        let Some(delete) = read(gh_bin, root, number)
            .and_then(|thread| surplus(&thread, head_sha, own, |login| fleet.contains(login)))
        else {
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
