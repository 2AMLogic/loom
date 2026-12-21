//! #16802: what counts as a failed GLM-route Builder attempt, the streak, and
//! the ledger's Codex pin.

use super::*;
use crate::step_dispatch::outcome_ledger::{LedgerConfig, OutcomeLedger};
use crate::step_role::StepRole;

fn failed(reason: &str) -> StepOutcome {
    StepOutcome::new(OutcomeClass::Failed, reason)
}

fn refused(reason: &str) -> StepOutcome {
    StepOutcome::new(OutcomeClass::Refused, reason)
}

fn issue_inputs(body: &str, pr_head: Option<&str>) -> Inputs {
    Inputs {
        body: Some(body.to_string()),
        pr_head: pr_head.map(str::to_owned),
    }
}

fn glm_failure(
    outcome: &StepOutcome,
    inputs: &Inputs,
) -> (StepRole, Option<&'static str>, StepOutcome, Inputs) {
    (StepRole::Builder, Some(GLM_ROUTE), outcome.clone(), inputs.clone())
}

#[test]
fn only_a_failed_builder_attempt_on_the_glm_route_counts() {
    let anything = Inputs::default();
    let counted = [
        failed(PROVIDER_EXHAUSTED),
        refused(PROVIDER_EXHAUSTED),
        refused(RATE_LIMITED),
        failed("unclassified"),
        failed("exit_1"),
        failed("timeout"),
        failed("memory_ceiling"),
        failed("launch_rejected"),
    ];
    for outcome in counted {
        let (step, runtime, outcome, _inputs) = glm_failure(&outcome, &anything);
        assert!(
            counts(step, runtime, &outcome),
            "{outcome:?} is a failed GLM-route Builder attempt"
        );
    }
    let (step, _, _, _) = glm_failure(&failed("unclassified"), &anything);
    for outcome in [
        // The role doing its job: a no-op conclusion, a state refusal.
        StepOutcome::new(OutcomeClass::Noop, "no_changes_needed"),
        refused("reported_rate_limited"),
        refused("tracker"),
        StepOutcome::new(OutcomeClass::Verdict, "pr_opened"),
    ] {
        assert!(!counts(step, Some(GLM_ROUTE), &outcome), "{outcome:?}");
    }
    // Another route, another role, and a spawn-time refusal with no runtime.
    assert!(!counts(step, Some("claude"), &failed("unclassified")));
    assert!(!counts(step, Some("codex"), &failed("unclassified")));
    assert!(!counts(step, None, &failed("unclassified")));
    assert!(!counts(StepRole::Judge, Some(GLM_ROUTE), &failed("unclassified")));
    assert_eq!(THRESHOLD, 2);
    assert_eq!(ESCALATION_ROUTE, "codex");
    assert_ne!(ESCALATION_ROUTE, "claude");
}

/// The wait token is reserved for the pinned tap's own failure: an operator
/// pin's static launch keeps the refusal its runtime earned.
#[test]
fn only_the_pinned_taps_own_failure_is_a_codex_wait() {
    use crate::role_runner::{CredentialPool, PoolHold, RoleTickOutcome};
    use crate::runtime_admission::{RuntimeRejection, RuntimeSource};
    let rejected = |source| {
        RoleTickOutcome::RuntimeRejected(RuntimeRejection {
            role: "builder".into(),
            runtime: String::new(),
            source,
            unmet_capabilities: Vec::new(),
            reason: "codex -> unavailable".into(),
            exhausted_summary_line: None,
        })
    };
    assert!(is_codex_wait(&rejected(RuntimeSource::Preference)));
    for other in [
        RuntimeSource::RoleEnvironment,
        RuntimeSource::GlobalEnvironment,
        RuntimeSource::RoleConfig,
        RuntimeSource::DefaultConfig,
        RuntimeSource::BuiltIn,
    ] {
        let label = format!("{other:?}");
        assert!(!is_codex_wait(&rejected(other)), "{label}");
    }
    let exhausted = |pool| RoleTickOutcome::PoolExhausted {
        total: 0,
        next_clear_at: chrono::Utc::now(),
        pool,
        hold: PoolHold::Unprovisioned,
    };
    assert!(is_codex_wait(&exhausted(CredentialPool::CodexAccounts)));
    assert!(!is_codex_wait(&exhausted(CredentialPool::ClaudeTokens)));
    assert!(!is_codex_wait(&RoleTickOutcome::NoTokenPool));
    assert!(!is_codex_wait(&RoleTickOutcome::Success));
}

