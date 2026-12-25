//! Test-only gate for the `(warn-only)` contract of `ci-daily.yml`'s Rust beta
//! job (#17812).
//!
//! The exact-head all-CI gate refuses on any red check, required or not
//! (#10485), so a warn-only job must not report one for what it measures. A
//! job-level `continue-on-error` does not see to that: the job still concludes
//! `failure`. The contract is structural instead — the measurement step is
//! tolerated at step level, and a following `always()` step turns its outcome
//! into a warning — and is checked twice: against the parsed workflow, and by
//! running the exact scripts it ships (read from its `run:` blocks, never a
//! copy) the way Actions runs them (`bash -e`), with `cargo` and `rustc`
//! stubbed.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::merge_group_ci::yaml::{self, Node};

const WORKFLOW: &str = ".github/workflows/ci-daily.yml";
const JOB: &str = "beta-toolchain";
const REPORT_JOB: &str = "report";
const MEASURE_STEP: &str = "Build and test on beta";
const REPORT_STEP: &str = "Report the beta result (warn-only)";
const OUTCOME_EXPR: &str = "${{ steps.beta.outcome }}";
const SUFFIX: &str = "(warn-only)";
const JOB_NAME: &str = "Upcoming Toolchain: Rust beta (warn-only)";

/// The test the beta toolchain failed on 2026-12-24 (runs 51611828279 and
/// 51641701258), as nextest's status line names it.
const FAILING_TEST: &str = "generated_artifact::build_tree::tests::a_root_the_pinned_cargo_built_passes_the_proof_with_nothing_removed";
const STUB_RUSTC: &str = "rustc 1.102.0-beta.2 (stub)";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn workflow() -> Node {
    let src = std::fs::read_to_string(repo_root().join(WORKFLOW)).unwrap();
    yaml::parse(&src).unwrap_or_else(|e| panic!("{WORKFLOW} did not parse: {e}"))
}

fn at<'a>(node: &'a Node, path: &[&str]) -> &'a Node {
    path.iter().fold(node, |n, key| {
        n.get(key)
            .unwrap_or_else(|| panic!("{}: missing {}", WORKFLOW, path.join(".")))
    })
}

fn scalar<'a>(node: &'a Node, key: &str) -> Option<&'a str> {
    node.get(key).and_then(Node::as_str)
}

fn steps(job: &Node) -> &[Node] {
    at(job, &["steps"]).items()
}

fn step_index(job: &Node, name: &str) -> usize {
    steps(job)
        .iter()
        .position(|step| scalar(step, "name") == Some(name))
        .unwrap_or_else(|| panic!("{WORKFLOW}: has no `{name}` step"))
}

fn step<'a>(job: &'a Node, name: &str) -> &'a Node {
    &steps(job)[step_index(job, name)]
}

/// A step's `env:` block as the child process receives it.
fn step_env(step: &Node) -> Vec<(&str, &str)> {
    step.get("env")
        .map_or(&[][..], Node::entries)
        .iter()
        .map(|e| (e.key.as_str(), e.value.as_str().unwrap_or("")))
        .collect()
}

/// What GitHub does when a step exits non-zero: the step fails the job unless
/// it says `continue-on-error: true`.
fn fails_the_job(step: &Node) -> bool {
    scalar(step, "continue-on-error") != Some("true")
}

/// The lines between a summary's code fences.
fn code_block(summary: &str) -> Vec<String> {
    let (_, rest) = summary
        .split_once("```\n")
        .unwrap_or_else(|| panic!("no code block in the summary: {summary}"));
    rest.split_once("```")
        .unwrap_or_else(|| panic!("unterminated code block in the summary: {summary}"))
        .0
        .lines()
        .map(str::to_string)
        .collect()
}

/// What the report step printed to the log (its `::warning::` lands there)
/// and appended to the step summary.
struct Reported {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    summary: String,
}

/// One simulated job: `cargo` and `rustc` are stubs first on `PATH`;
/// `RUNNER_TEMP` and `GITHUB_STEP_SUMMARY` live in a temp dir.
struct Sim {
    dir: tempfile::TempDir,
    cargo_fails_at: String,
}

