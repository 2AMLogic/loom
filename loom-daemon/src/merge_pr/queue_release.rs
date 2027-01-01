//! #18107: recording an operator's `--release-hold` on a merge-queue
//! repository.
//!
//! The deferred release writes (#14101) wait for the required-context gate.
//! On a merge-queue repository that gate cannot pass before the release:
//! `loom/merge-authorization` is posted only by the queue handoff, and the
//! handoff's protected-file gate asks for the release first. Champion handles
//! the merge both when all checks are green and when only authorization is
//! unreported. The attended command records the release for that handoff.
//!
//! Every other state keeps the hold: an unread queue proves nothing.

use crate::champion_hold;
use crate::forge_merge_queue::authz::REQUIRED_CHECK_CONTEXT;
use crate::forge_merge_queue::mode::MergeMode;
use crate::merge_group_ci::eligibility::Source;
use crate::merge_pr::checks_failure::required::{
    self, app_check_state, context_state, State, Verdict,
};
use crate::merge_pr::kept_set::{independent_park, Pull};
use crate::merge_pr::merge_precondition::Host;
use crate::park_record;

/// Requirements from the queue rulesets and classic branch protection.
pub struct QueueChecks {
    pub rules: Vec<(String, Source)>,
    pub classic: Vec<(String, Source)>,
}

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
    /// Direct mode uses the ordinary attended merge path.
    NotApplicable,
    /// A queue repository, but the release may not be recorded; why not.
    Keep(String),
    /// The required-check gate refused the release (exit 1).
    Blocked(String),
    /// Record the release and leave the merge to Champion.
    Record,
}

/// Decide the attended release before either entry path can attempt a direct merge.
/// Direct-mode callers continue through their ordinary required-check gate.
#[must_use]
pub fn decide_live(
    host: &dyn Host,
    at: &At<'_>,
    allow_red: &[String],
    allow_missing: &[String],
) -> Decision {
    match host.merge_mode() {
        Ok(MergeMode::Direct) => return Decision::NotApplicable,
        Ok(MergeMode::Queue) => {}
        Err(why) => return Decision::Keep(why),
    }
    if !allow_red.is_empty() || !allow_missing.is_empty() {
        return Decision::Keep(
            "a required-context override was requested, and a queue release takes none".into(),
        );
    }
    let (required, runs, statuses) =
        match host.required_checks(at.repo, at.base_ref, at.checked_head) {
            Ok(inputs) => inputs,
            Err(why) => {
                return Decision::Blocked(format!(
                    "Merge blocked: required contexts could not be read: {why}"
                ))
            }
        };
    for note in required::status_disagreements(at.pr, at.checked_head, &required, &runs) {
        host.note(&note);
    }
    let auth = REQUIRED_CHECK_CONTEXT;
    if !required.iter().any(|name| name == auth) {
        return Decision::Keep(format!(
            "the required-context gate did not report a rule for `{auth}`"
        ));
    }
    let auth_state = context_state(auth, &runs, &statuses);
    match required::assess(&required, &runs, &statuses, &[], &[]) {
        Verdict::Clean => {}
        Verdict::Hold { waiting, .. }
            if waiting.len() == 1 && waiting[0].0 == auth && auth_state == State::Missing => {}
        Verdict::Hold { waiting, .. } => {
            return Decision::Keep(format!(
                "required checks are not green on head {}: {}",
                at.checked_head,
                required::list(&waiting)
            ))
        }
        Verdict::Refuse { red, .. } => {
            return Decision::Blocked(required::refusal(at.pr, at.checked_head, &red))
        }
        Verdict::Bypassed(_) => unreachable!("queue release takes no overrides"),
    }
    let sources = match host.queue_required_checks(at.repo, at.base_ref) {
        Ok(sources) => sources,
        Err(why) => {
            return Decision::Keep(format!(
                "no merge queue could be proven on `{}`: {why}",
                at.base_ref
            ))
        }
    };
    if !sources.rules.iter().any(|(name, _)| name == auth) {
        return Decision::Keep(format!(
            "the merge-queue rules on `{}` do not require `{auth}`",
            at.base_ref
        ));
    }
    // Rules may have changed since the first read. Check each rule entry,
    // including multiple Apps bound to the same context. A combined commit
    // status does not attest a GitHub App ID.
    for (name, source) in sources.rules.iter().chain(&sources.classic) {
        let (state, publisher) = match source {
            Source::Unresolved(_) => {
                return Decision::Keep(format!(
                    "the required publisher of `{name}` could not be established"
                ))
            }
            _ if name == auth && auth_state == State::Missing => continue,
            Source::Any => (context_state(name, &runs, &statuses), String::new()),
            Source::App(app) => {
                let state = app_check_state(name, *app, &runs);
                if state == State::Missing && statuses.iter().any(|s| s.context == *name) {
                    return Decision::Keep(format!(
                        "the publisher of the commit status for `{name}` could not be verified. \
                         The rule requires a green check run from GitHub App {app}"
                    ));
                }
                (state, format!(" from GitHub App {app}"))
            }
        };
        if state != State::Green {
            return Decision::Keep(format!(
                "required check `{name}`{publisher} is not green on head {}",
                at.checked_head
            ));
        }
    }
    // Use the same comparison as the kept-set gate. A retarget or an
    // advancing base can change the diff while the head stays put.
    let read_pull = || {
        let live = host.get_pr_nocache(at.repo, at.pr);
        let value = serde_json::from_str::<serde_json::Value>(&live).ok()?;
        let body = value.get("body")?;
        if !body.is_null() && !body.is_string() {
            return None;
        }
        let count = value
            .get("comments")
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        let pull = Pull::from_rest(&value)?;
        (pull.number == at.pr.parse::<u64>().ok()?).then_some((pull, count))
    };
    let Some((pull, count)) = read_pull() else {
        return Decision::Keep("the PR head, base, labels and body could not be re-read".into());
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
    if !super::labels::hold_shape(&pull.labels.join("\n")) {
        return Decision::Keep("the PR labels no longer show an approved Champion hold".into());
    }
    // The label is shared. A human can park the PR while the checks run,
    // without changing the head or any label.
    let records = park_record::parse(&pull.body);
    let has_hold = records.iter().any(champion_hold::is_hold_record);
    // A named blocker has its own lifetime, even if it predates Champion.
    // For reason-only parks use Champion's timestamp/position ordering.
    let independent = records
        .iter()
        .filter(|r| !has_hold || r.blocker.is_some() || r.transient.is_some());
    let superseded = champion_hold::superseding_park(&pull.body);
    let released_at = if superseded {
        count.and_then(|n| host.blocked_release_at(at.repo, pull.number, n))
    } else {
        None
    };
    if (superseded && champion_hold::superseding_park_since(&pull.body, released_at))
        || independent_park(independent, &chrono::Utc::now().to_rfc3339(), &|b| {
            host.blocker_open(at.repo, b)
        })
    {
        return Decision::Keep("an independent park still holds the PR".into());
    }
    // Comment and dependency reads can outlive the comparison above. Never
    // apply their answers to a different head, base, label set or park history.
    if (superseded || records.iter().any(|r| r.blocker.is_some()))
        && read_pull() != Some((pull, count))
    {
        return Decision::Keep("the PR changed or became unreadable during park checks".into());
    }
    Decision::Record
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
{why}. No audit comment or label change was made. Fix that, then re-run \
`merge-pr.sh {pr} --release-hold`; `{REQUIRED_CHECK_CONTEXT}` may stay unreported. Exiting 5: not \
merged."
    )
}

#[cfg(test)]
mod tests;