#[test]
fn the_streak_earns_the_pin_at_two_and_restarts_when_the_inputs_move() {
    let same = issue_inputs("body-a", None);
    let streak = Streak::default();
    assert!(!streak.earned(&same), "nothing failed yet");
    let one = streak.after_failure(&same);
    assert_eq!(one.failures, 1);
    assert!(!one.earned(&same), "one failure still draws GLM");
    let two = one.after_failure(&same);
    assert_eq!(two.failures, 2);
    assert!(two.earned(&same), "the second failure pins the next draw");
    assert_eq!(
        two.escalation(),
        Escalation {
            from: "opencode".to_string(),
            failures: 2
        }
    );
    let three = two.after_failure(&same);
    assert_eq!(three.failures, 3, "the streak keeps counting past the pin");

    // A new body between the two failures: the streak starts over at one.
    let moved = one.after_failure(&issue_inputs("body-b", None));
    assert_eq!(moved.failures, 1);
    assert!(!moved.earned(&issue_inputs("body-b", None)));
    // So does a new PR head, read on both failures.
    let with_pr = Streak::default().after_failure(&issue_inputs("body-a", Some("sha-1")));
    assert_eq!(
        with_pr
            .after_failure(&issue_inputs("body-a", Some("sha-2")))
            .failures,
        1,
        "a new head restarts the streak"
    );
    assert_eq!(
        with_pr
            .after_failure(&issue_inputs("body-a", Some("sha-1")))
            .failures,
        2,
        "the same head does not"
    );
    // A head first read at the second failure proves no change: one side is
    // unread (a PR that appeared, or a read that failed).
    assert_eq!(
        one.after_failure(&issue_inputs("body-a", Some("sha-1")))
            .failures,
        2
    );
    // A changed input after the threshold unpins the draw.
    assert!(!with_pr.earned(&issue_inputs("body-a", Some("sha-2"))));
    assert!(!two.earned(&issue_inputs("body-b", None)));
    assert!(two.earned(&same));
}

/// A verified absent PR is an input of its own: opening or closing one moves
/// the inputs, while an unreadable answer still proves nothing.
#[test]
fn a_verified_absent_pr_differs_from_an_opened_one() {
    let absent = issue_inputs("body-a", Some(NO_PR));
    let opened = issue_inputs("body-a", Some("sha-1"));
    assert!(absent.changed(&opened));
    assert!(opened.changed(&absent));
    assert!(!absent.changed(&issue_inputs("body-a", None)));
    let streak = Streak::default()
        .after_failure(&absent)
        .after_failure(&absent);
    assert_eq!(streak.failures, 2);
    assert!(!streak.earned(&opened), "an opened PR unpins the draw");
    assert_eq!(streak.after_failure(&opened).failures, 1, "no PR -> PR restarts");
}

/// A transient unread failure keeps what the streak already knew.
#[test]
fn an_unread_failure_keeps_the_recorded_inputs() {
    let known = issue_inputs("body-a", Some("sha-1"));
    let streak = Streak::default()
        .after_failure(&known)
        .after_failure(&Inputs::default());
    assert_eq!(streak.failures, 2);
    assert_eq!(streak.inputs, known);
    assert!(!streak.earned(&issue_inputs("body-b", Some("sha-1"))));
    assert!(!streak.earned(&issue_inputs("body-a", Some("sha-2"))));
}

#[test]
fn an_operator_pin_is_not_a_codex_wait() {
    use crate::role_runner::{CredentialPool, PoolHold, RoleTickOutcome};
    let exhausted = RoleTickOutcome::PoolExhausted {
        total: 0,
        next_clear_at: chrono::Utc::now(),
        pool: CredentialPool::CodexAccounts,
        hold: PoolHold::Unprovisioned,
    };
    assert!(is_codex_wait_unless_pinned(&exhausted, false));
    assert!(!is_codex_wait_unless_pinned(&exhausted, true));
}

#[test]
fn an_unread_input_proves_nothing() {
    let unread = Inputs::default();
    assert!(unread.is_empty());
    assert!(!unread.changed(&issue_inputs("body-a", Some("sha-1"))));
    assert!(!issue_inputs("body-a", Some("sha-1")).changed(&unread));
    assert!(!issue_inputs("body-a", None).changed(&issue_inputs("body-a", Some("sha-1"))));
    assert!(issue_inputs("body-a", None).changed(&issue_inputs("body-b", None)));
    assert!(issue_inputs("body-a", Some("sha-1")).changed(&issue_inputs("body-a", Some("sha-2"))));
    // A failure whose inputs could not be read still counts, and a draw whose
    // inputs cannot be read is still pinned: the streak is what is known.
    let streak = Streak::default()
        .after_failure(&unread)
        .after_failure(&unread);
    assert_eq!(streak.failures, 2);
    assert!(streak.earned(&issue_inputs("body-a", None)));
    let streak = Streak::default()
        .after_failure(&issue_inputs("body-a", None))
        .after_failure(&unread);
    assert_eq!(streak.failures, 2, "an unread input is not a change");
}

