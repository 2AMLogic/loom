//! Recovery for a required-check refusal on a strict base (#17231).
//! GitHub answers the pinned update asynchronously. Poll only after acceptance.

use super::merge_exec::{
    head_moved, json_head_sha, response_snippet, Host, Inputs, Outcome, UpdateBranchError,
};
use super::sequence::is_full_sha;
use serde_json::Value;

const REREADS: usize = 5;
const REREAD_DELAY_SECS: u64 = 2;

pub(super) fn recover(inputs: &Inputs, host: &dyn Host, pr: &Value, response: &[u8]) -> Outcome {
    let number = &inputs.pr_number;
    let gated_head = &inputs.precondition_sha;
    if !is_full_sha(gated_head) {
        return Outcome::Failed {
            message: format!("PR #{number}: a pinned head SHA is required to update the branch.")
                .into_bytes(),
        };
    }
    let Some(head_repo) = pr
        .pointer("/head/repo/full_name")
        .and_then(Value::as_str)
        .filter(|name| crate::forge_slug::valid_slug(name))
    else {
        return Outcome::Failed {
            message: format!(
                "PR #{number}: cannot establish which repository owns the head branch."
            )
            .into_bytes(),
        };
    };
    // Use the same snapshot that reported BEHIND. GitHub checks the pin again
    // at the write, covering a push between this read and the update.
    let Some(sha) = pr
        .pointer("/head/sha")
        .and_then(Value::as_str)
        .filter(|s| is_full_sha(s))
    else {
        return Outcome::Failed {
            message: format!(
                "PR #{number}: cannot verify the current head SHA before updating the branch."
            )
            .into_bytes(),
        };
    };
    if sha != gated_head {
        return head_moved(inputs, sha.to_owned(), response);
    }
    let read_head = || json_head_sha(&host.get_pr_nocache(&inputs.repo, number));
    match host.update_branch(&inputs.repo, number, head_repo, gated_head) {
        Ok(()) => {}
        Err(UpdateBranchError::MissingPinnedHelper) => {
            return Outcome::HeldRequiredCheck {
                warning: format!(
                    "Merge held: PR #{number} is behind its strict base. Resync the workspace's \
                     installed Loom files to enable SHA-pinned branch updates."
                )
                .into_bytes(),
            };
        }
        Err(UpdateBranchError::Failed(diagnostic)) => {
            let current = read_head();
            if is_full_sha(&current) && current != *gated_head {
                return head_moved(inputs, current, &diagnostic);
            }
            let mut message = format!(
                "Merge blocked: PR #{number} is behind its base branch and the branch update was refused: "
            ).into_bytes();
            message.extend(diagnostic);
            message.extend_from_slice(
                format!(" Check the head and update the branch by hand (`gh pr update-branch {number}`) before retrying.")
                    .as_bytes(),
            );
            return Outcome::Failed { message };
        }
    }

    let mut new_head = None;
    for attempt in 0..REREADS {
        if attempt > 0 {
            host.sleep_secs(REREAD_DELAY_SECS);
        }
        let current = read_head();
        if is_full_sha(&current) && current != *gated_head {
            new_head = Some(current);
            break;
        }
    }
    Outcome::StrictBaseUpdated {
        warning: updated_warning(number, response, gated_head, new_head.as_deref()),
    }
}

/// The hold warning after an accepted update: what `merge-pr.sh` prints
/// before exiting 5.
#[must_use]
fn updated_warning(pr: &str, response: &[u8], gated_head: &str, new_head: Option<&str>) -> Vec<u8> {
    let mut out = format!(
        "Merge held: PR #{pr} is behind its base branch, which requires branches to be up to date \
         (strict required status checks, #17231): the forge refused the merge with: "
    )
    .into_bytes();
    out.extend(response_snippet(response).unwrap_or_default());
    out.extend_from_slice(b" ");
    match new_head {
        Some(new_head) => out.extend_from_slice(
            format!(
                "Branch updated from base once: head {gated_head} -> {new_head}. Nothing was merged; \
                 re-attempt once the new head's required checks report."
            )
            .as_bytes(),
        ),
        None => out.extend_from_slice(
            format!(
                "Branch update accepted (the forge merges the base branch asynchronously): the new head \
                 was not observed after {REREADS} reads. \
                 Nothing was merged; re-attempt once the new head's required checks report."
            )
            .as_bytes(),
        ),
    }
    out
}
