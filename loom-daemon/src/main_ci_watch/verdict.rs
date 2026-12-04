//! The CI verdict on a watched commit: pure, and required-only.
//!
//! A watch reverts a protected merge only on a **completed failing required
//! check**, and calls it green only when **every required context succeeded**
//! — the two halves of "revert on red, never on anything less" (#16710). A
//! failure of a non-required check is not this module's to act on, a
//! cancelled or not-yet-registered required check is not a verdict, and an
//! unknown required set concludes nothing at all.
//!
//! The rollup is folded by `forge_wait_checks` from the same check-runs and
//! commit-status reads every other CI decision in this crate reads, and the
//! decision itself is that module's [`verdict::decide`] under
//! `required_only`: the watch cannot disagree with the merge path about what
//! "failing", "pending" or "cancelled" means. What this module adds is the
//! strictness an automatic revert needs — the required set must be known, and
//! must be non-empty — and a verdict that keeps "not settled" apart from
//! "unreadable", so the tick can bound each on its own.

use crate::forge_wait_checks::verdict::{self, Decision, Rollup};
/// What the watch knows about the base branch's required contexts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Required {
    /// The lookup succeeded: these contexts gate the default branch.
    Known(Vec<String>),
    /// The lookup has not succeeded (yet). No verdict may be drawn: a
    /// failing check cannot be known to be required, and a green rollup may
    /// be missing a context that has not registered.
    Unknown,
}

/// What one read of a commit's CI means for the watch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiVerdict {
    /// Every required context is present and terminal-success.
    Green,
    /// These required contexts concluded failing.
    Red(Vec<String>),
    /// Not a verdict: a required check is still running, was cancelled
    /// without a replacement, or has not registered. The string says which.
    Unsettled(String),
    /// The base branch requires no status-check context: nothing on it can
    /// turn this watch red, and nothing can make it green either.
    NoRequired,
    /// The required set is unknown.
    Unknown(String),
}

/// The contexts that decide a verdict: the branch's required set minus the
/// merge-queue authorization context, which is an output of approval rather
/// than a check of the commit (the rule every verdict path shares, #12526).
#[must_use]
pub fn effective(required: &[String]) -> Vec<String> {
    verdict::without_authorization(required)
}

/// Decide a rollup against the required set.
#[must_use]
pub fn decide(rollup: &Rollup, required: &Required) -> CiVerdict {
    let Required::Known(all) = required else {
        return CiVerdict::Unknown("required-contexts-unknown".to_string());
    };
    let req = effective(all);
    if req.is_empty() {
        return CiVerdict::NoRequired;
    }
    if rollup.total == 0 {
        return CiVerdict::Unsettled(format!(
            "no check has registered yet (waiting on {})",
            names(&req)
        ));
    }
    match verdict::decide(rollup, Some(&req), true) {
        Decision::Green => CiVerdict::Green,
        Decision::Red(failed) => CiVerdict::Red(failed),
        Decision::Pending(waiting) => CiVerdict::Unsettled(describe(rollup, &waiting)),
    }
}

