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
    let parent = TraceContext::root(true);
    shadow_span(
        &ShadowFacts {
            verdict: v,
            command,
            bash,
            bash_rule,
            eval_us: 42,
        },
        &ident(),
        Utc::now(),
        Some(&parent),
    )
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
    let off = |k: &str| (k == SHADOW_ENV).then(|| "0".to_owned());
    let on = |k: &str| (k == SHADOW_ENV).then(|| "true".to_owned());
    assert!(shadow_enabled(&none, Some("/x"), &NoRepo));
    assert!(!shadow_enabled(&off, Some("/x"), &NoRepo));

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_string_lossy().into_owned();
    let probe = OneRepo(root.clone());
    std::fs::create_dir_all(dir.path().join(".loom")).unwrap();
    std::fs::create_dir_all(dir.path().join(".loom-project")).unwrap();
    assert!(shadow_enabled(&none, Some(&root), &probe), "no config: default on");
    std::fs::write(dir.path().join(".loom/config.json"), r#"{"guards":{"rustShadow":false}}"#)
        .unwrap();
    assert!(!shadow_enabled(&none, Some(&root), &probe), "legacy tier off");
    assert!(shadow_enabled(&on, Some(&root), &probe), "env wins over config");
    std::fs::write(
        dir.path().join(".loom-project/project.json"),
        r#"{"guards":{"rustShadow":true}}"#,
    )
    .unwrap();
    assert!(shadow_enabled(&none, Some(&root), &probe), "project tier wins over legacy");
    std::fs::write(
        dir.path().join(".loom-project/project.json"),
        r#"{"guards":{"rustShadow":"false"}}"#,
    )
    .unwrap();
    assert!(!shadow_enabled(&none, Some(&root), &probe), "string false counts");
}

#[test]
fn evaluate_reads_the_command_through_the_crate() {
    let none = |_: &str| None;
    let hook = HookCall {
        command: "git status".into(),
        cwd: Some("/".into()),
    };
    let (v, _) = evaluate(&hook, &none, &NoRepo);
    assert_eq!(v.decision, Decision::Allow);
    assert!(!should_record(&v, Decision::Allow), "{v:?}");
    let hook = HookCall {
        command: format!("rm -rf {}", "/"),
        cwd: Some("/".into()),
    };
    let (v, _) = evaluate(&hook, &none, &NoRepo);
    assert_eq!(v.decision, Decision::Deny, "{v:?}");
    assert_eq!(v.rule, Some("catastrophic:rm-root"));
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
    assert_eq!(requested_deadline(None, None), DEFAULT_DEADLINE_MS);
    assert_eq!(requested_deadline(None, Some("200")), 200);
    assert_eq!(requested_deadline(None, Some(" 200 ")), 200);
    for junk in ["", "fast", "-5", "1.5", "50ms", "99999999999999999999999"] {
        assert_eq!(requested_deadline(None, Some(junk)), DEFAULT_DEADLINE_MS, "{junk:?}");
    }
    // The flag wins over the env var.
    assert_eq!(requested_deadline(Some(20), Some("400")), 20);
    // And clap never sees the env var, so a junk value cannot fail the parse.
    let cli = GuardCli::try_parse_from(["loom-daemon guard", "bash", "--shadow"]).unwrap();
    let GuardCommand::Bash(args) = cli.command;
    assert_eq!(args.deadline_ms, None);
}
