#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use clap::Parser;

fn verdict(decision: Decision, would: Option<Decision>, parse: ParseStatus) -> Verdict {
    Verdict {
        decision,
        rule: (decision != Decision::Allow || would.is_some()).then_some("catastrophic:rm-root"),
        would,
        parse,
        reason: None,
        matches: vec![],
        unresolved: vec![],
    }
}

fn ident() -> Identity {
    Identity {
        role: Some("builder".into()),
        runtime: Some("claude".into()),
        repo: Some("2AMLogic/loom".into()),
        sweep_id: Some("step-builder-17177-1".into()),
    }
}

const U: ParseStatus = ParseStatus::Understood;

#[test]
fn clean_agreeing_allow_is_not_recorded() {
    assert!(!should_record(&verdict(Decision::Allow, None, U), Decision::Allow));
}

#[test]
fn each_recording_condition_records_on_its_own() {
    // Rust decision not allow (bash agrees).
    assert!(should_record(&verdict(Decision::Deny, None, U), Decision::Deny));
    assert!(should_record(&verdict(Decision::Ask, None, U), Decision::Ask));
    // A log-mode rule fired.
    assert!(should_record(
        &verdict(Decision::Allow, Some(Decision::Deny), U),
        Decision::Allow
    ));
    // The parse was not understood.
    assert!(should_record(
        &verdict(Decision::Allow, None, ParseStatus::Unresolved),
        Decision::Allow
    ));
    assert!(should_record(
        &verdict(Decision::Allow, None, ParseStatus::Failed),
        Decision::Allow
    ));
    // Bash disagrees with a clean Rust allow.
    assert!(should_record(&verdict(Decision::Allow, None, U), Decision::Deny));
    assert!(should_record(&verdict(Decision::Allow, None, U), Decision::Ask));
}

#[test]
fn effective_is_the_promoted_verdict() {
    assert_eq!(effective(&verdict(Decision::Allow, None, U)), Decision::Allow);
    assert_eq!(effective(&verdict(Decision::Allow, Some(Decision::Ask), U)), Decision::Ask);
    assert_eq!(effective(&verdict(Decision::Deny, None, U)), Decision::Deny);
}

fn span_for(v: &Verdict, command: &str, bash: Decision, bash_rule: &str) -> SpanRecord {
    span_sampled_as(v, command, bash, bash_rule, false, 0.0)
}

fn span_sampled_as(
    v: &Verdict,
    command: &str,
    bash: Decision,
    bash_rule: &str,
    sampled: bool,
    sample_p: f64,
) -> SpanRecord {
    let parent = TraceContext::root(true);
    shadow_span(
        &ShadowFacts {
            verdict: v,
            command,
            bash,
            bash_rule,
            eval_us: 42,
            sampled,
            sample_p,
        },
        &ident(),
        Utc::now(),
        Some(&parent),
    )
}

#[test]
fn every_completed_evaluation_carries_its_sample_membership_and_p() {
    // A sample member that the rule also recorded.
    let s = span_sampled_as(
        &verdict(Decision::Deny, None, U),
        "rm -rf /",
        Decision::Deny,
        "catastrophic:rm-root",
        true,
        0.01,
    );
    let a = &s.attributes;
    assert_eq!(a[ATTR_SAMPLED], "true");
    assert_eq!(a[ATTR_SAMPLE_P], "0.01");
    assert!(!a.contains_key(ATTR_DEADLINE));
    // An unusual evaluation the draw did not select.
    let s = span_for(&verdict(Decision::Deny, None, U), "rm -rf /", Decision::Deny, "x");
    assert_eq!(s.attributes[ATTR_SAMPLED], "false");
    assert_eq!(s.attributes[ATTR_SAMPLE_P], "0");
    // Every key survives the export filter, at either end of the range.
    for p in [f64::from_bits(1), 1e-260, 1e-12, 0.001, 0.5, 1.0] {
        let s =
            span_sampled_as(&verdict(Decision::Allow, None, U), "ls", Decision::Allow, "", true, p);
        let bounded = s.clone().bounded().attributes;
        assert_eq!(bounded[ATTR_SAMPLED], "true");
        assert_eq!(bounded[ATTR_SAMPLE_P].parse::<f64>().unwrap(), p);
    }
}

