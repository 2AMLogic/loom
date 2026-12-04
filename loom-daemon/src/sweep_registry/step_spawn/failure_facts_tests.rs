//! The facts a failed step's close records (#16734), each read from step
//! evidence.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::observability::lifecycle;
use crate::telemetry::trace::journal::Journal;
use crate::telemetry::trace::store::TraceStore;
use crate::telemetry::trace::{SpanName, SpanRecord};
use crate::tokens_pool::TerminalClassification as Terminal;

fn evidence() -> FailureEvidence<'static> {
    FailureEvidence {
        cancelled: false,
        timed_out: false,
        memory_ceiling: false,
        model_limit_kill: false,
        provider_refusal: None,
        launch_rejected: false,
        sandbox_unavailable: false,
        build_gate_failed: false,
        terminal: None,
        outcome_class: None,
        outcome_reason: None,
    }
}

/// Every category is reached from step evidence alone, and the result is
/// always a value of the fixed set.
#[test]
fn every_category_is_reached_from_step_evidence() {
    let mut cases: Vec<(&'static str, FailureEvidence<'static>)> = Vec::new();
    let mut push = |expected, edit: &dyn Fn(&mut FailureEvidence<'static>)| {
        let mut e = evidence();
        edit(&mut e);
        cases.push((expected, e));
    };
    push(category::CANCELLED, &|e| e.cancelled = true);
    push(category::TIMEOUT, &|e| e.timed_out = true);
    push(category::TIMEOUT, &|e| e.terminal = Some(Terminal::Timeout));
    push(category::CRASH, &|e| e.memory_ceiling = true);
    push(category::CRASH, &|e| e.terminal = Some(Terminal::Fatal));
    push(category::CRASH, &|e| e.terminal = Some(Terminal::CwdDeleted));
    push(category::SESSION_LIMIT, &|e| {
        e.model_limit_kill = true;
        e.provider_refusal = Some(ProviderRefusal::Exhausted);
    });
    push(category::SESSION_LIMIT, &|e| e.terminal = Some(Terminal::SessionLimit));
    push(category::PROVIDER_ERROR, &|e| {
        e.provider_refusal = Some(ProviderRefusal::Exhausted)
    });
    push(category::PROVIDER_ERROR, &|e| {
        e.provider_refusal = Some(ProviderRefusal::RateLimited)
    });
    for terminal in [
        Terminal::TokenExpired,
        Terminal::TokenExhausted,
        Terminal::ModelCreditsExhausted,
        Terminal::ModelRefusal,
        Terminal::Recoverable,
    ] {
        push(category::PROVIDER_ERROR, &move |e| e.terminal = Some(terminal));
    }
    push(category::SANDBOX_REFUSAL, &|e| e.launch_rejected = true);
    push(category::SANDBOX_REFUSAL, &|e| e.sandbox_unavailable = true);
    for terminal in [
        Terminal::SandboxUnavailable,
        Terminal::SessionDown,
        Terminal::SessionMountStale,
        Terminal::HooksUntrusted,
    ] {
        push(category::SANDBOX_REFUSAL, &move |e| e.terminal = Some(terminal));
    }
    push(category::TEST_FAILURE, &|e| e.build_gate_failed = true);
    push(category::TEST_FAILURE, &|e| {
        e.outcome_class = Some(StepOutcomeClass::Failed);
        e.outcome_reason = Some("preflight_unresolved");
    });
    push(category::OUTCOME_FAILED, &|e| {
        e.outcome_class = Some(StepOutcomeClass::Failed);
        e.outcome_reason = Some("unclassified");
    });
    push(category::NO_ARTIFACT, &|e| e.outcome_class = Some(StepOutcomeClass::Noop));
    push(category::UNKNOWN, &|e| e.outcome_class = Some(StepOutcomeClass::Verdict));
    push(category::UNKNOWN, &|e| e.outcome_class = Some(StepOutcomeClass::Refused));
    for (expected, e) in &cases {
        assert_eq!(failure_category(e), *expected, "evidence {e:?}");
        assert!(category::ALL.contains(&failure_category(e)));
    }
    // With nothing named at all, the fallback is the missing report — never
    // an absent category.
    assert_eq!(failure_category(&evidence()), category::NO_REPORT);
    assert!(category::ALL.contains(&category::NO_REPORT));
    for cat in category::ALL {
        assert!(
            *cat == category::NO_REPORT || cases.iter().any(|(expected, _)| expected == cat),
            "category {cat} has no step-evidence test case"
        );
    }
}