#[test]
fn two_glm_failures_pin_the_next_builder_draw() {
    let mut ledger = OutcomeLedger::default();
    assert!(!ledger.glm_escalation_pending(7));
    assert!(ledger
        .resolve_glm_escalation(7, &issue_inputs("body-a", None))
        .is_none());

    // A Z.ai quota refusal, then a code failure: both count.
    let (step, runtime, outcome, inputs) =
        glm_failure(&refused(PROVIDER_EXHAUSTED), &issue_inputs("body-a", None));
    ledger.note_glm_failure(7, step, runtime, &outcome, &inputs);
    assert!(!ledger.glm_escalation_pending(7), "one failure still draws GLM");
    assert!(ledger
        .resolve_glm_escalation(7, &issue_inputs("body-a", None))
        .is_none());
    assert_eq!(ledger.glm_streak(7).unwrap().failures, 1);

    let (step, runtime, outcome, inputs) =
        glm_failure(&failed("unclassified"), &issue_inputs("body-a", None));
    ledger.note_glm_failure(7, step, runtime, &outcome, &inputs);
    assert!(ledger.glm_escalation_pending(7));
    let escalation = ledger
        .resolve_glm_escalation(7, &issue_inputs("body-a", None))
        .unwrap();
    assert_eq!(escalation.from, "opencode");
    assert_eq!(escalation.failures, 2);
    // Deciding the pin does not spend it: the draw stays pinned until a reset.
    let again = ledger
        .resolve_glm_escalation(7, &issue_inputs("body-a", None))
        .unwrap();
    assert_eq!(again, escalation);
    // Another issue is untouched.
    assert!(ledger.glm_streak(8).is_none());
}

#[test]
fn a_spawn_time_refusal_another_route_and_a_noop_add_zero() {
    let mut ledger = OutcomeLedger::default();
    let same = issue_inputs("body-a", None);
    let (step, _, outcome, same) = glm_failure(&refused(PROVIDER_EXHAUSTED), &same);
    // A spawn-time refusal has no runtime: no session ran.
    ledger.note_glm_failure(7, step, None, &outcome, &same);
    // A failure on Claude or Codex is not a GLM failure.
    ledger.note_glm_failure(7, step, Some("claude"), &outcome, &same);
    ledger.note_glm_failure(7, step, Some("codex"), &outcome, &same);
    // A no-op and a state refusal are the role doing its job.
    let (step, runtime, noop, same) =
        glm_failure(&StepOutcome::new(OutcomeClass::Noop, "no_changes_needed"), &same);
    ledger.note_glm_failure(7, step, runtime, &noop, &same);
    let (step, runtime, state, same) = glm_failure(&refused("tracker"), &same);
    ledger.note_glm_failure(7, step, runtime, &state, &same);
    // Another role's failure on the GLM route.
    ledger.note_glm_failure(7, StepRole::Judge, Some(GLM_ROUTE), &failed("x"), &same);
    assert!(ledger.glm_streak(7).is_none());
    assert!(!ledger.glm_escalation_pending(7));
    assert!(ledger.persisted(chrono::Utc::now()).is_empty());
}

#[test]
fn a_verdict_on_the_issue_resets_the_streak() {
    let mut ledger = OutcomeLedger::default();
    let same = issue_inputs("body-a", None);
    let (step, runtime, outcome, same) = glm_failure(&failed("unclassified"), &same);
    ledger.note_glm_failure(7, step, runtime, &outcome, &same);
    let (step, runtime, outcome, same) = glm_failure(&refused(RATE_LIMITED), &same);
    ledger.note_glm_failure(7, step, runtime, &outcome, &same);
    assert!(ledger.glm_escalation_pending(7));

    // A Builder success — on Codex, the escalated draw — resets it.
    let now = chrono::Utc::now();
    ledger.record(
        7,
        StepRole::Builder,
        &StepOutcome::new(OutcomeClass::Verdict, "pr_opened"),
        std::time::Duration::from_secs(600),
        now,
    );
    assert!(ledger.glm_streak(7).is_none());
    assert!(ledger
        .resolve_glm_escalation(7, &issue_inputs("body-a", None))
        .is_none());
}