#[test]
fn deadline_during_span_construction_leaves_only_the_completed_sample() {
    use crate::telemetry::trace::journal::Journal;

    let dir = tempfile::tempdir().unwrap();
    let command = "git status";
    let evaluation = Evaluation {
        parent: TraceContext::root(true),
        file: dir.path().join("context.json"),
        sha: command_sha(command.as_bytes()),
        sample_p: 1.0,
    };
    let state = AtomicU8::new(STATE_EVALUATING);
    let clean = verdict(Decision::Allow, None, U);
    end_evaluation(&state, &evaluation, &clean, Decision::Allow, |sampled| {
        // Wait for the deadline thread's claim attempt before building the span.
        std::thread::scope(|scope| {
            let deadline_won = scope.spawn(|| claim_record(&state)).join().unwrap();
            assert!(!deadline_won, "the evaluation already completed");
        });
        span_sampled_as(&clean, command, Decision::Allow, "", sampled, evaluation.sample_p)
    });
    assert_eq!(state.load(Ordering::Acquire), STATE_DONE);
    let records = Journal::for_context(&evaluation.file).completed().unwrap();
    assert_eq!(records.len(), 1);
    let attrs = &records[0].attributes;
    assert_eq!(attrs[ATTR_VERDICT], "allow");
    assert_eq!(attrs[ATTR_SAMPLED], "true");
    assert!(!attrs.contains_key(ATTR_DEADLINE));
}

#[test]
fn a_deadline_record_is_marked_and_carries_no_verdict() {
    let parent = TraceContext::root(true);
    let evaluation = Evaluation {
        parent: parent.clone(),
        file: PathBuf::from("/x/trace/context.json"),
        sha: command_sha(b"rm -rf / # s3cr3t"),
        sample_p: 0.05,
    };
    let s = deadline_span(&evaluation, &ident(), Utc::now());
    let a = &s.attributes;
    assert_eq!(s.name, SpanName::GuardShadow);
    assert_eq!(s.parent_span_id.as_ref(), Some(&parent.span_id));
    assert_eq!(a[ATTR_DEADLINE], "true");
    assert_eq!(a[ATTR_SAMPLE_P], "0.05");
    assert_eq!(a[ATTR_COMMAND_SHA], evaluation.sha);
    assert_eq!(a["loom.role"], "builder");
    for absent in [
        ATTR_VERDICT,
        ATTR_RULE,
        ATTR_CATEGORY,
        ATTR_WOULD,
        ATTR_PARSE,
        ATTR_UNRESOLVED,
        ATTR_BASH_VERDICT,
        ATTR_BASH_RULE,
        ATTR_AGREE,
        ATTR_EVAL_US,
        ATTR_SAMPLED,
    ] {
        assert!(!a.contains_key(absent), "{absent} on a deadline record: {a:?}");
    }
    let bounded = s.clone().bounded().attributes;
    for key in [ATTR_DEADLINE, ATTR_SAMPLE_P, ATTR_COMMAND_SHA] {
        assert!(bounded.contains_key(key), "{key} dropped by bounded_attributes");
    }
    let tiny = Evaluation {
        sample_p: 1e-260,
        ..evaluation
    };
    let bounded = deadline_span(&tiny, &ident(), Utc::now()).bounded();
    assert_eq!(bounded.attributes[ATTR_SAMPLE_P].parse::<f64>().unwrap(), tiny.sample_p);
    let body = serde_json::to_string(&s).unwrap();
    assert!(!body.contains("s3cr3t") && !body.contains("rm -rf"), "{body}");
}