/// A cause outranks a shape, the operator's act outranks the clock, and a
/// terminal record that says `SUCCESS` names no cause at all.
#[test]
fn the_cause_outranks_the_shape_and_the_act_the_clock() {
    let mut e = evidence();
    e.cancelled = true;
    e.timed_out = true;
    e.outcome_class = Some(StepOutcomeClass::Failed);
    assert_eq!(failure_category(&e), category::CANCELLED);

    let mut e = evidence();
    e.provider_refusal = Some(ProviderRefusal::Exhausted);
    e.outcome_class = Some(StepOutcomeClass::Failed);
    assert_eq!(failure_category(&e), category::PROVIDER_ERROR);

    let mut e = evidence();
    e.terminal = Some(Terminal::Success);
    e.outcome_class = Some(StepOutcomeClass::Failed);
    assert_eq!(failure_category(&e), category::OUTCOME_FAILED);
}

/// An artifact fact rides the close only when its read established it; an
/// established zero or false is reported as exactly that.
#[test]
fn artifact_attributes_carry_only_established_facts() {
    assert!(ArtifactFacts::default().attributes().is_empty());

    let none = ArtifactFacts {
        commits_ahead: None,
        branch_pushed: None,
        pr_open: None,
    };
    assert!(none.attributes().is_empty());

    let established = ArtifactFacts {
        commits_ahead: Some(0),
        branch_pushed: Some(false),
        pr_open: Some(false),
    };
    assert_eq!(
        established.attributes(),
        TraceAttributes::from([
            (ARTIFACT_COMMITS_AHEAD.to_owned(), "0".to_owned()),
            (ARTIFACT_BRANCH_PUSHED.to_owned(), "false".to_owned()),
            (ARTIFACT_PR_OPEN.to_owned(), "false".to_owned()),
        ])
    );

    let mixed = ArtifactFacts {
        commits_ahead: Some(3),
        branch_pushed: None,
        pr_open: Some(true),
    };
    assert_eq!(
        mixed.attributes(),
        TraceAttributes::from([
            (ARTIFACT_COMMITS_AHEAD.to_owned(), "3".to_owned()),
            (ARTIFACT_PR_OPEN.to_owned(), "true".to_owned()),
        ])
    );
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// An unpushed commit, a pushed branch, a tip that moved past its push, no
/// base, no branch and no worktree — each read as exactly what it is.
#[test]
fn git_reads_an_unpushed_commit_and_a_pushed_branch() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    let branch = issue_branch(7);
    git(&repo, &["checkout", "-q", "-b", &branch]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "work"]);

    let unpushed = git_artifact(&repo, &branch, Some(&base));
    assert_eq!(unpushed.commits_ahead, Some(1));
    assert_eq!(unpushed.branch_pushed, Some(false));
    assert_eq!(unpushed.pr_open, None, "git says nothing about the forge");

    let tip = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["update-ref", &format!("refs/remotes/origin/{branch}"), &tip]);
    let pushed = git_artifact(&repo, &branch, Some(&base));
    assert_eq!(pushed.branch_pushed, Some(true));

    git(&repo, &["commit", "-q", "--allow-empty", "-m", "more"]);
    let ahead_of_push = git_artifact(&repo, &branch, Some(&base));
    assert_eq!(ahead_of_push.commits_ahead, Some(2));
    assert_eq!(
        ahead_of_push.branch_pushed,
        Some(false),
        "the tip the step left is not the one on the remote"
    );

    let no_base = git_artifact(&repo, &branch, Some(""));
    assert_eq!(no_base.commits_ahead, None, "no base, no count");
    assert_eq!(no_base.branch_pushed, Some(false));

    assert_eq!(
        git_artifact(&repo, &issue_branch(9), Some(&base)),
        ArtifactFacts::default(),
        "no such branch"
    );
    assert_eq!(
        git_artifact(&dir.path().join("missing"), &branch, Some(&base)),
        ArtifactFacts::default(),
        "no worktree"
    );
}