#[test]
fn a_curators_verdict_resets_the_streak_too() {
    let mut ledger = OutcomeLedger::default();
    let same = issue_inputs("body-a", None);
    for outcome in [failed("unclassified"), refused(PROVIDER_EXHAUSTED)] {
        let (step, runtime, outcome, same) = glm_failure(&outcome, &same);
        ledger.note_glm_failure(7, step, runtime, &outcome, &same);
    }
    ledger.record(
        7,
        StepRole::Curator,
        &StepOutcome::new(OutcomeClass::Verdict, "curated"),
        std::time::Duration::from_secs(60),
        chrono::Utc::now(),
    );
    assert!(ledger.glm_streak(7).is_none());
}

#[test]
fn a_new_body_or_head_between_two_failures_resets_the_count() {
    let mut ledger = OutcomeLedger::default();
    let (step, runtime, outcome, first) =
        glm_failure(&refused(PROVIDER_EXHAUSTED), &issue_inputs("body-a", None));
    ledger.note_glm_failure(7, step, runtime, &outcome, &first);
    // The issue body was edited before the second failure.
    let (step, runtime, outcome, second) =
        glm_failure(&failed("unclassified"), &issue_inputs("body-b", None));
    ledger.note_glm_failure(7, step, runtime, &outcome, &second);
    assert_eq!(ledger.glm_streak(7).unwrap().failures, 1);
    assert!(!ledger.glm_escalation_pending(7));
    assert!(ledger
        .resolve_glm_escalation(7, &issue_inputs("body-b", None))
        .is_none());

    // The same with a new PR head.
    let mut ledger = OutcomeLedger::default();
    let (step, runtime, outcome, first) =
        glm_failure(&refused(PROVIDER_EXHAUSTED), &issue_inputs("body-a", Some("sha-1")));
    ledger.note_glm_failure(7, step, runtime, &outcome, &first);
    let (step, runtime, outcome, second) =
        glm_failure(&failed("unclassified"), &issue_inputs("body-a", Some("sha-2")));
    ledger.note_glm_failure(7, step, runtime, &outcome, &second);
    assert_eq!(ledger.glm_streak(7).unwrap().failures, 1);
    assert!(!ledger.glm_escalation_pending(7));
}

#[test]
fn a_new_body_or_head_after_the_threshold_unpins_the_draw() {
    for (failed_against, moved) in [
        (issue_inputs("body-a", None), issue_inputs("body-b", None)),
        (issue_inputs("body-a", Some("sha-1")), issue_inputs("body-a", Some("sha-2"))),
    ] {
        let mut ledger = OutcomeLedger::default();
        for outcome in [refused(PROVIDER_EXHAUSTED), failed("unclassified")] {
            let (step, runtime, outcome, inputs) = glm_failure(&outcome, &failed_against);
            ledger.note_glm_failure(7, step, runtime, &outcome, &inputs);
        }
        assert!(ledger.glm_escalation_pending(7));
        let unchanged = ledger.resolve_glm_escalation(7, &failed_against).unwrap();
        assert_eq!(unchanged.failures, 2, "the same inputs keep the pin");
        assert!(ledger.resolve_glm_escalation(7, &moved).is_none(), "{moved:?}");
        assert!(ledger.glm_streak(7).is_none(), "the reset drops the streak");
    }
}

#[test]
fn the_streak_survives_a_persisted_round_trip() {
    let mut ledger = OutcomeLedger::new(LedgerConfig::default());
    for outcome in [refused(PROVIDER_EXHAUSTED), refused(RATE_LIMITED)] {
        let (step, runtime, outcome, inputs) =
            glm_failure(&outcome, &issue_inputs("body-a", Some("sha-1")));
        ledger.note_glm_failure(7, step, runtime, &outcome, &inputs);
    }
    let now = chrono::Utc::now();
    let pairs = ledger.persisted(now);
    let [pair] = pairs.as_slice() else {
        panic!("one pair: {pairs:?}");
    };
    assert_eq!((pair.item, pair.step), (7, StepRole::Builder));
    assert!(pair.runs.is_empty() && pair.until.is_none());
    assert_eq!(
        pair.glm_streak,
        Some(Streak {
            failures: 2,
            inputs: issue_inputs("body-a", Some("sha-1"))
        })
    );

    let mut restored = OutcomeLedger::default();
    restored.restore(pairs, now);
    assert_eq!(restored.glm_streak(7), ledger.glm_streak(7));
    assert!(restored.glm_escalation_pending(7));
    let escalation = restored
        .resolve_glm_escalation(7, &issue_inputs("body-a", Some("sha-1")))
        .unwrap();
    assert_eq!(escalation.failures, 2);
    // A reset streak persists nothing.
    restored.record(
        7,
        StepRole::Builder,
        &StepOutcome::new(OutcomeClass::Verdict, "pr_opened"),
        std::time::Duration::from_secs(60),
        now,
    );
    assert!(restored.persisted(now).is_empty());
}

