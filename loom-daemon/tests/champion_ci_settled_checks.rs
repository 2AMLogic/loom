//! Regression for #18135: Champion's `ci-green` criterion and `greenCi`
//! condition on a check run GitHub left at `status: in_progress` after it
//! finished.
//!
//! Runs the shipped reader (`read_ci_checks`) and both shipped decision
//! snippets from `champion-pr-merge.md` against the real
//! `loom-daemon forge settle-checks` and a synthetic forge. The fixture `gh`
//! answers `gh pr checks` the way `gh` does (a run that is not `completed`
//! is `pending`, whatever else it carries), so a finished run and a running
//! one reach the reader as the same `pending` row; only the raw check-run
//! read tells them apart.
//!
//! Both decisions read every reported check, so `build` blocks whether or
//! not the base branch requires it, and the base's required set is never
//! read here.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use serde_json::{json, Value};

const PROMPT: &str = include_str!("../../defaults/.claude/commands/loom/champion-pr-merge.md");
const SHA: &str = "b7a400d4b7a400d4b7a400d4b7a400d4b7a400d4";
const DONE_AT: &str = "2026-11-10T03:25:28Z";
const PENDING_BUILD: &str = r#"[{"bucket":"pending","name":"build"}]"#;

/// The fixture `gh`: the session's `gh pr checks` and the daemon's REST
/// reads (`LOOM_GH_BIN`). A read with no fixture file is a forge error.
const GH: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$CALLS"
if [ "$1 $2" = "pr checks" ]; then
  [ "$*" = "pr checks 7 --json bucket,name" ] || { echo "unexpected fixture call: $*" >&2; exit 64; }
  cat "$CASE/checks.out"
  cat "$CASE/checks.err" >&2
  exit "$(cat "$CASE/checks.rc")"