fn names(list: &[String]) -> String {
    if list.is_empty() {
        "nothing".to_string()
    } else {
        list.iter()
            .map(|n| format!("`{n}`"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// One line naming what holds the verdict back, by kind: still running,
/// cancelled without a replacement, or not registered on this commit.
fn describe(rollup: &Rollup, waiting: &[String]) -> String {
    let mut pending = Vec::new();
    let mut cancelled = Vec::new();
    let mut missing = Vec::new();
    for name in waiting {
        if !rollup.seen.contains(name) {
            missing.push(name.clone());
        } else if rollup.pending.contains(name) {
            pending.push(name.clone());
        } else {
            cancelled.push(name.clone());
        }
    }
    let mut parts = Vec::new();
    for (label, list) in [
        ("pending", &pending),
        ("cancelled", &cancelled),
        ("not registered", &missing),
    ] {
        if !list.is_empty() {
            parts.push(format!("{label}: {}", names(list)));
        }
    }
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::forge_wait_checks::verdict::{Failed, Rollup};

    const REQ: &str = "CI Result";

    fn rollup(rows: &[(&str, &str, Option<&str>)]) -> Rollup {
        // `(name, status, conclusion)`: the three fields a verdict reads.
        let mut r = Rollup::default();
        for (name, status, conclusion) in rows {
            r.total += 1;
            r.seen.insert((*name).to_string());
            let settled = *status == "completed";
            match conclusion {
                Some("cancelled") => {
                    if !settled {
                        r.pending.push((*name).to_string());
                    }
                    r.cancelled.push((*name).to_string());
                }
                Some(c) if matches!(*c, "failure" | "timed_out" | "startup_failure") => {
                    r.failing.push((*name).to_string());
                    r.failed_detail.push(Failed {
                        name: (*name).to_string(),
                        url: "-".to_string(),
                        run_id: "-".to_string(),
                    });
                }
                Some(_) => {}
                None if !settled => r.pending.push((*name).to_string()),
                None => {}
            }
        }
        r
    }

    fn known(req: &[&str]) -> Required {
        Required::Known(req.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn every_required_context_green_is_green() {
        let r = rollup(&[(REQ, "completed", Some("success"))]);
        assert_eq!(decide(&r, &known(&[REQ])), CiVerdict::Green);
    }

    #[test]
    fn a_failing_required_check_is_red_and_names_it() {
        let r = rollup(&[
            (REQ, "completed", Some("failure")),
            ("lint", "completed", Some("success")),
        ]);
        assert_eq!(decide(&r, &known(&[REQ])), CiVerdict::Red(vec![REQ.to_string()]));
    }

    #[test]
    fn a_failing_non_required_check_never_reverts() {
        let r = rollup(&[
            (REQ, "completed", Some("success")),
            ("lint", "completed", Some("failure")),
        ]);
        assert_eq!(decide(&r, &known(&[REQ])), CiVerdict::Green);
    }

    #[test]
    fn a_required_check_still_running_is_not_a_verdict() {
        let r = rollup(&[(REQ, "in_progress", None)]);
        assert_eq!(
            decide(&r, &known(&[REQ])),
            CiVerdict::Unsettled("pending: `CI Result`".to_string())
        );
    }

    #[test]
    fn a_required_check_cancelled_without_a_replacement_is_not_a_verdict() {
        let r = rollup(&[(REQ, "completed", Some("cancelled"))]);
        assert_eq!(
            decide(&r, &known(&[REQ])),
            CiVerdict::Unsettled("cancelled: `CI Result`".to_string()),
            "a cancellation is no verdict about the commit (#14571)"
        );
    }

    #[test]
    fn a_red_required_check_is_red_while_another_required_check_runs() {
        let r = rollup(&[
            ("CI Result", "completed", Some("failure")),
            ("lint", "queued", None),
        ]);
        assert_eq!(
            decide(&r, &known(&["CI Result", "lint"])),
            CiVerdict::Red(vec!["CI Result".to_string()]),
            "a concluded failure does not wait for its siblings"
        );
    }

    #[test]
    fn no_check_at_all_is_missing_not_green() {
        let r = Rollup::default();
        assert_eq!(
            decide(&r, &known(&[REQ])),
            CiVerdict::Unsettled(
                "no check has registered yet (waiting on `CI Result`)".to_string()
            )
        );
    }

    #[test]
    fn a_required_check_that_has_not_registered_is_missing() {
        // A fast informational check finished before Actions registered the
        // required one (#6169): not green.
        let r = rollup(&[
            (REQ, "completed", Some("success")),
            ("lint", "completed", Some("success")),
        ]);
        assert_eq!(
            decide(&r, &known(&[REQ, "lint", "slow"])),
            CiVerdict::Unsettled("not registered: `slow`".to_string())
        );
    }

    #[test]
    fn an_unknown_required_set_concludes_nothing() {
        let red = rollup(&[(REQ, "completed", Some("failure"))]);
        let green = rollup(&[(REQ, "completed", Some("success"))]);
        assert_eq!(
            decide(&red, &Required::Unknown),
            CiVerdict::Unknown("required-contexts-unknown".to_string()),
            "a failure cannot be known to be required"
        );
        assert_eq!(
            decide(&green, &Required::Unknown),
            CiVerdict::Unknown("required-contexts-unknown".to_string()),
            "a required context may not have registered yet"
        );
    }

    #[test]
    fn a_branch_that_requires_nothing_cannot_decide() {
        let r = rollup(&[("lint", "completed", Some("failure"))]);
        assert_eq!(decide(&r, &known(&[])), CiVerdict::NoRequired);
        // The authorization context alone is no required set (#12526).
        assert_eq!(decide(&r, &known(&["loom/merge-authorization"])), CiVerdict::NoRequired);
    }

    #[test]
    fn the_authorization_context_never_decides() {
        let mut r = rollup(&[(REQ, "completed", Some("success"))]);
        r.failing.push("loom/merge-authorization".to_string());
        r.seen.insert("loom/merge-authorization".to_string());
        r.total += 1;
        assert_eq!(decide(&r, &known(&[REQ, "loom/merge-authorization"])), CiVerdict::Green);
    }

    #[test]
    fn the_rollup_the_tick_tests_build_matches_the_shared_fold() {
        // The helper above hand-builds what `forge_wait_checks::verdict::fold`
        // derives, so pin the two against each other on one mixed payload.
        let runs = serde_json::json!({
            "total_count": 3,
            "check_runs": [
                {"name": "CI Result", "status": "completed", "conclusion": "success"},
                {"name": "lint", "status": "completed", "conclusion": "failure"},
                {"name": "slow", "status": "queued", "conclusion": null}
            ]
        });
        let folded = verdict::fold(&runs, &serde_json::json!({"statuses": []})).unwrap();
        assert_eq!(
            folded,
            rollup(&[
                ("CI Result", "completed", Some("success")),
                ("lint", "completed", Some("failure")),
                ("slow", "queued", None)
            ])
        );
        assert_eq!(
            folded.seen,
            BTreeSet::from([
                "CI Result".to_string(),
                "lint".to_string(),
                "slow".to_string()
            ])
        );
    }
}