#[test]
fn the_sample_selects_a_completed_evaluation_whatever_its_outcome() {
    let clean = verdict(Decision::Allow, None, U);
    let unusual = verdict(Decision::Deny, None, U);
    let lower_half = || Some(0);
    let upper_half = || Some(1 << 31);
    assert_eq!(recorded_as(&unusual, Decision::Deny, 0.5, lower_half), Some(true));
    assert_eq!(recorded_as(&unusual, Decision::Deny, 0.5, upper_half), Some(false));
    assert_eq!(recorded_as(&clean, Decision::Allow, 0.5, lower_half), Some(true));
    assert_eq!(recorded_as(&clean, Decision::Allow, 0.5, upper_half), None);
}

#[test]
fn sampling_at_the_endpoints_needs_no_entropy() {
    let no_draw = || panic!("unexpected random draw");
    let clean = verdict(Decision::Allow, None, U);
    for off in [0.0, -1.0, 1.5, f64::NAN] {
        assert_eq!(recorded_as(&clean, Decision::Allow, off, no_draw), None, "p = {off}");
    }
    assert_eq!(recorded_as(&clean, Decision::Deny, 0.0, no_draw), Some(false));
    assert_eq!(recorded_as(&clean, Decision::Allow, 1.0, no_draw), Some(true));
    assert_eq!(recorded_as(&clean, Decision::Deny, 0.5, || None), Some(false));
}

#[test]
fn tiny_probabilities_select_exactly_the_draws_below_the_threshold() {
    // A nonzero first word can also straddle the threshold.
    let p = 0.5 + 2.0_f64.powi(-40);
    for (last, selected) in [((1 << 24) - 1, true), (1 << 24, false)] {
        let mut words = [1 << 31, last].into_iter();
        assert_eq!(sample_with(p, || Some(words.next().unwrap())), selected);
    }
    // For p = 2^-k the first k random bits must all be zero. Check both
    // sides of that boundary, including k = 1074 (the smallest positive f64).
    for (p, zero_words, cutoff) in [
        (2.0_f64.powi(-40), 1, 1 << 24),
        (2.0_f64.powi(-864), 26, 1),
        (f64::from_bits(1), 33, 1 << 14),
    ] {
        for (last, selected) in [(cutoff - 1, true), (cutoff, false)] {
            let mut words = std::iter::repeat_n(0, zero_words).chain([last]);
            assert_eq!(sample_with(p, || Some(words.next().unwrap())), selected, "p = {p:e}");
            assert_eq!(words.next(), None);
        }
    }
}

#[test]
fn a_probability_is_in_the_unit_interval_or_nothing() {
    assert_eq!(probability("0.01"), Some(0.01));
    assert_eq!(probability(" 1 "), Some(1.0));
    assert_eq!(probability("0"), Some(0.0));
    assert_eq!(probability("1e-2"), Some(0.01));
    for junk in ["", "1%", "yes", "-0.1", "1.0001", "inf", "nan", "0,5"] {
        assert_eq!(probability(junk), None, "{junk:?}");
    }
}

/// The range is that of the decimal as written, not of the `f64` it rounds to.
#[test]
fn the_upper_bound_is_checked_before_rounding() {
    let long = format!("1.{}1", "0".repeat(400));
    for above in [
        "1.0000000000000001",
        "+1.0000000000000001",
        " 1.00000000000000001 ",
        "10000000000000001e-16",
        "0.10000000000000001e1",
        "0010000000000000000.1E-16",
        long.as_str(),
    ] {
        assert_eq!(probability(above), None, "{above:?}");
    }
    for within in [
        "1",
        "1.0000000000000000000",
        "+01.0",
        "100e-2",
        "0.001e3",
        "0.99999999999999999",
        "99999999999999999e-17",
    ] {
        assert_eq!(probability(within), Some(1.0), "{within:?}");
    }
}