fi
url=""
for a in "$@"; do case "$a" in repos/*) url="$a" ;; esac; done
case "$url" in
  repos/o/r/pulls/7) f=pull ;;
  "repos/o/r/commits/$SHA/check-runs?per_page=100") f=runs ;;
  "repos/o/r/commits/$SHA/status?per_page=100") f=status ;;
  *) echo "unexpected fixture call: $*" >&2; exit 64 ;;
esac
if [ ! -f "$CASE/$f.json" ]; then
  printf 'HTTP/2.0 500 Internal Server Error\r\n\r\n{"message":"Server Error"}'
  echo 'gh: Server Error (HTTP 500)' >&2
  exit 1
fi
printf 'HTTP/2.0 200 OK\r\nEtag: W/"%s"\r\n\r\n' "$f"
cat "$CASE/$f.json"
"#;

/// Both decisions, each on its own fresh read, as Champion makes them.
const DECIDE: &str = r#"set -u
source "$FIXTURE/reader"
( source "$FIXTURE/ci-green" ) > "$CASE/ci-green.out" 2>&1
echo "rc=$?" >> "$CASE/ci-green.out"
PR_NUMBER=7
CONDITIONS_HOLD=1
source "$FIXTURE/green-ci"
echo "$CONDITIONS_HOLD" > "$CASE/green-ci.out"
"#;

fn write_file(path: &Path, body: &str, mode: u32) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// A raw check run.
fn run(name: &str, status: &str, conclusion: Option<&str>, completed_at: Option<&str>) -> Value {
    json!({"name": name, "status": status, "conclusion": conclusion,
           "started_at": "2026-11-10T03:20:00Z", "completed_at": completed_at,
           "details_url": format!("https://ci.invalid/{name}")})
}

/// A finished run GitHub left at `status: in_progress`.
fn stuck(name: &str, conclusion: &str) -> Value {
    run(name, "in_progress", Some(conclusion), Some(DONE_AT))
}

/// A complete check-runs document for `runs`.
fn check_runs(runs: &[Value]) -> Value {
    json!({"total_count": runs.len(), "check_runs": runs})
}

/// The rows `gh pr checks --json bucket,name` prints for these runs and
/// legacy statuses: the conclusion counts only for a `completed` run.
fn gh_rows(runs: &[Value], statuses: &[(&str, &str)]) -> String {
    let terminal = |state: &str| match state {
        "success" => "pass",
        "skipped" | "neutral" => "skipping",
        "failure" | "error" | "timed_out" | "action_required" => "fail",
        "cancelled" => "cancel",
        _ => "pending",
    };
    let mut rows: Vec<Value> = runs
        .iter()
        .map(|r| {
            let bucket = match r["status"].as_str() {
                Some("completed") => terminal(r["conclusion"].as_str().unwrap_or_default()),
                _ => "pending",
            };
            json!({"bucket": bucket, "name": r["name"]})
        })
        .collect();
    rows.extend(
        statuses
            .iter()
            .map(|(context, state)| json!({"bucket": terminal(state), "name": context})),
    );
    Value::Array(rows).to_string()
}

struct Forge {
    root: tempfile::TempDir,
    cases: usize,
    /// Leave the next case's legacy-status read failing with a forge error.
    no_status: bool,
}

struct Outcome {
    /// The `ci-green` block's output, then `rc=<exit status>`.
    ci_green: String,
    /// Whether the `greenCi` condition held.
    green_ci: bool,
    /// Every fixture `gh` call, one argv per line.
    calls: String,
}

impl Forge {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for dir in ["bin", "home", "tmp", "work"] {
            fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        write_file(&root.path().join("bin/gh"), GH, 0o700);

        // The shipped reader, with only its retry pause shortened.
        let (_, reader) = PROMPT.split_once("\nread_ci_checks() {\n").unwrap();
        let (reader, _) = reader.split_once("\n}\n").unwrap();
        assert!(
            reader.contains("forge settle-checks"),
            "the shipped reader settles pending rows"
        );
        assert_eq!(reader.matches("sleep 3").count(), 1);
        let reader = reader.replace("sleep 3", "sleep 0");
        fs::write(root.path().join("reader"), format!("read_ci_checks() {{\n{reader}\n}}\n"))
            .unwrap();

        // The `ci-green` criterion's decision, from its own read to its PASS.
        let (_, ci_green) = PROMPT.split_once("\nread_ci_checks <number>\n").unwrap();
        let last = "echo \"PASS: All CI checks passing\"\n";
        let (ci_green, _) = ci_green.split_once(last).unwrap();
        fs::write(root.path().join("ci-green"), format!("read_ci_checks 7\n{ci_green}{last}"))
            .unwrap();

        // The `greenCi` arm of the standing-authorization conditions.
        let (_, green_ci) = PROMPT.split_once("\n        greenCi)\n").unwrap();
        let (green_ci, _) = green_ci.split_once("\n          ;;\n").unwrap();
        assert!(green_ci.contains("read_ci_checks \"$PR_NUMBER\""));
        fs::write(root.path().join("green-ci"), green_ci).unwrap();

        Self {
            root,
            cases: 0,
            no_status: false,
        }
    }

    /// A PR at `SHA` whose head carries `runs` and `statuses`, with `gh pr
    /// checks` printing what `gh` prints for them.
    fn head(&mut self, runs: &[Value], statuses: &[(&str, &str)]) -> Outcome {
        let checks = gh_rows(runs, statuses);
        self.decide(&checks, "", 0, Some(check_runs(runs)), statuses)
    }

    /// [`Forge::decide`] over `checks_out`, with the legacy-status read
    /// failing with a forge error.
    fn decide_without_status(&mut self, checks_out: &str, runs: Value) -> Outcome {
        self.no_status = true;
        self.decide(checks_out, "", 0, Some(runs), &[])
    }

    /// Run both decisions with `gh pr checks` answering `checks_*` and the
    /// head's check-runs read answering `runs` (`None`: a forge error).
    fn decide(
        &mut self,
        checks_out: &str,
        checks_err: &str,
        checks_rc: i32,
        runs: Option<Value>,
        statuses: &[(&str, &str)],
    ) -> Outcome {
        self.cases += 1;
        let root = self.root.path();
        let case = root.join(format!("case-{}", self.cases));
        fs::create_dir_all(case.join("cache")).unwrap();
        fs::write(case.join("checks.out"), checks_out).unwrap();
        fs::write(case.join("checks.err"), checks_err).unwrap();
        fs::write(case.join("checks.rc"), checks_rc.to_string()).unwrap();
        let pull = json!({"number": 7, "head": {"ref": "feature/x", "sha": SHA},
                          "base": {"ref": "main"}});
        fs::write(case.join("pull.json"), pull.to_string()).unwrap();
        if let Some(runs) = runs {
            fs::write(case.join("runs.json"), runs.to_string()).unwrap();
        }
        let rows: Vec<Value> = statuses
            .iter()
            .map(|(context, state)| json!({"context": context, "state": state}))
            .collect();
        let status = json!({"state": "pending", "total_count": rows.len(), "statuses": rows});
        if !std::mem::take(&mut self.no_status) {
            fs::write(case.join("status.json"), status.to_string()).unwrap();
        }

        let path =
            format!("{}:{}", root.join("bin").display(), std::env::var("PATH").unwrap_or_default());
        let output = Command::new("bash")
            .args(["-c", DECIDE])
            .current_dir(root.join("work"))
            .env_clear()
            .env("PATH", path)
            .env("HOME", root.join("home"))
            .env("TMPDIR", root.join("tmp"))
            .env("LOOM_GH_BIN", root.join("bin/gh"))
            .env("LOOM_DAEMON_BIN", env!("CARGO_BIN_EXE_loom-daemon"))
            .env("LOOM_REPO", "o/r")
            .env("LOOM_FORGE_TYPE", "github")
            .env("LOOM_CONFIG_DEFAULTS_FILE", "")
            .env("LOOM_LISTING_CACHE_DIR", case.join("cache"))
            .env("FIXTURE", root)
            .env("CASE", &case)
            .env("CALLS", case.join("calls"))
            .env("SHA", SHA)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let read = |name: &str| fs::read_to_string(case.join(name)).unwrap_or_default();
        let calls = read("calls");
        assert!(!calls.contains("unexpected"), "{calls}");
        Outcome {
            ci_green: read("ci-green.out").trim_end().to_string(),
            green_ci: read("green-ci.out").trim() == "1",
            calls,
        }
    }
}

const PASS: &str = "PASS: All CI checks passing\nrc=0";

fn fail(names: &str) -> String {
    format!("FAIL: CI checks failing:\n{names}\nrc=1")
}

fn skip(names: &str) -> String {
    format!("SKIP: CI checks still running:\n{names}\nrc=1")
}

/// The issue's acceptance rows: `build` is the only check and stays at
/// `status: in_progress`; its completion evidence decides.
#[test]
fn a_check_left_in_progress_is_decided_by_its_completion_evidence() {
    let mut forge = Forge::new();

    // Finished and passed: both decisions are green.
    let done = [stuck("build", "success")];
    assert_eq!(gh_rows(&done, &[]), PENDING_BUILD, "gh itself still reports pending");
    let out = forge.head(&done, &[]);
    assert_eq!(out.ci_green, PASS);
    assert!(out.green_ci);

    // Finished and failed: named as failing, never deferred.
    let out = forge.head(&[stuck("build", "failure")], &[]);
    assert_eq!(out.ci_green, fail("build"));
    assert!(!out.green_ci);

    // A `completed_at` with no conclusion (null, then absent): unfinished.
    let mut absent = run("build", "in_progress", None, Some(DONE_AT));
    absent.as_object_mut().unwrap().remove("conclusion");
    for raw in [run("build", "in_progress", None, Some(DONE_AT)), absent] {
        assert_eq!(gh_rows(std::slice::from_ref(&raw), &[]), PENDING_BUILD);
        let out = forge.head(&[raw], &[]);
        assert_eq!(out.ci_green, skip("build"));
        assert!(!out.green_ci);
    }

    // A conclusion with no `completed_at` (null, then absent): unfinished.
    let mut absent = run("build", "in_progress", Some("success"), None);
    absent.as_object_mut().unwrap().remove("completed_at");
    for raw in [run("build", "in_progress", Some("success"), None), absent] {
        assert_eq!(gh_rows(std::slice::from_ref(&raw), &[]), PENDING_BUILD);
        let out = forge.head(&[raw], &[]);
        assert_eq!(out.ci_green, skip("build"));
        assert!(!out.green_ci);
    }

    // The same run at `status: completed` needs no second read at all.
    let out = forge.head(&[run("build", "completed", Some("success"), Some(DONE_AT))], &[]);
    assert_eq!(out.ci_green, PASS);
    assert!(out.green_ci);
    assert!(!out.calls.contains("api"), "{}", out.calls);
}

#[test]
fn a_settled_success_hides_no_pending_or_failing_check() {
    let mut forge = Forge::new();
    let build = stuck("build", "success");

    // Another check still running.
    let out = forge.head(&[build.clone(), run("lint", "in_progress", None, None)], &[]);
    assert_eq!(out.ci_green, skip("lint"));
    assert!(!out.green_ci);

    // Another check failed.
    let lint = run("lint", "completed", Some("failure"), Some(DONE_AT));
    let out = forge.head(&[build.clone(), lint], &[]);
    assert_eq!(out.ci_green, fail("lint"));
    assert!(!out.green_ci);

    // A legacy commit status still pending, then failed.
    let out = forge.head(std::slice::from_ref(&build), &[("ci/legacy", "pending")]);
    assert_eq!(out.ci_green, skip("ci/legacy"));
    assert!(!out.green_ci);
    let out = forge.head(std::slice::from_ref(&build), &[("ci/legacy", "failure")]);
    assert_eq!(out.ci_green, fail("ci/legacy"));
    assert!(!out.green_ci);

    // A pending legacy status that shares the run's name holds both rows.
    let out = forge.head(std::slice::from_ref(&build), &[("build", "pending")]);
    assert_eq!(out.ci_green, skip("build\nbuild"));
    assert!(!out.green_ci);

    // With every other check green, the settled success passes.
    let docs = run("docs", "completed", Some("skipped"), Some(DONE_AT));
    let out = forge.head(&[build, docs], &[("ci/legacy", "success")]);
    assert_eq!(out.ci_green, PASS);
    assert!(out.green_ci);
}

/// Champion's policy for a finished cancellation is unchanged: it blocks.
#[test]
fn a_finished_cancellation_left_in_progress_still_fails() {
    let mut forge = Forge::new();
    let out = forge.head(&[stuck("build", "cancelled")], &[]);
    assert_eq!(out.ci_green, fail("build"));
    assert!(!out.green_ci);
}

#[test]
fn unreadable_evidence_never_turns_a_pending_check_green() {
    let mut forge = Forge::new();

    // The raw check-run read fails: the row stands as `gh` reported it.
    let out = forge.decide(PENDING_BUILD, "", 0, None, &[]);
    assert_eq!(out.ci_green, skip("build"));
    assert!(!out.green_ci);
    assert!(out.calls.contains("check-runs"), "the read was attempted: {}", out.calls);

    // A read short of the forge's own count could hide a run still going.
    let short = json!({"total_count": 2, "check_runs": [stuck("build", "success")]});
    let out = forge.decide(PENDING_BUILD, "", 0, Some(short), &[]);
    assert_eq!(out.ci_green, skip("build"));
    assert!(!out.green_ci);

    // The legacy-status read is evidence too: with it unreadable, a pending
    // status of the same name cannot be ruled out.
    let complete = check_runs(&[stuck("build", "success")]);
    let out = forge.decide_without_status(PENDING_BUILD, complete);
    assert_eq!(out.ci_green, skip("build"));
    assert!(!out.green_ci);
}

#[test]
fn absent_checks_pass_ci_green_only_and_an_ambiguous_read_skips() {
    let mut forge = Forge::new();

    // Confirmed absence: `ci-green` passes, `greenCi` does not hold, and
    // nothing is settled.
    let none = "no checks reported on the 'feature/x' branch\n";
    let out = forge.decide("", none, 1, Some(check_runs(&[])), &[]);
    assert_eq!(out.ci_green, "PASS: No CI checks required\nrc=0");
    assert!(!out.green_ci);
    assert!(!out.calls.contains("api"), "{}", out.calls);

    // An ambiguous empty read: one retry per decision, then skip.
    let done = check_runs(&[stuck("build", "success")]);
    let out = forge.decide("", "unexpected EOF\n", 1, Some(done), &[]);
    assert!(
        out.ci_green
            .starts_with("SKIP: gh pr checks returned an ambiguous empty read twice"),
        "{}",
        out.ci_green
    );
    assert!(out.ci_green.ends_with("rc=1"), "{}", out.ci_green);
    assert!(!out.green_ci);
    assert_eq!(out.calls.matches("pr checks 7").count(), 4, "{}", out.calls);
    assert!(!out.calls.contains("api"), "{}", out.calls);
}
