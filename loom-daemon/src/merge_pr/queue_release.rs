//! #18107: recording an operator's `--release-hold` on a merge-queue
//! repository.
//!
//! The deferred release writes (#14101) wait for the required-context gate.
//! On a merge-queue repository that gate cannot pass before the release:
//! `loom/merge-authorization` is posted only by the queue handoff, and the
//! handoff's protected-file gate asks for the release first. So when that one
//! unreported context is all the gate waits for, and the queue is proven, the
//! release is recorded and the merge is left to Champion. Nothing here merges,
//! enqueues or posts a status.
//!
//! Every other state keeps the hold: an unread queue proves nothing.

use crate::forge_merge_queue::authz::REQUIRED_CHECK_CONTEXT;
use crate::forge_merge_queue::mode::MergeMode;
use crate::merge_pr::checks_failure::required::{
    self, context_state, Bypassed, Named, State, Status, Verdict,
};
use crate::merge_pr::kept_set::Pull;
use crate::merge_pr::merge_precondition::Host;
use crate::merge_pr::stale_checks::CheckRun;

/// The PR comparison the operator accepted and the head checked for merge.
pub struct At<'a> {
    pub repo: &'a str,
    pub pr: &'a str,
    pub base_ref: &'a str,
    pub base_sha: &'a str,
    /// The head `merge-pr release-hold` accepted, which the audit names.
    pub release_head: &'a str,
    /// The head the required-context gate read.
    pub checked_head: &'a str,
}

/// What to do with a release the required-context gate holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Not the queue shape: the ordinary hold, and its ordinary advice.
    NotApplicable,
    /// A queue repository, but the release may not be recorded; why not.
    Keep(String),
    /// Record the release and leave the merge to Champion.
    Record,
}

/// Decide for the contexts a `Hold` verdict waits on.
#[must_use]
pub fn decide(
    host: &dyn Host,
    at: &At<'_>,
    waiting: &Named,
    bypassed: &Bypassed,
    runs: &[CheckRun],
    statuses: &[Status],
) -> Decision {
    let unreported = waiting.iter().any(|(c, _)| c == REQUIRED_CHECK_CONTEXT)
        && context_state(REQUIRED_CHECK_CONTEXT, runs, statuses) == State::Missing;
    if !unreported {
        return Decision::NotApplicable;
    }
    match host.merge_mode() {
        Ok(MergeMode::Direct) => return Decision::NotApplicable,
        Ok(MergeMode::Queue) => {}
        Err(why) => return Decision::Keep(why),
    }
    let others: Named = waiting
        .iter()
        .filter(|(c, _)| c != REQUIRED_CHECK_CONTEXT)
        .cloned()
        .collect();
    if !others.is_empty() {
        return Decision::Keep(format!(
            "other required context(s) are not green on head {} either: {}",
            at.checked_head,
            required::list(&others)
        ));
    }
    if !bypassed.is_empty() {
        return Decision::Keep(
            "a required-context override is in use, and a queue release takes none".to_string(),
        );
    }
    let queue_required = match host.queue_required_checks(at.repo, at.base_ref) {
        Err(why) => {
            return Decision::Keep(format!(
                "no merge queue could be proven on `{}`: {why}",
                at.base_ref
            ))
        }
        Ok(required) if !required.iter().any(|c| c == REQUIRED_CHECK_CONTEXT) => {
            return Decision::Keep(format!(
                "the merge-queue rules on `{}` do not require `{REQUIRED_CHECK_CONTEXT}`",
                at.base_ref
            ))
        }
        Ok(required) => required,
    };
    // The queue preflight reads the rules again. A newly required context
    // must also be green in the evidence for this head, without overrides.
    match required::assess(&queue_required, runs, statuses, &[], &[]) {
        Verdict::Hold { waiting, .. } if waiting.len() == 1 => {}
        Verdict::Hold { waiting, .. } | Verdict::Refuse { red: waiting, .. } => {
            return Decision::Keep(format!(
                "the queue checks on head {} are still outstanding: {}",
                at.checked_head,
                required::list(&waiting)
            ))
        }
        _ => return Decision::Keep("the queue checks no longer match the hold".into()),
    }
    // Use the same comparison as the kept-set gate. A retarget or an
    // advancing base can change the diff while the head stays put.
    let live = host.get_pr_nocache(at.repo, at.pr);
    let Some(pull) = serde_json::from_str(&live)
        .ok()
        .as_ref()
        .and_then(Pull::from_rest)
    else {
        return Decision::Keep("the PR head and base could not be re-read".into());
    };
    if pull.base_ref != at.base_ref || pull.base_sha != at.base_sha {
        return Decision::Keep("the PR base changed while the release was being checked".into());
    }
    if let Some(moved) = [at.checked_head, pull.head.as_str()]
        .into_iter()
        .find(|h| *h != at.release_head)
    {
        return Decision::Keep(format!(
            "the head moved from {} to {moved} while the release was being checked",
            at.release_head
        ));
    }
    Decision::Record
}

/// [`decide`] from the live required-context gate, for the shell path that
/// runs the gate and the writes itself (`merge-pr queue-release`).
#[must_use]
pub fn decide_live(
    host: &dyn Host,
    at: &At<'_>,
    allow_red: &[String],
    allow_missing: &[String],
) -> Decision {
    let (required, runs, statuses) =
        match host.required_checks(at.repo, at.base_ref, at.checked_head) {
            Ok(gate) => gate,
            Err(why) => {
                return Decision::Keep(format!("the required contexts could not be read: {why}"))
            }
        };
    match required::assess(&required, &runs, &statuses, allow_red, allow_missing) {
        Verdict::Hold { waiting, bypassed } => {
            decide(host, at, &waiting, &bypassed, &runs, &statuses)
        }
        _ => Decision::NotApplicable,
    }
}

/// What the operator reads after a recorded release: who acts next.
#[must_use]
pub fn recorded_message(pr: &str) -> String {
    format!(
        "Merge held: PR #{pr} is on a merge-queue repository, where `{REQUIRED_CHECK_CONTEXT}` is \
posted only by the queue handoff, so merge-pr.sh does not merge it. The release is recorded. Next: \
Champion hands PR #{pr} to the merge queue on its next pass once the other merge criteria pass; do \
not re-run --release-hold. Exiting 5: not merged by this run."
    )
}

/// What the operator reads when the release was not recorded.
#[must_use]
pub fn kept_message(pr: &str, why: &str) -> String {
    format!(
        "Merge held: --release-hold did NOT record a release of PR #{pr} for the merge queue: \
{why}. The hold stands (loom:blocked left in place, no audit comment). Fix that, then re-run \
`merge-pr.sh {pr} --release-hold`; `{REQUIRED_CHECK_CONTEXT}` may stay unreported. Exiting 5: not \
merged."
    )
}

#[cfg(test)]
mod tests;
