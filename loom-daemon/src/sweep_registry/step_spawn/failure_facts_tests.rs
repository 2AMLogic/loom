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
        launch_rejection: None,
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
    push(category::SANDBOX_REFUSAL, &|e| {
        e.launch_rejection = Some("preflight_containment")
    });
    push(category::SANDBOX_REFUSAL, &|e| {
        e.launch_rejection = Some("preflight_egress_proxy")
    });
    push(category::PROVIDER_ERROR, &|e| e.launch_rejection = Some("preflight_credential"));
    for reason in [
        "preflight_profile_selection_model",
        "preflight_runner_missing",
        "preflight_log_write",
        "preflight_rejected",
        "preflight_a_stage_this_build_does_not_know",
    ] {
        push(category::LAUNCH_ERROR, &move |e| e.launch_rejection = Some(reason));
    }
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
    let bare = dir.path().join("origin.git");
    git(dir.path(), &["init", "-q", "--bare", bare.to_str().unwrap()]);
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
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

    let tip = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["push", "-q", "origin", &format!("HEAD:refs/heads/{branch}")]);
    assert_eq!(
        git_artifact(&repo, &branch, Some(&base)).branch_pushed,
        Some(true),
        "a push from the checkout moves its mapped tracking ref"
    );
    assert_eq!(git(&repo, &["rev-parse", &format!("refs/remotes/origin/{branch}")]), tip);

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

/// Review fixture (#16771): a fetch narrowed to `main` does not map the
/// issue branch, so a push that reached the remote leaves no tracking ref.
/// The local refs cannot say the branch is unpushed, so the fact is unknown.
#[test]
fn a_tracking_ref_the_fetch_does_not_map_says_nothing_about_the_remote() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
    let bare = dir.path().join("origin.git");
    git(dir.path(), &["init", "-q", "--bare", bare.to_str().unwrap()]);
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(
        &repo,
        &[
            "config",
            "remote.origin.fetch",
            "+refs/heads/main:refs/remotes/origin/main",
        ],
    );
    let base = git(&repo, &["rev-parse", "HEAD"]);
    let branch = issue_branch(7);
    git(&repo, &["checkout", "-q", "-b", &branch]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "work"]);
    git(&repo, &["push", "-q", "origin", &branch]);
    assert_eq!(
        git(&bare, &["rev-parse", &format!("refs/heads/{branch}")]),
        git(&repo, &["rev-parse", "HEAD"]),
        "the remote holds the local tip"
    );
    let facts = git_artifact(&repo, &branch, Some(&base));
    assert_eq!(facts.commits_ahead, Some(1));
    assert_eq!(facts.branch_pushed, None, "unknown, never a false 'unpushed'");

    // No remote at all: nothing maps, nothing is established.
    let lone = dir.path().join("lone");
    std::fs::create_dir_all(&lone).unwrap();
    git(&lone, &["init", "-q", "-b", "main"]);
    git(&lone, &["commit", "-q", "--allow-empty", "-m", "base"]);
    git(&lone, &["checkout", "-q", "-b", &branch]);
    assert_eq!(git_artifact(&lone, &branch, None).branch_pushed, None);
}