/// The forge's "no PR" is an answer; anything else that is not a PR line is
/// no answer, so a failed read never reads as a closed or absent PR.
#[test]
fn the_pr_read_distinguishes_no_pr_from_no_answer() {
    assert_eq!(pr_read_of("none"), Some(PrRead::None));
    assert_eq!(
        pr_read_of(" 412 open\n"),
        Some(PrRead::Pr {
            number: 412,
            open: true
        })
    );
    assert_eq!(
        pr_read_of("412 closed"),
        Some(PrRead::Pr {
            number: 412,
            open: false
        })
    );
    for no_answer in ["", "\n", "garbage", "412", "412 merged", "x open"] {
        assert_eq!(pr_read_of(no_answer), None, "{no_answer:?}");
    }
    assert_eq!(PrRead::None.number(), None);
    assert!(!PrRead::None.open());
    let pr = PrRead::Pr {
        number: 412,
        open: true,
    };
    assert_eq!(pr.number(), Some(412));
    assert!(pr.open());
    assert!(!PrRead::Pr {
        number: 412,
        open: false
    }
    .open());
}

/// The launch's model rides the close; its effort fills only a close that
/// carries none; a launch that named neither adds nothing.
#[test]
fn launch_attributes_name_the_model_and_fill_only_a_missing_effort() {
    let launch = LaunchFacts {
        model: Some("glm-5.4".into()),
        effort: Some("high".into()),
    };
    assert_eq!(
        launch_attributes(&launch, &TraceAttributes::new()),
        TraceAttributes::from([
            ("loom.model".to_owned(), "glm-5.4".to_owned()),
            ("loom.effort".to_owned(), "high".to_owned()),
        ])
    );
    let configured = TraceAttributes::from([("loom.effort".to_owned(), "low".to_owned())]);
    assert_eq!(
        launch_attributes(&launch, &configured),
        TraceAttributes::from([("loom.model".to_owned(), "glm-5.4".to_owned())]),
        "the close's own effort is not overridden"
    );
    assert!(launch_attributes(&LaunchFacts::default(), &TraceAttributes::new()).is_empty());
    let blank = LaunchFacts {
        model: Some("  ".into()),
        effort: Some(String::new()),
    };
    assert!(launch_attributes(&blank, &TraceAttributes::new()).is_empty());
}

fn traced(root: &Path) {
    std::fs::create_dir_all(root.join(".loom")).unwrap();
    std::fs::write(
        root.join(".loom/config.json"),
        r#"{"observability":{"enabled":true,"exporter":"otlp","endpoint":"http://127.0.0.1:4318"}}"#,
    )
    .unwrap();
}

/// An OpenCode launch: the registry configured no model (the model profile
/// resolves it), and the launcher stamped the resolved pair on its
/// `loom.runtime.run` span exactly as `worker_spawn` does. The journal hands
/// that pair to the step's close.
#[test]
fn the_journal_hands_an_opencode_launchs_model_and_effort_to_the_close() {
    let dir = tempfile::tempdir().unwrap();
    traced(dir.path());
    let sweep_id = "step-builder-5-1";
    let sweep = lifecycle::begin(
        dir.path(),
        sweep_id,
        SpanName::Sweep,
        lifecycle::attributes(&[("loom.sweep_id", sweep_id)]),
    )
    .unwrap();
    let run = sweep
        .child(
            SpanName::RuntimeRun,
            lifecycle::attributes(&[
                ("loom.runtime", "opencode"),
                (role_model::MODEL, "glm-5.4"),
                (role_model::EFFORT, "high"),
            ]),
        )
        .unwrap();
    drop(run);
    drop(sweep);
    let journal = Journal::for_context(&TraceStore::new(dir.path()).path(dir.path(), sweep_id));
    assert_eq!(
        journal.launch_facts().unwrap(),
        Some(LaunchFacts {
            model: Some("glm-5.4".into()),
            effort: Some("high".into()),
        })
    );
    let close =
        launch_attributes(&journal.launch_facts().unwrap().unwrap(), &TraceAttributes::new());
    assert_eq!(close["loom.model"], "glm-5.4");
    assert_eq!(close["loom.effort"], "high");
}