impl Sim {
    /// `cargo_fails_at`: `build`, `nextest`, or anything else to let both pass.
    fn new(cargo_fails_at: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        crate::exec_test_support::write_executable(
            &dir.path().join("bin").join("cargo"),
            format!(
                r#"#!/bin/bash
case "$1" in
  build)
    echo "   Compiling loom-daemon v1.0.0 (/runner/work/loom/loom-daemon)"
    if [ "$CARGO_FAILS_AT" = build ]; then
      echo "error[E0432]: unresolved import \`crate::gone\`" >&2
      exit 101
    fi
    ;;
  nextest)
    echo "    Starting 26623 tests across 202 binaries (290 tests skipped)"
    echo "        FAIL [   0.199s] ( 8405/26623) loom-daemon {FAILING_TEST}"
    echo "    thread '{FAILING_TEST}' (218896) panicked at loom-daemon/src/generated_artifact/build_tree_tests.rs:1077:9:" >&2
    echo "    assertion `left == right` failed: after `cargo build --offline`" >&2
    echo "    Summary [1419.489s] 26623 tests run: 26622 passed (6 slow, 10 leaky), 1 failed, 290 skipped"
    echo "        FAIL [   0.199s] loom-daemon {FAILING_TEST}"
    echo "    thread '{FAILING_TEST}' (218896) panicked at loom-daemon/src/generated_artifact/build_tree_tests.rs:1077:9:" >&2
    echo "    assertion `left == right` failed: after `cargo build --offline`" >&2
    echo "error: test run failed" >&2
    if [ "$CARGO_FAILS_AT" = nextest ]; then exit 100; fi
    ;;
  *) exit 3 ;;
esac
exit 0
"#,
            ),
        );
        crate::exec_test_support::write_executable(
            &dir.path().join("bin").join("rustc"),
            format!("#!/bin/sh\necho \"{STUB_RUSTC}\"\n"),
        );
        Self {
            dir,
            cargo_fails_at: cargo_fails_at.to_string(),
        }
    }

    /// Runs `script` under the step's own `env:` block, as the default Linux
    /// shell of a `run:` step does.
    fn run_step(&self, script: &str, env: &[(&str, &str)]) -> Output {
        let file = self.dir.path().join("script.sh");
        std::fs::write(&file, script).unwrap();
        let mut cmd = Command::new("bash");
        cmd.arg("-e").arg(&file);
        cmd.env(
            "PATH",
            format!(
                "{}:{}",
                self.dir.path().join("bin").display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        );
        cmd.env("RUNNER_TEMP", self.dir.path());
        cmd.env("GITHUB_STEP_SUMMARY", self.dir.path().join("summary.md"));
        cmd.env("CARGO_FAILS_AT", &self.cargo_fails_at);
        for (key, value) in env {
            cmd.env(key, value);
        }
        cmd.output().expect("running bash")
    }

    /// The exit code of the step named `name`, or `None` when the workflow has
    /// no such `run:` step.
    fn step_code(&self, name: &str) -> Option<i32> {
        let wf = workflow();
        let step = step(at(&wf, &["jobs", JOB]), name);
        let env = step_env(step);
        self.run_step(scalar(step, "run")?, &env).status.code()
    }

    /// The measurement step's exit code: non-zero is the `failure` outcome
    /// the report step reads.
    fn measure(&self) -> Option<i32> {
        self.step_code(MEASURE_STEP)
    }

    /// The report step as the job runs it after a measurement that ended in
    /// `outcome`.
    fn report(&self, outcome: &str) -> Reported {
        let wf = workflow();
        let step = step(at(&wf, &["jobs", JOB]), REPORT_STEP);
        let env = step_env(step);
        let script = scalar(step, "run").expect("the report step has a `run`");
        assert_eq!(
            script.matches(OUTCOME_EXPR).count(),
            1,
            "the report must read the measurement's outcome exactly once: {script}"
        );
        let script = script.replacen(OUTCOME_EXPR, outcome, 1);
        let out = self.run_step(&script, &env);
        Reported {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            summary: std::fs::read_to_string(self.dir.path().join("summary.md"))
                .unwrap_or_default(),
        }
    }
}

fn warnings(reported: &Reported) -> Vec<&str> {
    reported
        .stdout
        .lines()
        .filter(|line| line.starts_with("::warning::"))
        .collect()
}

#[test]
fn only_the_measurement_is_tolerated_and_the_report_runs_after_it() {
    let wf = workflow();
    let job = at(&wf, &["jobs", JOB]);
    assert_eq!(scalar(job, "name"), Some(JOB_NAME));
    assert!(JOB_NAME.ends_with(SUFFIX), "the reporter keys on the suffix");

    let measure = step(job, MEASURE_STEP);
    assert_eq!(
        scalar(measure, "id"),
        Some("beta"),
        "the report step reads `steps.beta.outcome`"
    );
    let run = scalar(measure, "run").unwrap();
    assert!(
        run.contains("cargo build --workspace --all-targets")
            && run.contains("cargo nextest run --workspace --profile ci"),
        "the measurement stays the full build and test run: {run}"
    );
    assert!(
        !fails_the_job(measure),
        "a failing measurement must not fail the job: the all-CI gate refuses any red check, required or not (#10485)"
    );

    let report = step(job, REPORT_STEP);
    assert_eq!(
        scalar(report, "if"),
        Some("always()"),
        "the report must run after the tolerated failure"
    );
    assert!(scalar(report, "run")
        .unwrap()
        .contains("steps.beta.outcome"));

    let measured_at = step_index(job, MEASURE_STEP);
    assert!(measured_at < step_index(job, REPORT_STEP));
    for (i, other) in steps(job).iter().enumerate() {
        if i != measured_at {
            assert!(
                fails_the_job(other),
                "step {i} is not the measurement: a failure there is a defect in this workflow or an infrastructure failure a rerun clears, and must stay red"
            );
        }
    }
}