#[test]
fn span_carries_both_verdicts_and_agreement() {
    let v = verdict(Decision::Allow, Some(Decision::Deny), U);
    let s = span_for(&v, "rm -rf / # s3cr3t\n", Decision::Deny, r"catastrophic:\brm\s+-rf\s+/");
    let a = &s.attributes;
    assert_eq!(s.name, SpanName::GuardShadow);
    assert_eq!(s.name.as_str(), "guard.shadow");
    assert!(s.parent_span_id.is_some());
    assert_eq!(a[ATTR_VERDICT], "allow");
    assert_eq!(a[ATTR_WOULD], "deny");
    assert_eq!(a[ATTR_RULE], "catastrophic:rm-root");
    assert_eq!(a[ATTR_CATEGORY], "catastrophic");
    assert_eq!(a[ATTR_PARSE], "understood");
    assert_eq!(a[ATTR_BASH_VERDICT], "deny");
    assert!(a[ATTR_BASH_RULE].starts_with("catastrophic:h"), "{}", a[ATTR_BASH_RULE]);
    assert_eq!(a[ATTR_AGREE], "true");
    assert_eq!(a[ATTR_EVAL_US], "42");
    assert_eq!(a["loom.role"], "builder");
    // The same hash the bash guard's guard.verdict span carries (its $COMMAND
    // has lost the trailing newline).
    assert_eq!(a[ATTR_COMMAND_SHA], command_sha(b"rm -rf / # s3cr3t"));
    let body = serde_json::to_string(&s).unwrap();
    assert!(!body.contains("s3cr3t") && !body.contains("rm -rf"), "{body}");
}

#[test]
fn disagreement_and_unresolved_classes_are_recorded() {
    let mut v = verdict(Decision::Allow, None, ParseStatus::Unresolved);
    v.unresolved = vec!["eval-computed", "rm-target", "eval-computed", "bad class"];
    let s = span_for(&v, "eval \"$X\"", Decision::Ask, "ask:printenv GITHUB_TOKEN");
    let a = &s.attributes;
    assert_eq!(a[ATTR_AGREE], "false");
    assert_eq!(a[ATTR_PARSE], "unresolved");
    assert_eq!(a[ATTR_UNRESOLVED], "eval-computed,rm-target");
    assert!(!a.contains_key(ATTR_RULE) && !a.contains_key(ATTR_WOULD));
    assert!(!a[ATTR_BASH_RULE].contains("GITHUB_TOKEN"));
    // Every key survives the export filter.
    let bounded = s.clone().bounded().attributes;
    for k in [
        ATTR_VERDICT,
        ATTR_PARSE,
        ATTR_UNRESOLVED,
        ATTR_BASH_VERDICT,
        ATTR_BASH_RULE,
        ATTR_AGREE,
        ATTR_EVAL_US,
        ATTR_COMMAND_SHA,
        ATTR_SAMPLED,
        ATTR_SAMPLE_P,
    ] {
        assert!(bounded.contains_key(k), "{k} dropped by bounded_attributes");
    }
}

#[test]
fn bash_allow_carries_no_bash_rule() {
    let v = verdict(Decision::Allow, None, ParseStatus::Failed);
    let s = span_for(&v, "echo $((", Decision::Allow, "");
    assert!(!s.attributes.contains_key(ATTR_BASH_RULE));
    assert_eq!(s.attributes[ATTR_AGREE], "true");
    assert_eq!(s.attributes[ATTR_PARSE], "failed");
}

#[test]
fn unresolved_is_capped_on_a_class_boundary() {
    let long: Vec<&str> = vec!["a-very-long-construct-class-name-number"; 1];
    let many: Vec<String> = (0..40).map(|i| format!("class-{i:02}")).collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let u = unresolved(&refs).unwrap();
    assert!(u.len() <= MAX_UNRESOLVED);
    assert!(u
        .split(',')
        .all(|c| c.starts_with("class-") && c.len() == 8));
    assert_eq!(unresolved(&long).unwrap(), long[0]);
    assert!(unresolved(&[]).is_none());
}