/// The refspec match the pushed fact relies on: exact pairs, one `*` on each
/// side, forced specs, and no match for a narrowed or negative spec.
#[test]
fn fetch_maps_reads_exact_and_glob_refspecs() {
    let src = "refs/heads/feature/issue-7";
    let dst = "refs/remotes/origin/feature/issue-7";
    assert!(fetch_maps("+refs/heads/*:refs/remotes/origin/*", src, dst));
    assert!(fetch_maps("refs/heads/feature/*:refs/remotes/origin/feature/*", src, dst));
    let several = "+refs/heads/main:refs/remotes/origin/main\n\
                   +refs/heads/feature/issue-7:refs/remotes/origin/feature/issue-7";
    assert!(fetch_maps(several, src, dst));
    assert!(!fetch_maps("+refs/heads/main:refs/remotes/origin/main", src, dst));
    assert!(!fetch_maps("+refs/heads/*:refs/remotes/upstream/*", src, dst));
    assert!(!fetch_maps("^refs/heads/feature/*", src, dst));
    assert!(!fetch_maps("", src, dst));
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

/// The launch's model and effort ride the close — the run's effort replaces
/// the dispatch's on it — and a launch that named neither adds nothing.
#[test]
fn launch_attributes_name_the_model_and_effort_that_ran() {
    let launch = LaunchFacts {
        model: Some("glm-5.4".into()),
        effort: Some("high".into()),
        ..LaunchFacts::default()
    };
    let expected = TraceAttributes::from([
        ("loom.model".to_owned(), "glm-5.4".to_owned()),
        ("loom.effort".to_owned(), "high".to_owned()),
    ]);
    assert_eq!(launch_attributes(&launch), expected);
    let mut close = TraceAttributes::from([("loom.effort".to_owned(), "low".to_owned())]);
    close.extend(launch_attributes(&launch));
    assert_eq!(close["loom.effort"], "high", "the resolved effort replaces the dispatch's");
    assert!(launch_attributes(&LaunchFacts::default()).is_empty());
    let blank = LaunchFacts {
        model: Some("  ".into()),
        effort: Some(String::new()),
        ..LaunchFacts::default()
    };
    assert!(launch_attributes(&blank).is_empty());
}

/// The `# LOOM_LAUNCH` fallback fills a key no run span named, and never one
/// the run spans disagreed on: the header is one of the disputed launches.
#[test]
fn the_launch_header_fills_an_absent_key_but_never_settles_a_dispute() {
    let section = "# LOOM_LAUNCH {\"schema\":1,\"runtime\":\"opencode\",\"model\":\"glm-5.4\",\"effort\":\"low\"}\n";
    let absent = resolve_launch_facts(None, Some(section)).unwrap();
    assert_eq!(absent.model.as_deref(), Some("glm-5.4"));
    assert_eq!(absent.effort.as_deref(), Some("low"));

    let disputed = LaunchFacts {
        model: None,
        effort: Some("high".into()),
        model_disputed: true,
        effort_disputed: false,
    };
    let resolved = resolve_launch_facts(Some(disputed), Some(section)).unwrap();
    assert_eq!(resolved.model, None, "the dispute is preserved, not settled by the header");
    assert_eq!(resolved.effort.as_deref(), Some("high"), "the runs' own effort wins");
    assert!(!launch_attributes(&resolved).contains_key("loom.model"));

    let both = LaunchFacts {
        model_disputed: true,
        effort_disputed: true,
        ..LaunchFacts::default()
    };
    assert_eq!(resolve_launch_facts(Some(both), Some(section)), None);
    assert_eq!(resolve_launch_facts(None, None), None, "no section, no fallback");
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
            ..LaunchFacts::default()
        })
    );
    let close = launch_attributes(&journal.launch_facts().unwrap().unwrap());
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
            effort: Some("high".into()),
            ..LaunchFacts::default()
        }
    );
    assert_eq!(
        facts(&[("glm-5.4", "high"), ("opus", "high")]),
        LaunchFacts {
            model: None,
            effort: Some("high".into()),
            model_disputed: true,
            effort_disputed: false,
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
    let filler = "error: transient retry before the final failure\n".repeat(70);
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

    // A model absent from the rate card still reports the tokens it consumed.
    let unpriced = usage_close_attributes(
        Some(&[row("an-unpriced-fixture-model", 1000, 200)]),
        None,
        Some("opencode"),
        &pricing,
    );
    assert_eq!(unpriced["loom.tokens.total"], "1200");
    assert_eq!(unpriced["loom.pricing.source"], UNPRICED);
    assert!(!unpriced.contains_key("loom.cost.usd_estimate"));
    assert!(!unpriced.contains_key(PLAN_CREDITS_ESTIMATE_KEY));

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

/// #17686: what a failed Claude step leaves. The wrapper's `[ERROR]` lines
/// and the CLI's own two error shapes are diagnostics; the wrapper's `[INFO]`
/// and `[WARN]` lines, and prose that only mentions an error, are not.
#[test]
fn a_claude_wrapper_error_line_is_a_diagnostic_and_its_progress_lines_are_not() {
    use crate::telemetry::kinds::step_stderr::extract_stderr_tail;

    let ant_key = concat!("sk-ant", "-api03-LOOMFIXTUREAAAAAAAAAAAA");
    let progress = "# LOOM_CLI_START runtime=claude\n\
                    [2026-12-22T19:18:15Z] [INFO] Attempt 1/5: Starting Claude CLI\n\
                    [2026-12-22T19:18:16Z] [WARN] error: retrying in 60s\n\
                    The step hit an Execution error earlier; API Error: is what it printed.\n";
    assert_eq!(extract_stderr_tail(progress), None);

    let failed = format!(
        "{progress}\
         API Error: 529 overloaded\n\
         Execution error\n\
         [2026-12-22T19:18:17Z] [ERROR] Non-transient error detected with {ant_key}\n"
    );
    let (tail, truncated) = extract_stderr_tail(&failed).expect("the wrapper named an error");
    assert_eq!(
        tail,
        "API Error: 529 overloaded\nExecution error\n\
         [2026-12-22T19:18:17Z] [ERROR] Non-transient error detected with \
         [REDACTED:anthropic-key]"
    );
    assert_eq!(truncated, 0);
}

/// The shared log can only distinguish unframed plain text by its shape.
#[test]
fn ordinary_assistant_prose_is_dropped_outside_a_codex_block() {
    use crate::telemetry::kinds::step_stderr::extract_stderr_tail;

    let stdout_only = "# LOOM_RUNTIME_RESOLVED runtime=codex\n\
                       Synthetic final assistant reply\n\
                       I updated three files and the tests pass.\n";
    assert_eq!(extract_stderr_tail(stdout_only), None);

    let with_diagnostics = format!(
        "{stdout_only}\
         error[E0425]: cannot find value `x` in this scope\n\
         thread 'main' panicked at src/lib.rs:3:5\n\
         git: fatal: unable to access remote\n\
         Traceback (most recent call last):\n\
         Killed\n"
    );
    let (tail, _) = extract_stderr_tail(&with_diagnostics).unwrap();
    assert!(!tail.contains("Synthetic final assistant reply"), "{tail}");
    assert!(!tail.contains("tests pass"), "{tail}");
    for kept in [
        "error[E0425]: cannot find value",
        "thread 'main' panicked",
        "git: fatal: unable to access remote",
        "Traceback (most recent call last):",
        "Killed",
    ] {
        assert!(tail.contains(kept), "{kept} missing from {tail}");
    }
}

/// A Codex step: `codex exec` writes its banner and the `user` / `codex` /
/// `thinking` / `exec` blocks to stderr. Their contents — the prompt, the
/// assistant's text (even an `error:` it wrote), a command's output — are the
/// conversation. A diagnostic after the token summary is kept.
#[test]
fn a_codex_plain_text_transcript_yields_only_its_own_error_banner() {
    use crate::telemetry::kinds::step_stderr::extract_stderr_tail;

    let transcript = "OpenAI Codex v0.98.0 (research preview)\n\
                      --------\n\
                      workdir: /ws/issue-7\n\
                      model: gpt-5-codex\n\
                      session id: 0199a1b2-0000-7000-8000-000000000001\n\
                      --------\n\
                      user\n\
                      /loom:builder 7 -- error: this is the prompt, not a failure\n\
                      thinking\n\
                      **Planning** the fix\n\
                      exec\n\
                      bash -lc 'cargo test' in /ws/issue-7\n\
                      error: SECRET_COMMAND_OUTPUT_31\n\
                      codex\n\
                      error: the assistant quoting a compiler message\n\
                      Synthetic final assistant reply\n\
                      tokens used\n\
                      12,345\n\
                      ERROR: stream disconnected before completion\n";
    let (tail, truncated) = extract_stderr_tail(transcript).expect("the banner is a diagnostic");
    assert_eq!(tail, "ERROR: stream disconnected before completion");
    assert_eq!(truncated, 0);

    let quiet = transcript.replace("ERROR: stream disconnected before completion\n", "");
    assert_eq!(extract_stderr_tail(&quiet), None, "a clean transcript has no diagnostic");
}

#[test]
fn stderr_tail_ignores_diagnostic_lookalikes_inside_codex_blocks() {
    use crate::telemetry::kinds::step_stderr::extract_stderr_tail;

    for header in ["user", "[12:00] thinking", "codex", "exec"] {
        let section = format!(
            "{header}\n\
             ERROR: I could not finish the requested edit\n\
             error: here is more of my reply\n\
             ERROR tests/test_x.py::test_y - command output\n\
             {{\"type\":\"error\",\"message\":\"quoted command output\"}}\n"
        );
        assert_eq!(extract_stderr_tail(&section), None, "header {header}");
    }

    for count in ["", "1,,", "1,23", "the answer is 42"] {
        let incomplete = format!("codex\ntokens used\n{count}\nERROR: still in the reply");
        assert_eq!(extract_stderr_tail(&incomplete), None);
    }
}

/// Codex does not escape command output, so an `exec` block can print an
/// older session's `tokens used` trailer. Only the section's last trailer ends
/// a block (review comment 7903142408).
#[test]
fn stderr_tail_ignores_a_trailer_printed_inside_a_codex_block() {
    use crate::telemetry::kinds::step_stderr::extract_stderr_tail;

    let probe = "user\n\
                 /loom:doctor 7\n\
                 exec\n\
                 bash -lc 'cat .loom/logs/old.log' in /ws\n \
                 succeeded in 10ms:\n\
                 codex\n\
                 old reply\n\
                 tokens used\n\
                 4,321\n\
                 error: PROSE_FORGED_TRAILER_LEAK from the old log\n\
                 fatal: PROSE_FORGED_2\n\
                 codex\n\
                 I read the log.\n\
                 tokens used\n\
                 12,345\n";
    assert_eq!(extract_stderr_tail(probe), None);

    let (tail, _) = extract_stderr_tail(&format!("{probe}ERROR: stream disconnected GENUINE\n"))
        .expect("the banner after the last trailer is kept");
    assert_eq!(tail, "ERROR: stream disconnected GENUINE");

    // The printed log holds two older sessions, banners included.
    let nested = "OpenAI Codex v0.162.0\n\
                  user\n\
                  /loom:judge 9\n\
                  exec\n\
                  bash -lc 'cat .loom/logs/role-judge.log' in /ws\n\
                  OpenAI Codex v0.160.0\n\
                  codex\n\
                  tokens used\n\
                  1,000\n\
                  error: PROSE_FORGED_SESSION_ONE\n\
                  OpenAI Codex v0.161.0\n\
                  codex\n\
                  tokens used\n\
                  2,000\n\
                  fatal: PROSE_FORGED_SESSION_TWO\n\
                  codex\n\
                  Done.\n\
                  tokens used\n\
                  3,000\n\
                  ERROR: stream disconnected GENUINE\n";
    let (tail, _) = extract_stderr_tail(nested).expect("the genuine banner is kept");
    assert_eq!(tail, "ERROR: stream disconnected GENUINE");
}

#[test]
fn stderr_tail_keeps_a_utf8_suffix_when_the_raw_cut_splits_a_character() {
    use crate::telemetry::kinds::step_stderr::{extract_stderr_tail, MAX_STDERR_TAIL_BYTES};

    let line = format!("error: xxx{}\n", "é".repeat(100));
    let section = line.repeat(120);
    let diagnostics = section.trim_end();
    assert!(!diagnostics.is_char_boundary(diagnostics.len() - 16 * 1024));

    let (tail, dropped) = extract_stderr_tail(&section).unwrap();
    let start = diagnostics.ceil_char_boundary(diagnostics.len() - MAX_STDERR_TAIL_BYTES);
    assert_eq!(tail, &diagnostics[start..]);
    assert_eq!(dropped, start as u64);
}

#[test]
fn stderr_tail_omits_a_final_line_that_cannot_be_scrubbed_whole() {
    use crate::telemetry::kinds::step_stderr::{extract_stderr_tail, MAX_STDERR_TAIL_BYTES};

    let full_line = format!("error: {}", "z".repeat(16 * 1024 - "error: ".len()));
    let section = format!("fatal: first\n{full_line}");
    let (tail, dropped) = extract_stderr_tail(&section).unwrap();
    assert_eq!(tail, "z".repeat(MAX_STDERR_TAIL_BYTES));
    assert_eq!(dropped as usize, section.len() - tail.len());

    let oversized = format!("{section}z");
    let (tail, dropped) = extract_stderr_tail(&oversized).unwrap();
    assert_eq!(tail, "[oversized diagnostic line omitted]");
    assert_eq!(dropped, oversized.len() as u64);
}

/// The raw pre-scrub bound cuts on a line boundary, and a cut inside a
/// private-key block redacts what is left of that block, so key material
/// never reaches the record without its BEGIN marker to scrub against.
#[test]
fn a_private_key_cut_by_the_raw_bound_stays_redacted() {
    use crate::telemetry::kinds::step_stderr::extract_stderr_tail;

    let key_body = "MIIEowIBAAKCAQEAKEYMATERIALLOOMFIXTURE0123456789abcdefghij\\n".repeat(400);
    let summary = format!(
        "error: loaded -----BEGIN RSA PRIVATE KEY-----\\n{key_body}-----END RSA PRIVATE KEY-----\\nthen failed"
    );
    // One JSON error event whose message spans many lines once decoded.
    let section = format!(
        "{}\n",
        serde_json::json!({"type": "error", "error": {"message": serde_json::from_str::<String>(&format!("\"{summary}\"")).unwrap()}})
    );
    let (tail, _) = extract_stderr_tail(&section).expect("the error event is a diagnostic");
    assert!(!tail.contains("KEYMATERIALLOOMFIXTURE"), "key material leaked: {tail}");
    assert!(tail.contains("[REDACTED:private-key]"), "{tail}");
    assert!(tail.contains("then failed"), "text after the block survives: {tail}");

    // A block with no END after the cut: everything kept is the key.
    let open = format!(
        "{}\n",
        serde_json::json!({"type": "error", "error": {"message": serde_json::from_str::<String>(&format!("\"error: -----BEGIN PRIVATE KEY-----\\n{key_body}\"")).unwrap()}})
    );
    let (tail, _) = extract_stderr_tail(&open).unwrap();
    assert_eq!(tail, "[REDACTED:private-key]");
}

/// Review fixture (#16771): a zero-token row with no rate does not erase the
/// estimate a priced, token-bearing row carries — for USD and plan credits.
#[test]
fn a_zero_token_unpriced_model_does_not_erase_a_known_cost() {
    use crate::observability::runtime_usage::cost::Pricing;
    use crate::script_helpers::sweep_experiment::ModelUsageTotals;

    let pricing = Pricing::with(None);
    let row = |model: &str, input: i64| ModelUsageTotals {
        model: model.into(),
        input,
        ..ModelUsageTotals::default()
    };
    let priced = usage_close_attributes(
        Some(&[row("claude-opus-4-6", 1000)]),
        None,
        Some("claude"),
        &pricing,
    );
    let usd = priced["loom.cost.usd_estimate"].clone();
    assert_ne!(usd, "0.000000");
    let with_zero = usage_close_attributes(
        Some(&[
            row("claude-opus-4-6", 1000),
            row("an-unpriced-fixture-model", 0),
        ]),
        None,
        Some("claude"),
        &pricing,
    );
    assert_eq!(with_zero["loom.cost.usd_estimate"], usd, "the zero-token row costs nothing");
    assert_ne!(with_zero["loom.pricing.source"], UNPRICED);

    let glm =
        usage_close_attributes(Some(&[row("glm-5.4", 1000)]), None, Some("opencode"), &pricing);
    let credits = glm[PLAN_CREDITS_ESTIMATE_KEY].clone();
    let glm_with_zero = usage_close_attributes(
        Some(&[row("glm-5.4", 1000), row("an-uncredited-fixture-model", 0)]),
        None,
        Some("opencode"),
        &pricing,
    );
    assert_eq!(glm_with_zero[PLAN_CREDITS_ESTIMATE_KEY], credits);

    // A token-bearing unpriced row still withholds the estimate.
    let unpriced = usage_close_attributes(
        Some(&[
            row("claude-opus-4-6", 1000),
            row("an-unpriced-fixture-model", 5),
        ]),
        None,
        Some("claude"),
        &pricing,
    );
    assert!(!unpriced.contains_key("loom.cost.usd_estimate"));
    assert_eq!(unpriced["loom.pricing.source"], UNPRICED);
}

/// Review fixture (#16771): two dispatches of one item share its log. The
/// first used 100 input and 10 output tokens; the second failed before
/// reporting usage. Its read sees only its own section, so it inherits
/// nothing.
#[test]
fn a_failed_retry_never_inherits_an_earlier_attempts_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step-builder-42.log");
    let header = crate::sweep_registry::DISPATCH_HEADER_MARKER;
    let dispatch = |sweep_id: &str, stream: &str| {
        format!(
            "{header} 2026-12-02 sweep_id={sweep_id} item=42 step=builder ====\n\
             # LOOM_RUNTIME_RESOLVED runtime=agy\n\
             # LOOM_LAUNCH {{\"schema\":1,\"runtime\":\"agy\",\"model\":\"gemini-4-neon\"}}\n\
             {stream}"
        )
    };
    let first = format!(
        "{}\n{}\n",
        serde_json::json!({"event": "init", "init": {"model": "gemini-4-neon"}}),
        serde_json::json!({"event": "result", "result": {"status": "SUCCESS",
            "usage": {"input_tokens": 100, "output_tokens": 10, "total_tokens": 110}}}),
    );
    let text = format!(
        "{}{}",
        dispatch("step-builder-42-1", &first),
        dispatch("step-builder-42-2", "fatal: crashed before any result\n")
    );
    std::fs::write(&log, &text).unwrap();
    let window = (chrono::Utc::now(), chrono::Utc::now());
    let read = |sweep_id: &str| {
        let section = match crate::step_dispatch::outcome_ledger::dispatch_section(&text, sweep_id)
        {
            crate::step_dispatch::outcome_ledger::DispatchSection::Section(s) => Some(s),
            _ => None,
        };
        crate::role_tick_telemetry::read_step_usage(
            dir.path(),
            (42, false),
            sweep_id,
            &log,
            section,
            window,
            Some("agy"),
        )
        .expect("agy is a native store")
    };
    let earlier = read("step-builder-42-1");
    let rows = earlier.rows.expect("the first attempt's own counters");
    assert_eq!((rows[0].input, rows[0].output), (100, 10));

    let retry = read("step-builder-42-2");
    assert_eq!(retry.rows, None, "the retry reported nothing of its own");
    assert_eq!(retry.missing_reason, Some(UsageMissing::NoAttributableUsage));
    assert_eq!(retry.runtime_name.as_deref(), Some("agy"));

    // No section at all is no step log, never another dispatch's lines.
    let none = crate::role_tick_telemetry::read_step_usage(
        dir.path(),
        (42, false),
        "step-builder-42-3",
        &log,
        None,
        window,
        Some("agy"),
    )
    .unwrap();
    assert_eq!(none.missing_reason, Some(UsageMissing::NoStepLog));

    // A Claude step's usage is the detached capture's transcript walk.
    assert_eq!(
        crate::role_tick_telemetry::read_step_usage(
            dir.path(),
            (42, false),
            "step-builder-42-1",
            &log,
            None,
            window,
            Some("claude"),
        ),
        None
    );
}
