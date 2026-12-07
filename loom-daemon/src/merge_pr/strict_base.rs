//! The strict-base recovery of the merge-retry ladder (#17231): what the
//! loop does when the forge refuses a merge because the PR's head is BEHIND a
//! base branch whose rules require branches to be up to date.
//!
//! # The stall it closes
//!
//! On a strict base GitHub refuses the merge with the required-check wording
//! ("4 of 4 required status checks are expected.") even when every required
//! check is green on the head, because the checks were not reported against
//! an up-to-date tree. That wording matched `merge-pr.sh`'s required-check
//! hold (exit 5), so Champion re-queued, the next pass was refused the same
//! way, and nothing ever updated the branch: on 2026-11-15 every BEHIND PR on
//! the 56 strict 2AMLogic chip repos stalled that way until strict was
//! rolled back (2AMLogic/2am#7309, 2AMLogic/sky130-gcedram#341).
//!
//! # The recovery, and what it refuses to guess
//!
//! [`super::response::classify_with_state`] selects
//! [`super::response::MergeResponseKind::StrictBaseStale`] only when the
//! refusal text AND the PR's live `mergeable_state: "behind"` agree — the
//! state GitHub reports only under a strict base. [`recover`] then asks the
//! forge to merge the base into the head ONCE, pinned to the head the merge
//! was gated on, and re-reads the head a bounded number of times (the forge
//! answers 202 and performs the merge asynchronously). The caller exits 5 so
//! the new head's CI runs; the approval carries across that clean automatic
//! merge (`verdict_equivalence::clean_merge`, #9416).
//!
//! It never loops and never widens: one update per process, no update when
//! the state is anything but `behind`, and a refused update is
//! [`Recovery::UpdateFailed`], which the callers turn into a loud exit 1
//! rather than another silent re-queue.
//!
//! Both executors of the ladder call it: `merge-pr merge-exec` in-process,
//! and `merge-pr strict-base`, the shell fallback loop's reach to the same
//! arm for a daemon without `merge-exec`.

use super::merge_exec::{json_head_sha, response_snippet, Host};

/// How many times the head is re-read after an accepted update before the
/// caller gives up waiting for the new SHA (the first read is immediate).
pub const REREADS: usize = 5;

/// Seconds between two re-reads of the head.
pub const REREAD_DELAY_SECS: u64 = 2;

/// The forge accepted the update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Updated {
    /// The head the merge was gated on, and the update was pinned to.
    pub gated_head: String,
    /// The head a re-read observed instead of `gated_head`; `None` when every
    /// re-read still returned `gated_head` (the forge's merge was still
    /// pending), in which case the next pass reads the new head.
    pub new_head: Option<String>,
}

/// What one [`recover`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovery {
    /// `update-branch` was accepted.
    Updated(Updated),
    /// `update-branch` was refused; carries the helper's own output verbatim.
    /// Nothing was merged and the head did not move.
    UpdateFailed { diagnostic: Vec<u8> },
}

/// Ask the forge to update the PR branch once, then re-read the head.
#[must_use]
pub fn recover(host: &dyn Host, repo: &str, pr: &str, gated_head: &str) -> Recovery {
    if let Err(diagnostic) = host.update_branch(repo, pr, gated_head) {
        return Recovery::UpdateFailed { diagnostic };
    }
    let mut new_head = None;
    for attempt in 0..REREADS {
        if attempt > 0 {
            host.sleep_secs(REREAD_DELAY_SECS);
        }
        let sha = json_head_sha(&host.get_pr_nocache(repo, pr));
        if !sha.is_empty() && sha != gated_head {
            new_head = Some(sha);
            break;
        }
    }
    Recovery::Updated(Updated {
        gated_head: gated_head.to_string(),
        new_head,
    })
}

/// The forge's refusal quoted up to 300 characters, or nothing when the cut
/// fails: a snippet that cannot be cut is omitted, never the message.
fn quoted(response: &[u8]) -> Vec<u8> {
    response_snippet(response).unwrap_or_default()
}

/// The hold warning after an accepted update: what `merge-pr.sh` prints
/// before exiting 5.
#[must_use]
pub fn updated_warning(pr: &str, response: &[u8], updated: &Updated) -> Vec<u8> {
    let mut out = format!(
        "Merge held: PR #{pr} is behind its base branch, which requires branches to be up to date \
         (strict required status checks, #17231): the forge refused the merge with: "
    )
    .into_bytes();
    out.extend(quoted(response));
    out.extend_from_slice(b" ");
    match &updated.new_head {
        Some(new_head) => out.extend_from_slice(
            format!(
                "Branch updated from base once: head {} -> {new_head}. Nothing was merged; \
                 re-attempt once the new head's required checks report.",
                updated.gated_head
            )
            .as_bytes(),
        ),
        None => out.extend_from_slice(
            format!(
                "Branch update accepted (the forge merges the base branch asynchronously): the head \
                 still read {} after {REREADS} re-reads, so the next pass reads the new head. \
                 Nothing was merged; re-attempt once the new head's required checks report.",
                updated.gated_head
            )
            .as_bytes(),
        ),
    }
    out
}

/// The refusal after the forge would not update the branch: what
/// `merge-pr.sh` exits 1 with, so the stall reaches a human instead of
/// re-queueing forever.
#[must_use]
pub fn update_failed_message(pr: &str, response: &[u8], diagnostic: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "Merge blocked: PR #{pr} is behind its base branch, which requires branches to be up to date \
         (strict required status checks, #17231), and the branch update was refused: "
    )
    .into_bytes();
    out.extend_from_slice(diagnostic);
    out.extend_from_slice(b" The forge had refused the merge with: ");
    out.extend(quoted(response));
    out.extend_from_slice(
        format!(
            " Nothing was merged and the head did not move. Update the branch by hand \
             (`gh \
             pr update-branch {pr}`), or make the base's required-checks rule non-strict, \
             then re-run: a BEHIND head cannot merge on this base until it is up to date."
        )
        .as_bytes(),
    );
    out
}

#[cfg(test)]
mod tests;