#[test]
fn the_reporter_skips_the_job_by_its_suffix() {
    let wf = workflow();
    let scripts: Vec<&str> = at(&wf, &["jobs", REPORT_JOB, "steps"])
        .items()
        .iter()
        .filter_map(|step| scalar(step, "run"))
        .collect();
    assert!(
        scripts.iter().any(|run| run.contains(r#"*"(warn-only)")"#)),
        "the Daily Failure Report must skip `(warn-only)` jobs by name"
    );
}

#[test]
fn a_failed_build_or_test_run_fails_the_measurement_step_only() {
    for (fails_at, code) in [("build", 101), ("nextest", 100)] {
        let sim = Sim::new(fails_at);
        assert_eq!(
            sim.measure(),
            Some(code),
            "a failing `cargo {fails_at}` must exit the step non-zero although every command feeds `tee`"
        );
        let reported = sim.report("failure");
        assert_eq!(
            reported.code,
            Some(0),
            "`cargo {fails_at}`: the report step must not fail the job; stderr: {}",
            reported.stderr
        );
    }
}

#[test]
fn a_failed_test_run_is_reported_as_a_warning_naming_the_failure() {
    let sim = Sim::new("nextest");
    assert_eq!(sim.measure(), Some(100));
    let reported = sim.report("failure");
    assert_eq!(reported.code, Some(0));
    assert!(reported.stderr.is_empty(), "{}", reported.stderr);
    assert!(
        !reported.stdout.contains("::error"),
        "a warn-only finding is never an error annotation: {}",
        reported.stdout
    );
    let lines = warnings(&reported);
    assert_eq!(lines.len(), 1, "{}", reported.stdout);
    for named in [JOB_NAME, STUB_RUSTC, "build or test failed"] {
        assert!(lines[0].contains(named), "the warning must name `{named}`: {}", lines[0]);
    }
    assert!(
        reported
            .summary
            .contains(&format!("Build or test failed on {STUB_RUSTC}.")),
        "{}",
        reported.summary
    );
    assert_eq!(code_block(&reported.summary), vec![
        format!("        FAIL [   0.199s] ( 8405/26623) loom-daemon {FAILING_TEST}"),
        format!(
            "    thread '{FAILING_TEST}' (218896) panicked at loom-daemon/src/generated_artifact/build_tree_tests.rs:1077:9:"
        ),
        "error: test run failed".to_string(),
    ]);
}

#[test]
fn a_failed_build_is_reported_with_its_compile_error() {
    let sim = Sim::new("build");
    assert_eq!(sim.measure(), Some(101));
    let reported = sim.report("failure");
    assert_eq!(reported.code, Some(0));
    assert_eq!(warnings(&reported).len(), 1, "{}", reported.stdout);
    assert_eq!(
        code_block(&reported.summary),
        vec!["error[E0432]: unresolved import `crate::gone`".to_string()]
    );
}

#[test]
fn a_passing_measurement_is_reported_as_passing_without_a_warning() {
    let sim = Sim::new("");
    assert_eq!(sim.measure(), Some(0));
    let reported = sim.report("success");
    assert_eq!(reported.code, Some(0));
    assert!(warnings(&reported).is_empty(), "{}", reported.stdout);
    assert!(
        reported
            .summary
            .contains(&format!("Build and tests passed on {STUB_RUSTC}.")),
        "{}",
        reported.summary
    );
}

#[test]
fn an_unmeasured_run_says_so_and_adds_no_warning() {
    for outcome in ["skipped", "cancelled"] {
        let sim = Sim::new("");
        let reported = sim.report(outcome);
        assert_eq!(reported.code, Some(0), "{outcome}");
        assert!(warnings(&reported).is_empty(), "{outcome}: {}", reported.stdout);
        assert!(
            reported
                .summary
                .contains(&format!("Not measured: the {MEASURE_STEP} step was {outcome}.")),
            "{outcome}: {}",
            reported.summary
        );
    }
}