#[test]
fn decision_json_is_the_hook_contract() {
    assert!(decision_json(&verdict(Decision::Allow, Some(Decision::Deny), U)).is_none());
    let mut v = verdict(Decision::Deny, None, U);
    v.reason = Some("BLOCKED".into());
    let out: Value = serde_json::from_str(&decision_json(&v).unwrap()).unwrap();
    assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
    assert_eq!(out["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    assert_eq!(out["hookSpecificOutput"]["permissionDecisionReason"], "BLOCKED");
}

#[test]
fn hook_call_reads_command_and_cwd() {
    let h = HookCall::parse(r#"{"tool_input":{"command":"ls"},"cwd":"/tmp/x"}"#).unwrap();
    assert_eq!(h.command, "ls");
    assert_eq!(h.cwd.as_deref(), Some("/tmp/x"));
    assert!(HookCall::parse("not json").is_none());
    assert!(HookCall::parse(r#"{"tool_input":{}}"#).is_none());
}

#[test]
fn cli_parses_shadow_arguments() {
    let cli = GuardCli::try_parse_from([
        "loom-daemon guard",
        "bash",
        "--shadow",
        "--bash-verdict",
        "deny",
        "--bash-rule",
        "-weird:tag",
        "--deadline-ms",
        "20",
    ])
    .unwrap();
    let GuardCommand::Bash(args) = cli.command;
    assert!(args.shadow);
    assert_eq!(args.bash_verdict, BashVerdict::Deny);
    assert_eq!(args.bash_rule, "-weird:tag");
    assert_eq!(args.deadline_ms, Some(20));
    let cli = GuardCli::try_parse_from(["loom-daemon guard", "bash"]).unwrap();
    let GuardCommand::Bash(args) = cli.command;
    assert!(!args.shadow);
    assert_eq!(args.bash_verdict, BashVerdict::Allow);
    assert_eq!(args.deadline_ms, None);
}

/// A probe with no checkout: config comes from env alone.
struct NoRepo;
impl RepoProbe for NoRepo {
    fn repo_of(&self, _: &str) -> Option<loom_guard::RepoInfo> {
        None
    }
}

/// A probe that puts every path in one checkout.
struct OneRepo(String);
impl RepoProbe for OneRepo {
    fn repo_of(&self, _: &str) -> Option<loom_guard::RepoInfo> {
        Some(loom_guard::RepoInfo {
            toplevel: self.0.clone(),
            primary: self.0.clone(),
            is_primary: true,
            managed_worktrees: false,
            branch: Some("main".into()),
            default_branch: None,
        })
    }
}

#[test]
fn shadow_toggle_env_then_project_then_legacy_default_on() {
    let none = |_: &str| None;
    let off = |k: &str| (k == SHADOW_ENV).then(|| "0".into());
    let on = |k: &str| (k == SHADOW_ENV).then(|| "true".into());
    assert_eq!(shadow_settings(&none, Some("/x"), &NoRepo), Some(0.0));
    assert_eq!(shadow_settings(&off, Some("/x"), &NoRepo), None);

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_string_lossy().into_owned();
    let probe = OneRepo(root.clone());
    std::fs::create_dir_all(dir.path().join(".loom")).unwrap();
    std::fs::create_dir_all(dir.path().join(".loom-project")).unwrap();
    assert_eq!(
        shadow_settings(&none, Some(&root), &probe),
        Some(0.0),
        "no config: default on, no sampling"
    );
    std::fs::write(dir.path().join(".loom/config.json"), r#"{"guards":{"rustShadow":false}}"#)
        .unwrap();
    assert_eq!(shadow_settings(&none, Some(&root), &probe), None, "legacy tier off");
    assert_eq!(shadow_settings(&on, Some(&root), &probe), Some(0.0), "env wins over config");
    std::fs::write(
        dir.path().join(".loom-project/project.json"),
        r#"{"guards":{"rustShadow":true}}"#,
    )
    .unwrap();
    assert_eq!(
        shadow_settings(&none, Some(&root), &probe),
        Some(0.0),
        "project tier wins over legacy"
    );
    std::fs::write(
        dir.path().join(".loom-project/project.json"),
        r#"{"guards":{"rustShadow":"false"}}"#,
    )
    .unwrap();
    assert_eq!(shadow_settings(&none, Some(&root), &probe), None, "string false counts");
    // Off is off, whatever the probability says.
    std::fs::write(
        dir.path().join(".loom-project/project.json"),
        r#"{"guards":{"rustShadow":false,"rustShadowSample":1}}"#,
    )
    .unwrap();
    assert_eq!(shadow_settings(&none, Some(&root), &probe), None);
    assert_eq!(shadow_settings(&off, Some(&root), &probe), None);
}

#[test]
fn sample_probability_follows_the_shadow_toggle_order() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_string_lossy().into_owned();
    let probe = OneRepo(root.clone());
    std::fs::create_dir_all(dir.path().join(".loom")).unwrap();
    std::fs::create_dir_all(dir.path().join(".loom-project")).unwrap();
    let env = |k: &str| (k == SAMPLE_ENV).then(|| " 0.25 ".into());
    let none = |_: &str| None;

    assert_eq!(shadow_settings(&env, Some(&root), &probe), Some(0.25), "env alone");
    assert_eq!(
        shadow_settings(&none, Some("/x"), &NoRepo),
        Some(0.0),
        "no checkout and no env: no sampling"
    );

    // The project tier, then the legacy tier, each read only when the tiers
    // before it did not decide.
    std::fs::write(
        dir.path().join(".loom-project/project.json"),
        r#"{"guards":{"rustShadowSample":0.1}}"#,
    )
    .unwrap();
    assert_eq!(shadow_settings(&none, Some(&root), &probe), Some(0.1), "project tier");
    assert_eq!(shadow_settings(&env, Some(&root), &probe), Some(0.25), "env wins over project");
    for invalid in ["", "bad", "1.5"] {
        let invalid_env = |k: &str| (k == SAMPLE_ENV).then(|| invalid.into());
        assert_eq!(shadow_settings(&invalid_env, Some(&root), &probe), Some(0.0), "{invalid:?}");
    }
    std::fs::write(
        dir.path().join(".loom/config.json"),
        r#"{"guards":{"rustShadowSample":"0.05"}}"#,
    )
    .unwrap();
    assert_eq!(
        shadow_settings(&none, Some(&root), &probe),
        Some(0.1),
        "project wins over legacy"
    );
    std::fs::write(
        dir.path().join(".loom-project/project.json"),
        r#"{"guards":{"rustShadowSample":null}}"#,
    )
    .unwrap();
    assert_eq!(
        shadow_settings(&none, Some(&root), &probe),
        Some(0.05),
        "string in the legacy tier"
    );

    // Unset, malformed or out of range means no sampling, at whichever tier
    // the value sits; the shadow itself stays on.
    for junk in [
        r#"{"guards":{"rustShadowSample":0}}"#,
        r#"{"guards":{"rustShadowSample":"5%"}}"#,
        r#"{"guards":{"rustShadowSample":1.5}}"#,
        r#"{"guards":{"rustShadowSample":-0.1}}"#,
        r#"{"guards":{"rustShadowSample":true}}"#,
    ] {
        std::fs::write(dir.path().join(".loom/config.json"), junk).unwrap();
        assert_eq!(shadow_settings(&none, Some(&root), &probe), Some(0.0), "{junk}");
    }
    let one = |k: &str| (k == SAMPLE_ENV).then(|| "1".into());
    assert_eq!(shadow_settings(&one, Some(&root), &probe), Some(1.0));
}

#[test]
fn evaluate_reads_the_command_through_the_crate() {
    let none = |_: &str| None;
    let hook = HookCall {
        command: "git status".into(),
        cwd: Some("/".into()),
        session_id: None,
    };
    let (v, _) = evaluate(&hook, &none, &NoRepo);
    assert_eq!(v.decision, Decision::Allow);
    assert!(!should_record(&v, Decision::Allow), "{v:?}");
    let hook = HookCall {
        command: format!("rm -rf {}", "/"),
        cwd: Some("/".into()),
        session_id: None,
    };
    let (v, _) = evaluate(&hook, &none, &NoRepo);
    assert_eq!(v.decision, Decision::Deny, "{v:?}");
    assert_eq!(v.rule, Some("catastrophic:rm-root"));
}

/// #17242: these three stay denied whatever the crate ships or the config says,
/// also when the crate cannot parse the whole command.
#[test]
fn irreversible_aws_deletes_are_denied_and_other_log_rules_are_not() {
    // Assembled so this file never holds a phrase a guard scans for.
    let bucket = format!("aws s3 {} s3://b", "rb");
    let objects = format!("aws s3 {} s3://b --recursive", "rm");
    let stack = format!("aws cloudformation {} --stack-name x", "delete-stack");
    let weaken = |k: &str| {
        k.starts_with("LOOM_GUARD_MODE_CATASTROPHIC")
            .then(|| "log".into())
    };
    let decide = |command: String| {
        let hook = HookCall {
            command,
            cwd: Some("/".into()),
            session_id: None,
        };
        evaluate(&hook, &weaken, &NoRepo).0
    };
    for (command, rule) in [
        (bucket.clone(), "catastrophic:aws-s3-rb"),
        (format!("{bucket}\necho $(( 1 + )) | ("), "catastrophic:aws-s3-rb"),
        (objects, "catastrophic:aws-s3-rm-recursive"),
        (stack, "catastrophic:cfn-delete-stack"),
    ] {
        let v = decide(command);
        assert_eq!((v.decision, v.rule, v.would), (Decision::Deny, Some(rule), None), "{v:?}");
        assert!(v.reason.as_deref().unwrap_or_default().contains(rule), "{v:?}");
    }
    let v = decide(format!("docker system {} -af", "prune"));
    assert_eq!((v.decision, v.would), (Decision::Allow, Some(Decision::Deny)), "{v:?}");
}

/// A primary checkout, a worktree of it at `/ext/issue-1`, and nothing else.
struct Checkout(String);
impl RepoProbe for Checkout {
    fn repo_of(&self, path: &str) -> Option<loom_guard::RepoInfo> {
        let top = [self.0.as_str(), "/ext/issue-1"]
            .into_iter()
            .find(|top| Path::new(path).starts_with(top))?;
        Some(loom_guard::RepoInfo {
            toplevel: top.into(),
            primary: self.0.clone(),
            is_primary: top == self.0,
            managed_worktrees: false,
            branch: Some("main".into()),
            default_branch: None,
        })
    }
    fn enterable(&self, _: &str) -> bool {
        true
    }
}

/// #17242: an `rm` outside the repo is denied when its target is spelled out,
/// and what the bash guard admits is not.
#[test]
fn rm_outside_the_repo_is_denied_only_for_a_target_it_can_name() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().to_str().unwrap().to_owned();
    std::fs::create_dir(dir.path().join(".loom")).unwrap();
    let name = dir.path().file_name().unwrap().to_str().unwrap().to_owned();
    let write = |file: &str, json: &str| {
        let file = dir.path().join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, json).unwrap();
    };
    write(".loom/config.json", r#"{"worktree": {"root": "/wts"}}"#);
    let weaken = |k: &str| k.starts_with("LOOM_GUARD_MODE_RM").then(|| "log".into());
    let decide = |cwd: &str, args: &str| {
        // Assembled so this file never holds a phrase a guard scans for.
        let hook = HookCall {
            command: args.replace("RM", concat!("r", "m -rf")),
            cwd: Some(cwd.into()),
            session_id: None,
        };
        evaluate(&hook, &weaken, &Checkout(repo.clone())).0
    };
    const TOP: Option<&str> = Some("rm-protected-path");
    const OUT: Option<&str> = Some("rm-scope-outside-repo");
    for (cwd, args, rule) in [
        (repo.as_str(), "RM /etc", TOP),
        (&repo, "RM /Users/x/other", OUT),
        (&repo, "RM /usr/local", OUT),
        (&repo, "RM build /opt/x", OUT),
        (&repo, "RM /opt/x/*", OUT),
        (&repo, "d=/opt/x; RM $d", OUT),
        (&repo, "cd /opt/x && RM y", OUT),
        (&repo, "ssh h ls; RM /opt/x", OUT),
        (&repo, "RM /opt/x\necho $(( 1 + )) | (", OUT),
        ("/ext/issue-1", "RM ../other", OUT),
        // A session in no checkout.
        ("/nowhere", "RM /Users/x/other", OUT),
        ("/nowhere", "RM /etc", TOP),
    ] {
        let v = decide(cwd, args);
        assert_eq!((v.decision, v.rule, v.would), (Decision::Deny, rule, None), "{args}: {v:?}");
    }
    let sibling = format!("RM /wts/{name}/issue-2");
    for (cwd, args) in [
        (repo.as_str(), "RM build"),
        (&repo, "RM .loom/worktrees/issue-1"),
        (&repo, "RM /tmp/x /var/folders/a/b"),
        (&repo, "RM $UNSET"),
        (&repo, "RM $UNSET/x"),
        (&repo, "RM /opt/$UNSET/x"),
        (&repo, "RM $(cat list)"),
        (&repo, "ssh h 'RM /home/u/x'"),
        (&repo, "RM /data/claude-501/s/scratchpad/x"),
        (&repo, sibling.as_str()),
        ("/ext/issue-1", "RM build /ext/issue-1/target"),
        ("/nowhere", "RM /tmp/x"),
        ("/nowhere", "RM $UNSET/x"),
        (&repo, "echo 'RM /etc'"),
    ] {
        let v = decide(cwd, args);
        assert_eq!(v.decision, Decision::Allow, "{args}: {v:?}");
    }
    // `guards.rmScope` still opts out, from either config file, but not of
    // the top-level directories.
    write(".loom-project/project.json", r#"{"guards": {"rmScope": "off"}}"#);
    assert_eq!(decide(&repo, "RM /opt/x").decision, Decision::Allow);
    assert_eq!(decide(&repo, "RM /etc").rule, TOP);
}

#[test]
fn deadline_is_clamped_so_no_value_removes_the_hang_protection() {
    assert_eq!(effective_deadline(DEFAULT_DEADLINE_MS), Duration::from_millis(50));
    assert_eq!(effective_deadline(0), Duration::ZERO);
    assert_eq!(effective_deadline(MAX_DEADLINE_MS), Duration::from_millis(MAX_DEADLINE_MS));
    assert_eq!(effective_deadline(u64::MAX), Duration::from_millis(MAX_DEADLINE_MS));
}

#[test]
fn a_malformed_env_deadline_means_the_default_not_a_usage_error() {
    assert_eq!(requested_deadline(None, None, DEFAULT_DEADLINE_MS), DEFAULT_DEADLINE_MS);
    assert_eq!(requested_deadline(None, Some("200"), DEFAULT_DEADLINE_MS), 200);
    assert_eq!(requested_deadline(None, Some(" 200 "), DEFAULT_DEADLINE_MS), 200);
    for junk in ["", "fast", "-5", "1.5", "50ms", "99999999999999999999999"] {
        assert_eq!(
            requested_deadline(None, Some(junk), DEFAULT_DEADLINE_MS),
            DEFAULT_DEADLINE_MS,
            "{junk:?}"
        );
    }
    // The flag wins over the env var.
    assert_eq!(requested_deadline(Some(20), Some("400"), DEFAULT_DEADLINE_MS), 20);
    // And clap never sees the env var, so a junk value cannot fail the parse.
    let cli = GuardCli::try_parse_from(["loom-daemon guard", "bash", "--shadow"]).unwrap();
    let GuardCommand::Bash(args) = cli.command;
    assert_eq!(args.deadline_ms, None);
}