#[test]
fn a_streak_rides_the_issues_builder_pair_and_older_files_still_restore() {
    let mut ledger = OutcomeLedger::default();
    // A slow failure leaves a run on the pair beside the streak.
    let now = chrono::Utc::now();
    ledger.record(
        7,
        StepRole::Builder,
        &failed("unclassified"),
        std::time::Duration::from_secs(900),
        now,
    );
    let (step, runtime, outcome, inputs) =
        glm_failure(&refused(PROVIDER_EXHAUSTED), &issue_inputs("body-a", None));
    ledger.note_glm_failure(7, step, runtime, &outcome, &inputs);
    let pairs = ledger.persisted(now);
    let [pair] = pairs.as_slice() else {
        panic!("one pair: {pairs:?}");
    };
    assert_eq!(pair.runs.len(), 1, "the run and the streak share the pair");
    assert_eq!(pair.glm_streak.as_ref().unwrap().failures, 1);
    let json = serde_json::to_value(&pairs).unwrap();
    assert_eq!(json[0]["glm_streak"]["failures"], 1);

    // A file written before #16802 restores with no streak.
    let older = serde_json::from_value::<Vec<crate::step_dispatch::outcome_ledger::PersistedPair>>(
        serde_json::json!([{"item": 7, "step": "builder", "runs": [], "until": null, "cause": null}]),
    )
    .unwrap();
    let mut restored = OutcomeLedger::default();
    restored.restore(older, now);
    assert!(restored.glm_streak(7).is_none());
    // A streak on another role's pair is not an issue's Builder streak.
    let stray = serde_json::from_value::<Vec<crate::step_dispatch::outcome_ledger::PersistedPair>>(
        serde_json::json!([{"item": 7, "step": "judge", "runs": [], "until": null, "cause": null,
            "glm_streak": {"failures": 2, "inputs": {}}}]),
    )
    .unwrap();
    restored.restore(stray, now);
    assert!(restored.glm_streak(7).is_none());
}

/// A fake `gh` answering the two reads of [`inputs_at`]: the issue object
/// from `issue.json`, the PR listing from `pulls.json`.
#[test]
fn the_inputs_are_the_body_digest_and_the_builder_branch_pr_head() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let gh = dir.path().join("fake-gh.sh");
    std::fs::write(
        &gh,
        format!(
            "#!/usr/bin/env bash\n\
             echo \"$*\" >> '{dir}/calls'\n\
             if [[ \"$2\" == repos/acme/widgets/issues/7 ]]; then cat '{dir}/issue.json'; exit 0; fi\n\
             if [[ \"$2\" == repos/acme/widgets/pulls\\?state=open\\&head=acme:feature/issue-7\\&per_page=1 ]]; then \
             if [ -f '{dir}/pulls.json' ]; then cat '{dir}/pulls.json'; else printf '[]\\n'; fi; exit 0; fi\n\
             exit 1\n",
            dir = dir.path().display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        dir.path().join("issue.json"),
        r###"{"number":7,"state":"open","body":"## Problem\n\nBuild it."}"###,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("pulls.json"),
        r#"[{"number":9,"head":{"sha":"0123456789abcdef0123456789abcdef01234567"}}]"#,
    )
    .unwrap();

    let read = inputs_at(&gh, dir.path(), "acme/widgets", 7);
    assert_eq!(
        read,
        Inputs {
            body: Some(digest("## Problem\n\nBuild it.")),
            pr_head: Some("0123456789abcdef0123456789abcdef01234567".to_string())
        }
    );
    let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
    assert_eq!(calls.lines().count(), 2, "{calls}");

    // No open PR on the Builder branch: the answer is a verified absence, the body still read.
    std::fs::remove_file(dir.path().join("pulls.json")).unwrap();
    let read = inputs_at(&gh, dir.path(), "acme/widgets", 7);
    assert_eq!(read.pr_head.as_deref(), Some(NO_PR));
    assert!(read.body.is_some());

    // An unreadable issue leaves both absent and fails nothing.
    std::fs::write(&gh, "#!/usr/bin/env bash\nexit 1\n").unwrap();
    assert_eq!(inputs_at(&gh, dir.path(), "acme/widgets", 7), Inputs::default());
}