/// Two launches in one trace that disagree name no model, a run that names
/// no effort does not contradict the one that does, and a journal that does
/// not exist is no answer — and never creates one.
#[test]
fn runs_that_disagree_name_nothing_and_a_missing_journal_stays_missing() {
    let facts = |stamps: &[(&'static str, &'static str)]| {
        let records: Vec<SpanRecord> = stamps
            .iter()
            .map(|(model, effort)| {
                let mut record = SpanRecord {
                    context: crate::telemetry::trace::TraceContext::root(true),
                    parent_span_id: None,
                    name: SpanName::RuntimeRun,
                    started_at: chrono::Utc::now(),
                    ended_at: chrono::Utc::now(),
                    status: crate::telemetry::trace::SpanStatus::Ok,
                    attributes: TraceAttributes::new(),
                    events: vec![],
                    links: vec![],
                };
                record
                    .attributes
                    .insert(role_model::MODEL.into(), (*model).into());
                record
                    .attributes
                    .insert(role_model::EFFORT.into(), (*effort).into());
                record
            })
            .collect();
        role_model::launch_facts(records.iter())
    };
    assert_eq!(
        facts(&[("glm-5.4", "high"), ("glm-5.4", "")]),
        LaunchFacts {
            model: Some("glm-5.4".into()),
            effort: Some("high".into())
        }
    );
    assert_eq!(
        facts(&[("glm-5.4", "high"), ("opus", "high")]),
        LaunchFacts {
            model: None,
            effort: Some("high".into())
        }
    );
    assert!(facts(&[("", "")]).is_empty());

    let dir = tempfile::tempdir().unwrap();
    let path = TraceStore::new(dir.path()).path(dir.path(), "step-builder-5-1");
    assert!(!path.exists());
    assert_eq!(Journal::for_context(&path).launch_facts().unwrap(), None);
    assert!(!path.exists(), "a read never creates a journal");
}

/// The terminal record is read from the step's own dispatch section; an
/// unreadable log or a section without one names no cause.
#[test]
fn the_terminal_category_comes_from_the_steps_own_dispatch_section() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step-builder-5.log");
    assert_eq!(terminal_category(&log, "step-builder-5-1"), None);
    let header = crate::sweep_registry::DISPATCH_HEADER_MARKER;
    std::fs::write(
        &log,
        format!(
            "{header} role=builder sweep_id=step-builder-5-1\n\
             # LOOM_TERMINAL_RESULT v=1 provider=codex account=a category=RECOVERABLE exit_code=1\n"
        ),
    )
    .unwrap();
    assert_eq!(
        terminal_category(&log, "step-builder-5-1"),
        Some(Terminal::Recoverable),
        "the adapter's own record is the evidence"
    );
    let mut evidence = evidence();
    evidence.terminal = terminal_category(&log, "step-builder-5-1");
    assert_eq!(failure_category(&evidence), category::PROVIDER_ERROR);
    assert_eq!(terminal_category(&log, "step-builder-5-2"), None, "another dispatch's section");
}

#[test]
fn stderr_tail_extracts_diagnostic_scrubs_secrets_bounds_bytes_and_skips_stdout_events() {
    use crate::telemetry::kinds::step_stderr::{extract_stderr_tail, MAX_STDERR_TAIL_BYTES};

    let preamble_only = "loom_locate_daemon_bin: resolved /usr/local/bin/loom-daemon\n\
                         spawn-worker: runtime=opencode (from global-environment)\n\
                         # LOOM_RUNTIME_RESOLVED runtime=opencode\n\
                         # LOOM_LAUNCH {\"schema\":1,\"runtime\":\"opencode\",\"model\":\"glm-5.4\"}\n\
                         # LOOM_CLI_START runtime=opencode\n\
                         {\"type\":\"step_start\",\"sessionID\":\"ses_1\"}\n\
                         {\"type\":\"tool_use\",\"part\":{\"state\":{\"output\":\"SECRET_TOOL_RESULT_99\"}}}\n\
                         {\"type\":\"tool_use\",\"truncated_mid_write\":\"SECRET_CUTOFF_77\n";
    assert_eq!(extract_stderr_tail(preamble_only), None);

    let gh_tok = concat!("ghp", "_LOOMFIXTUREAAAAAAAAAAAAAAAAAAAAAAAA");
    let ant_key = concat!("sk-ant", "-api03-LOOMFIXTUREAAAAAAAAAAAA");
    let filler = "diag-line: transient retry before final error\n".repeat(70);
    let section = format!(
        "{preamble_only}\
         {filler}\
         {{\"type\":\"error\",\"sessionID\":\"ses_1\",\"error\":{{\"name\":\"APIError\",\"data\":{{\"message\":\"upstream 502 with {gh_tok}\"}}}}}}\n\
         \u{1b}[31mfatal: auth failed for {ant_key}\u{1b}[0m\n"
    );
    let (tail, truncated) = extract_stderr_tail(&section).expect("diagnostic stderr present");
    assert!(tail.len() <= MAX_STDERR_TAIL_BYTES, "len={}", tail.len());
    assert!(truncated > 0, "filler pushed raw diagnostic past 2,000 bytes");
    assert!(tail.contains("APIError: upstream 502 with [REDACTED:github-token]"), "{tail}");
    assert!(tail.contains("fatal: auth failed for [REDACTED:anthropic-key]"), "{tail}");
    assert!(!tail.contains(gh_tok), "raw github token leaked");
    assert!(!tail.contains(ant_key), "raw anthropic key leaked");
    assert!(!tail.contains("SECRET_TOOL_RESULT_99"), "stdout tool_use leaked");
    assert!(!tail.contains("SECRET_CUTOFF_77"), "truncated stdout json leaked");
    assert!(!tail.contains("\u{1b}"), "ANSI escapes stripped");
}

#[test]
fn usage_close_attributes_distinguishes_measured_zero_priced_unpriced_and_missing() {
    use crate::observability::runtime_usage::cost::{Pricing, PLAN_CREDITS_ESTIMATE_KEY, UNPRICED};
    use crate::observability::runtime_usage::missing::UsageMissing;
    use crate::script_helpers::sweep_experiment::ModelUsageTotals;

    let pricing = Pricing::with(None);
    let row = |model: &str, input: i64, output: i64| ModelUsageTotals {
        model: model.into(),
        input,
        output,
        ..ModelUsageTotals::default()
    };

    // Measured zero on a priced model: `"0"` tokens and `"0.000000"` USD.
    let zero = usage_close_attributes(
        Some(&[row("claude-opus-4-6", 0, 0)]),
        None,
        Some("claude"),
        &pricing,
    );
    assert_eq!(zero["loom.tokens.total"], "0");
    assert_eq!(zero["loom.cost.usd_estimate"], "0.000000");
    assert_eq!(zero["loom.pricing.source"], "compiled");
    assert!(!zero.contains_key("loom.usage.missing_reason"));

    // Codex zero cache-write is omitted rather than `"0"` (#14166).
    let codex = usage_close_attributes(
        Some(&[row("gpt-5-codex", 500, 100)]),
        None,
        Some("codex"),
        &pricing,
    );
    assert_eq!(codex["loom.tokens.total"], "600");
    assert!(!codex.contains_key("loom.tokens.cache_write"));

    // Unpriced model with tokens (`glm-5.4` has Z.ai credit weights and no USD rate):
    // `loom.pricing.source=unpriced`, no USD estimate, plan credits present.
    let glm = usage_close_attributes(
        Some(&[row("glm-5.4", 1000, 200)]),
        None,
        Some("opencode"),
        &pricing,
    );
    assert_eq!(glm["loom.tokens.total"], "1200");
    assert_eq!(glm["loom.pricing.source"], UNPRICED);
    assert!(!glm.contains_key("loom.cost.usd_estimate"));
    assert!(glm.contains_key(PLAN_CREDITS_ESTIMATE_KEY));

    // Missing usage: no token or cost attributes, only `loom.usage.missing_reason`.
    let missing = usage_close_attributes(
        None,
        Some(UsageMissing::StoreUnreadable),
        Some("opencode"),
        &pricing,
    );
    assert_eq!(missing["loom.usage.missing_reason"], "store_unreadable");
    assert!(!missing.contains_key("loom.tokens.total"));
    assert!(!missing.contains_key("loom.cost.usd_estimate"));
}
