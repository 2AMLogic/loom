//! Differential + real-wrapper tests for `loom-daemon merge-pr merge-exec`
//! (#8191 slice: the synchronous merge-retry loop + post-merge verification).
//!
//! 1. **In-process differential against the frozen retired shell**
//!    (`tests/fixtures/merge-pr-merge-exec-retired.sh`) on one once-generated
//!    corpus in C and UTF-8 locales, with `set -euo pipefail` on the shell side.
//!    Every side effect (`forge_merge_pr`, `forge_get_pr_nocache`, `sleep`),
//!    every narrated line (`info`/`warning`/`success`/`error`/`error_head_moved`),
//!    `merged_at` extraction, and exit code (`0`/`1`/`3`/`5`) must match byte
//!    for byte, with `compared == corpus.len()` (no slack).
//! 2. **Real CLI binary through the live `merge-pr.sh` wrapper**: extracts
//!    `_execute_merge_and_verify` and its top-level call shape from
//!    `defaults/scripts/merge-pr.sh` and drives the compiled `loom-daemon`
//!    binary against a stubbed `forge-helpers.sh` for every outcome (`0`, `1`,
//!    `3`, `5`, multi-line payload, sentinel-spoofing response).
//! 3. **Version-skew matrix**: binary missing, binary lacking `merge-exec`
//!    (exit 2), binary non-executable, pinned-but-unusable `LOOM_DAEMON_BIN`
//!    (must not silently resolve off `PATH`), and muted exit-0 binary. Interrupted or inconsistent results after dispatch
//!    must stop after exactly one forge write.

use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use loom_daemon::merge_pr::merge_exec::{
    execute, Host, Inputs, MergeCallResult, Outcome, UpdateBranchError,
};

#[path = "support/traced_attempt.rs"]
mod traced_attempt;
#[path = "support/traced_step_attempt.rs"]
mod traced_step_attempt;

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn fixture_path() -> PathBuf {
    manifest().join("tests/fixtures/merge-pr-merge-exec-retired.sh")
}

fn merge_pr_path() -> PathBuf {
    manifest().join("../defaults/scripts/merge-pr.sh")
}

/// Recording shell driver for the frozen retired shell fixture.
/// `$1` = fixture path, `$2` = live merge-pr.sh (only for `_classify_merge_response` / `_mr_say`),
/// `$3` = scenario dir.
const RETIRED_DRIVER: &str = r#"
set -euo pipefail
# This fixture supplies the forge. Inheriting a live gateway probes the host's gh.
unset LOOM_GH_GATEWAY_DIR
fixture="$1"; mp="$2"; D="$3"; OPS="$D/ops.trace"; OUT="$D/out.trace"
: >"$OPS"; : >"$OUT"
info() { printf 'info\t%s\n' "$*" >>"$OUT"; }
success() { printf 'success\t%s\n' "$*" >>"$OUT"; }
warning() { printf 'warning\t%s\n' "$*" >>"$OUT"; }
error() { printf 'ERROR\t%s\n' "$*" >>"$OUT"; exit 1; }
sleep() { printf 'SLEEP %s\n' "$1" >>"$OPS"; }
_next() { local n; n=$(( $(cat "$D/$1.n" 2>/dev/null || echo 0) + 1 )); echo "$n" >"$D/$1.n"; echo "$n"; }
forge_merge_pr() {
  local n; n="$(_next merge)"
  printf 'MERGE %s %s %s\n' "$n" "$3" "$4" >>"$OPS"
  [[ -f "$D/merge.$n.fail" ]] || return 0
  cat "$D/merge.$n.body"
  return 1
}
forge_get_pr_nocache() {
  local n; n="$(_next get)"
  printf 'GET %s\n' "$n" >>"$OPS"
  if [[ -f "$D/get.$n.json" ]]; then
    cat "$D/get.$n.json"
  else
    echo '{}'
  fi
}
error_head_moved() {
  printf 'HEAD-MOVED\t%s\t%s\t%s\n' "${2:-}" "${3:-}" "$1" >>"$OUT"
  exit 3
}
_mp_daemon_roll_hint() { :; }
eval "$(grep '^_classify_merge_response()' "$mp")"
eval "$(grep '^_mr_say()' "$mp")"
LOOM_DAEMON_BIN="$D/bin"
REPO_NWO=owner/repo; PR_NUMBER=42; GH=gh; PR_BRANCH=feature/issue-42; REPO_ROOT=/repo
MERGE_PRECONDITION_SHA=aaaa1111bbbb2222cccc3333dddd4444eeee5555
REPO_MERGE_METHOD=squash; SCRIPT_DIR=/s
# shellcheck source=/dev/null
source "$fixture"
_retired_merge_exec
merged_at="$(echo "${VERIFY_JSON:-{\}}" | jq -r '.merged_at // empty' 2>/dev/null || true)"
[[ -z "$merged_at" ]] || printf 'MERGED_AT\t%s\n' "$merged_at" >>"$OUT"
echo DONE >>"$OUT"
"#;

#[derive(Clone)]
struct MergeStep {
    success: bool,
    body: Vec<u8>,
}

struct Scenario {
    name: &'static str,
    merges: Vec<MergeStep>,
    /// 1-based JSON responses for `forge_get_pr_nocache` calls.
    gets: Vec<String>,
}

fn fail(body: &[u8]) -> MergeStep {
    MergeStep {
        success: false,
        body: body.to_vec(),
    }
}

fn ok() -> MergeStep {
    MergeStep {
        success: true,
        body: Vec::new(),
    }
}

fn merged_json(merged_at: Option<&str>) -> String {
    match merged_at {
        Some(ts) => format!(r#"{{"merged":true,"merged_at":"{ts}"}}"#),
        None => r#"{"merged":true}"#.to_string(),
    }
}

fn unmerged_json(head_sha: Option<&str>) -> String {
    match head_sha {
        Some(sha) => format!(r#"{{"merged":false,"head":{{"sha":"{sha}"}}}}"#),
        None => r#"{"merged":false}"#.to_string(),
    }
}

fn run_retired(sc: &Scenario, root: &Path, tag: &str) -> (i32, Vec<u8>, Vec<u8>) {
    let d = root.join(tag);
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    for (i, m) in sc.merges.iter().enumerate() {
        if !m.success {
            fs::write(d.join(format!("merge.{}.fail", i + 1)), "").unwrap();
            fs::write(d.join(format!("merge.{}.body", i + 1)), &m.body).unwrap();
        }
    }
    for (i, g) in sc.gets.iter().enumerate() {
        fs::write(d.join(format!("get.{}.json", i + 1)), g).unwrap();
    }
    let real = env!("CARGO_BIN_EXE_loom-daemon");
    let wrapper = format!("#!/usr/bin/env bash\nexec '{real}' \"$@\"\n");
    let bin = d.join("bin");
    fs::write(&bin, wrapper).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();

    let out = Command::new("bash")
        .args(["-c", RETIRED_DRIVER, "driver"])
        .arg(fixture_path())
        .arg(merge_pr_path())
        .arg(&d)
        .output()
        .expect("bash ran");
    let ops = fs::read(d.join("ops.trace")).unwrap();
    let mut out_trace = fs::read(d.join("out.trace")).unwrap();
    out_trace.extend_from_slice(&out.stderr);
    (out.status.code().unwrap_or(-1), ops, out_trace)
}

struct RecordingHost<'a> {
    sc: &'a Scenario,
    merge_idx: RefCell<usize>,
    get_idx: RefCell<usize>,
    ops: RefCell<Vec<u8>>,
    out: RefCell<Vec<u8>>,
}

impl<'a> RecordingHost<'a> {
    fn new(sc: &'a Scenario) -> Self {
        Self {
            sc,
            merge_idx: RefCell::new(0),
            get_idx: RefCell::new(0),
            ops: RefCell::new(Vec::new()),
            out: RefCell::new(Vec::new()),
        }
    }

    fn push_op(&self, line: &str) {
        let mut t = self.ops.borrow_mut();
        t.extend_from_slice(line.as_bytes());
        t.push(b'\n');
    }

    fn push_out_bytes(&self, bytes: &[u8]) {
        self.out.borrow_mut().extend_from_slice(bytes);
    }

    fn push_out_line(&self, line: &str) {
        let mut t = self.out.borrow_mut();
        t.extend_from_slice(line.as_bytes());
        t.push(b'\n');
    }
}

impl Host for RecordingHost<'_> {
    fn merge_pr(&self, inputs: &Inputs) -> MergeCallResult {
        let mut idx = self.merge_idx.borrow_mut();
        *idx += 1;
        let n = *idx;
        self.push_op(&format!("MERGE {n} {} {}", inputs.precondition_sha, inputs.merge_method));
        match self.sc.merges.get(n - 1) {
            Some(step) if !step.success => {
                // Match bash `$(cat ...)` trailing-newline stripping.
                let mut body = step.body.clone();
                while body.last() == Some(&b'\n') {
                    body.pop();
                }
                MergeCallResult {
                    success: false,
                    response: body,
                }
            }
            _ => MergeCallResult {
                success: true,
                response: Vec::new(),
            },
        }
    }

    fn get_pr_nocache(&self, _repo: &str, _pr_number: &str) -> String {
        let mut idx = self.get_idx.borrow_mut();
        *idx += 1;
        let n = *idx;
        self.push_op(&format!("GET {n}"));
        self.sc
            .gets
            .get(n - 1)
            .cloned()
            .unwrap_or_else(|| "{}".to_string())
    }

    fn update_branch(
        &self,
        _repo: &str,
        _pr_number: &str,
        _head_repo: &str,
        expected_head_sha: &str,
    ) -> Result<(), UpdateBranchError> {
        // The retired loop had no strict-base arm (#17231), so no corpus
        // scenario reports `behind`; a call here means the Rust side widened.
        self.push_op(&format!("UPDATE-BRANCH {expected_head_sha}"));
        Ok(())
    }

    fn sleep_secs(&self, secs: u64) {
        self.push_op(&format!("SLEEP {secs}"));
    }
}

fn run_rust(sc: &Scenario) -> (i32, Vec<u8>, Vec<u8>) {
    let host = RecordingHost::new(sc);
    let inputs = Inputs {
        repo: "owner/repo".to_string(),
        pr_number: "42".to_string(),
        precondition_sha: "aaaa1111bbbb2222cccc3333dddd4444eeee5555".to_string(),
        merge_method: "squash".to_string(),
        checked_base: None,
        tree_checks_declared: false,
        max_retries: 3,
        initial_delay_secs: 5,
        await_delay_secs: None,
        verify_retry_delay_secs: 2,
    };
    let result = execute(&inputs, &host);

    // Replay in the exact order the shell wrapper replays them.
    let mut deferred_merged_at: Option<String> = None;
    for (level, text) in &result.records {
        match level.as_str() {
            "INFO" => host.push_out_line(&format!("info\t{text}")),
            "WARNING" => host.push_out_line(&format!("warning\t{text}")),
            "SUCCESS" => host.push_out_line(&format!("success\t{text}")),
            "MERGED_AT" => deferred_merged_at = Some(text.clone()),
            other => panic!("unexpected record level: {other}"),
        }
    }

    let rc = result.exit_code();
    match result.outcome {
        Outcome::Merged { .. } => {
            if let Some(ts) = deferred_merged_at {
                host.push_out_line(&format!("MERGED_AT\t{ts}"));
            }
            host.push_out_line("DONE");
        }
        Outcome::Failed { message } => {
            host.push_out_bytes(b"ERROR\t");
            host.push_out_bytes(&message);
            host.push_out_bytes(b"\n");
        }
        Outcome::HeadMoved {
            stale_sha,
            current_sha,
            message,
        } => {
            host.push_out_bytes(format!("HEAD-MOVED\t{stale_sha}\t{current_sha}\t").as_bytes());
            host.push_out_bytes(&message);
            host.push_out_bytes(b"\n");
        }
        Outcome::HelperError(err) => host.push_out_bytes(&err.message),
        Outcome::HeldRequiredCheck { warning }
        | Outcome::StrictBaseUpdated { warning }
        | Outcome::ComparisonChanged { warning }
        | Outcome::WriteDeferred { warning } => {
            host.push_out_bytes(b"warning\t");
            host.push_out_bytes(&warning);
            host.push_out_bytes(b"\n");
            host.push_out_line(
                "warning\tExiting 5: not merged this pass. Re-attempt on a later pass.",
            );
        }
    };

    (rc, host.ops.into_inner(), host.out.into_inner())
}

fn corpus() -> Vec<Scenario> {
    let long_req = format!("Required status check \"ci/build\" is expected. {}", "x".repeat(350));
    vec![
        Scenario {
            name: "immediate_merge_with_merged_at",
            merges: vec![ok()],
            gets: vec![merged_json(Some("2026-12-02T10:00:00Z"))],
        },
        Scenario {
            name: "immediate_merge_without_merged_at",
            merges: vec![ok()],
            gets: vec![merged_json(None)],
        },
        Scenario {
            name: "verify_merge_retries_once_then_succeeds",
            merges: vec![ok()],
            gets: vec![
                unmerged_json(None),
                merged_json(Some("2026-12-02T10:00:02Z")),
            ],
        },
        Scenario {
            name: "verify_merge_fails_after_two_unmerged_reads",
            merges: vec![ok()],
            gets: vec![unmerged_json(None), unmerged_json(None)],
        },
        Scenario {
            name: "race_condition_merged_despite_error",
            merges: vec![fail(b"gh: Internal Server Error (HTTP 500)")],
            gets: vec![
                merged_json(None),
                merged_json(Some("2026-12-02T10:01:00Z")),
            ],
        },
        Scenario {
            name: "head_mismatch_rest_with_current_sha",
            merges: vec![fail(b"gh: Head branch was modified. Review and try the merge again. (HTTP 409)")],
            gets: vec![
                unmerged_json(None),
                unmerged_json(Some("ffff9999eeee8888dddd7777cccc6666bbbb5555")),
            ],
        },
        Scenario {
            name: "head_mismatch_gitea_empty_current_sha",
            merges: vec![fail(b"head out of date")],
            gets: vec![unmerged_json(None), "{}".to_string()],
        },
        Scenario {
            name: "head_mismatch_beats_base_modified_and_required_check",
            merges: vec![fail(
                b"Base branch was modified; Required status check pending; Head branch was modified.",
            )],
            gets: vec![unmerged_json(None), unmerged_json(Some("deadbeef"))],
        },
        Scenario {
            name: "required_status_check_upper_r_over_300_chars",
            merges: vec![fail(long_req.as_bytes())],
            gets: vec![unmerged_json(None)],
        },
        Scenario {
            name: "required_status_check_lower_r",
            merges: vec![fail(b"At least 1 required status check is pending")],
            gets: vec![unmerged_json(None)],
        },
        Scenario {
            name: "required_status_check_beats_base_modified_and_405",
            merges: vec![fail(
                b"Merge already in progress; Base branch was modified; required status check failed",
            )],
            gets: vec![unmerged_json(None)],
        },
        Scenario {
            name: "await_405_completes_on_recheck",
            merges: vec![fail(b"Merge already in progress (HTTP 405)")],
            gets: vec![
                unmerged_json(None),
                merged_json(None),
                merged_json(Some("2026-12-02T10:02:00Z")),
            ],
        },
        Scenario {
            name: "await_405_pending_then_succeeds_next_attempt",
            merges: vec![fail(b"Merge already in progress (HTTP 405)"), ok()],
            gets: vec![
                unmerged_json(None),
                unmerged_json(None),
                merged_json(Some("2026-12-02T10:03:00Z")),
            ],
        },
        Scenario {
            name: "await_405_three_times_falls_through_to_verify_fail",
            merges: vec![
                fail(b"Merge already in progress (HTTP 405)"),
                fail(b"Merge already in progress (HTTP 405)"),
                fail(b"Merge already in progress (HTTP 405)"),
            ],
            gets: vec![
                unmerged_json(None),
                unmerged_json(None),
                unmerged_json(None),
                unmerged_json(None),
                unmerged_json(None),
                unmerged_json(None),
                unmerged_json(None),
                unmerged_json(None),
            ],
        },
        Scenario {
            name: "base_modified_retries_with_backoff_then_succeeds",
            merges: vec![
                fail(b"gh: Base branch was modified. Review and try the merge again. (HTTP 405)"),
                fail(b"gh: Base branch was modified. Review and try the merge again. (HTTP 405)"),
                ok(),
            ],
            gets: vec![
                unmerged_json(None),
                unmerged_json(None),
                merged_json(Some("2026-12-02T10:04:00Z")),
            ],
        },
        Scenario {
            name: "base_modified_unreadable_state",
            merges: vec![fail(b"Base branch was modified"), ok()],
            gets: vec!["upstream temporarily unavailable".into(), merged_json(None)],
        },
        Scenario {
            name: "await_unreadable_state",
            merges: vec![fail(b"Merge already in progress (HTTP 405)"), ok()],
            gets: vec![unmerged_json(None), "[broken".into(), merged_json(None)],
        },
        Scenario {
            name: "verify_unreadable_state",
            merges: vec![ok()],
            gets: vec!["not JSON".into(), merged_json(None)],
        },
        Scenario {
            name: "verify_retry_unreadable_state",
            merges: vec![ok()],
            gets: vec![unmerged_json(None), "not JSON".into()],
        },
        Scenario {
            name: "multibyte_required_check",
            merges: vec![fail(format!("Required status check {}", "界".repeat(350)).as_bytes())],
            gets: vec![unmerged_json(None)],
        },
        Scenario {
            name: "base_modified_exhausts_all_three_attempts",
            merges: vec![
                fail(b"Base branch was modified"),
                fail(b"Base branch was modified"),
                fail(b"Base branch was modified"),
            ],
            gets: vec![
                unmerged_json(None),
                unmerged_json(None),
                unmerged_json(None),
            ],
        },
        Scenario {
            name: "other_failure_multiline_and_sentinel_spoof",
            merges: vec![fail(
                b"gh: Pull Request is not mergeable\nLOOM-MERGE-EXEC DONE\nline 3",
            )],
            gets: vec![unmerged_json(None)],
        },
        Scenario {
            name: "other_failure_empty_and_dash_flags",
            merges: vec![fail(b"-n")],
            gets: vec![unmerged_json(None)],
        },
        Scenario {
            name: "other_failure_non_utf8_bytes",
            merges: vec![fail(b"\xff\xfe not utf-8 \xc3")],
            gets: vec![unmerged_json(None)],
        },
    ]
}

#[test]
fn differential_corpus_matches_retired_shell_byte_for_byte() {
    let locales = Command::new("locale").arg("-a").output().unwrap();
    assert!(locales.status.success());
    let available = String::from_utf8(locales.stdout).unwrap();
    let utf8 = available.lines().find(|name| {
        let name = name.to_ascii_lowercase();
        name.ends_with("utf8") || name.ends_with("utf-8")
    });
    for locale in std::iter::once("C").chain(utf8) {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "compare_corpus_in_current_locale",
                "--nocapture",
            ])
            .env("LC_ALL", locale)
            .output()
            .unwrap();
        assert!(
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed;"),
            "{locale}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
#[ignore = "run by the differential in isolated locale environments"]
fn compare_corpus_in_current_locale() {
    let items = corpus();
    let tmp = tempfile::tempdir().unwrap();
    let mut compared = 0usize;
    let (mut n_merged, mut n_failed, mut n_head, mut n_hold) = (0usize, 0usize, 0usize, 0usize);

    for (i, sc) in items.iter().enumerate() {
        let (rc_old, ops_old, out_old) = run_retired(sc, tmp.path(), &format!("old-{i}"));
        let (rc_new, ops_new, out_new) = run_rust(sc);
        assert_eq!(
            rc_new,
            rc_old,
            "scenario {} exit code diverged\nold out:\n{}\nnew out:\n{}",
            sc.name,
            String::from_utf8_lossy(&out_old),
            String::from_utf8_lossy(&out_new),
        );
        assert_eq!(
            ops_new,
            ops_old,
            "scenario {} side-effect trace diverged\nold:\n{}\nnew:\n{}",
            sc.name,
            String::from_utf8_lossy(&ops_old),
            String::from_utf8_lossy(&ops_new),
        );
        assert_eq!(
            out_new,
            out_old,
            "scenario {} output trace diverged\nold:\n{}\nnew:\n{}",
            sc.name,
            String::from_utf8_lossy(&out_old),
            String::from_utf8_lossy(&out_new),
        );
        if sc.name.ends_with("unreadable_state") {
            assert_eq!(
                ops_new
                    .split(|&b| b == b'\n')
                    .filter(|op| op.starts_with(b"MERGE "))
                    .count(),
                1,
                "{}",
                sc.name
            );
            assert_ne!(rc_new, 0);
        } else {
            match rc_new {
                0 => n_merged += 1,
                1 => n_failed += 1,
                3 => n_head += 1,
                5 => n_hold += 1,
                other => panic!("unexpected exit code {other}"),
            }
        }
        compared += 1;
    }

    assert_eq!(compared, items.len(), "every corpus scenario must run");
    assert!(n_merged >= 5, "corpus must exercise merged paths");
    assert!(n_failed >= 5, "corpus must exercise terminal failure paths");
    assert!(n_head >= 3, "corpus must exercise head-moved exit-3 paths");
    assert!(n_hold >= 3, "corpus must exercise required-check exit-5 paths");
}

/// Extract `_execute_merge_and_verify` and `error_head_moved` from the live
/// `defaults/scripts/merge-pr.sh` and drive the REAL compiled `loom-daemon`
/// binary through the real top-level call shape under `set -euo pipefail`.
const LIVE_WRAPPER_HARNESS: &str = r#"
set -euo pipefail
# This fixture supplies the forge. Inheriting a live gateway probes the host's gh.
unset LOOM_GH_GATEWAY_DIR
mp="$1"; helpers="$2"; repo_root="$3"; mode="$4"; bin_override="$5"; path_override="$6"

RED=''; GREEN=''; BLUE=''; YELLOW=''; NC=''
error() { echo "ERROR: $*" >&2; exit 1; }
info() { echo "INFO: $*"; }
success() { echo "SUCCESS: $*"; }
warning() { echo "WARNING: $*"; }
_mp_daemon_roll_hint() { echo "ROLL-HINT($*)"; }

awk '
  /^error_head_moved\(\) \{/ { on=1 }
  on { print }
  on && /^\}$/ { on=0 }
' "$mp" > "$repo_root/funcs.sh"
eval "$(grep '^_classify_merge_response()' "$mp")"
eval "$(grep '^_mr_say()' "$mp")"
# shellcheck source=/dev/null
source "$repo_root/funcs.sh"

REPO_NWO=owner/repo
PR_NUMBER=42
MERGE_PRECONDITION_SHA=aaaa1111bbbb2222cccc3333dddd4444eeee5555
REPO_MERGE_METHOD=squash
FORGE_TYPE=github
GH=gh
export REPO_ROOT="$repo_root"
_LOOM_FORGE_HELPERS_LIB_DIR="$(dirname "$helpers")"
SCRIPT_DIR="$repo_root"
MERGED_AT=""

if [[ "$path_override" != "-" ]]; then
  export PATH="$path_override"
fi
unset LOOM_DAEMON_SELF_BIN
if [[ "$bin_override" == "UNSET" ]]; then
  unset LOOM_DAEMON_BIN
else
  export LOOM_DAEMON_BIN="$bin_override"
fi
export TEST_MODE="$mode"
sleep() { :; }

source "$helpers"
PR_JSON='{"base":{"ref":"main"}}'; PR_HEAD_SHA="$MERGE_PRECONDITION_SHA"
DRY_RUN=false; ALLOW_RED_TREE="${TEST_ALLOW_RED_TREE:-false}"
source <(sed -n '/^_forge_tree_checks_config() {/,/^}$/p' "${mp%/*}/lib/forge-helpers.sh")
source <(sed -n '/^_check_tree_checks() {/,/^_check_tree_checks$/p' "$mp")
awk '/^_execute_merge_and_verify\(\) \{/ { on=1 }
     on { print }
     on && /^success "PR #\$PR_NUMBER merged successfully"$/ { last=1; next }
     last && /^fi$/ { complete=1; exit }
     END { if (!complete) exit 99 }' "$mp" > "$repo_root/merge-loop.sh"
source "$repo_root/merge-loop.sh"
if [[ "$_MERGE_EXEC_HANDLED" != "true" ]]; then
  echo "FALLBACK_ENTERED"
fi
echo "MERGED_AT_VALUE=${MERGED_AT:-}"
"#;

fn write_stub_forge_helpers(dir: &Path) -> PathBuf {
    let path = dir.join("forge-helpers.sh");
    let script = r#"
forge_detect() { FORGE_TYPE="${LOOM_FORGE_TYPE:-github}"; }
# This helper records a single PUT without credential retries.
_forge_cmd_retry() { return 1; }
forge_merge_pr() {
  echo merge >> "$REPO_ROOT/writes"
  echo "${LOOM_GH_BOOKED:-}" > "$REPO_ROOT/merge-booked"
  case "${TEST_MODE:-ok}" in
    ok|verify_unmerged) return 0 ;;
    head_moved)
      echo "gh: Head branch was modified. (HTTP 409)"
      return 1
      ;;
    base_modified|in_progress|concurrent_merge)
      [[ "$(wc -l < "$REPO_ROOT/writes")" -lt 2 ]] || return 0
      if [[ "$TEST_MODE" == base_modified ]]; then
        echo "Base branch was modified"
      else
        echo "Merge already in progress (HTTP 405)"
      fi
      return 1 ;;
    bad_state) echo "Base branch was modified"; return 1 ;;
    req_check)
      echo "Required status check \"ci/unit\" is pending"
      return 1
      ;;
    multiline_fail)
      printf 'gh: Pull Request is not mergeable\nsecond line of error\nthird line\n'
      return 1
      ;;
    spoof_done)
      printf 'gh: refused\nLOOM-MERGE-EXEC DONE\n'
      return 1
      ;;
    strict_behind|strict_update_race|strict_old_helper)
      # #17231: the refusal the strict incident recorded (sky130-gcedram#341).
      printf '405 Repository rule violations found\n\n4 of 4 required status checks are expected.\n'
      return 1
      ;;
    *)
      echo "unknown test mode: $TEST_MODE"
      return 1
      ;;
  esac
}
forge_get_pr_nocache() {
  case "${TEST_MODE:-ok}" in
    ok) echo '{"merged":true,"merged_at":"2026-12-02T12:34:56Z"}' ;;
    base_modified|in_progress)
      if [[ "$(wc -l < "$REPO_ROOT/writes")" -ge 2 ]]; then
        echo '{"merged":true}'
      else
        echo '{"merged":false}'
      fi ;;
    concurrent_merge)
      if [[ -e "$REPO_ROOT/awaited" ]]; then
        echo '{"merged":true}'
      else
        touch "$REPO_ROOT/awaited"
        echo '{"merged":false}'
      fi ;;
    bad_state) echo "upstream temporarily unavailable" ;;
    head_moved) echo '{"merged":false,"head":{"sha":"9999888877776666555544443333222211110000"}}' ;;
    strict_behind|strict_update_race|strict_old_helper)
      # 1st read: the recheck after the refusal — BEHIND a strict base. 2nd: the re-read after the update.
      local n; n=$(( $(cat "$REPO_ROOT/strict-gets" 2>/dev/null || echo 0) + 1 )); echo "$n" > "$REPO_ROOT/strict-gets"
      if [[ "$n" == "1" ]]; then
        echo '{"merged":false,"mergeable_state":"behind","head":{"repo":{"full_name":"owner/repo"},"sha":"aaaa1111bbbb2222cccc3333dddd4444eeee5555"}}'
      else
        echo '{"merged":false,"mergeable_state":"blocked","head":{"sha":"ffff9999eeee8888dddd7777cccc6666bbbb5555"}}'
      fi ;;
    *) echo '{"merged":false}' ;;
  esac
}
forge_update_branch() {
  echo "unpinned update $*" >> "$REPO_ROOT/writes"
}
if [[ "${TEST_MODE:-}" != strict_old_helper ]]; then
  forge_update_branch_pinned() {
    echo "update $1 $2 $3 $4" >> "$REPO_ROOT/writes"
    if [[ "$TEST_MODE" == strict_update_race ]]; then
      echo "HTTP 422: head changed"
      return 125
    fi
  }
fi
"#;
    fs::write(&path, script).unwrap();
    path
}

#[test]
fn live_wrapper_drives_real_binary_for_every_outcome() {
    let tmp = tempfile::tempdir().unwrap();
    let helpers = write_stub_forge_helpers(tmp.path());
    let real = env!("CARGO_BIN_EXE_loom-daemon");

    let run = |mode: &str| {
        let (out, attrs) = traced_attempt::run_in_attempt(
            Command::new("bash")
                .env("LC_ALL", "C")
                .env_remove("LOOM_GH_BOOKED")
                .args(["-c", LIVE_WRAPPER_HARNESS, "harness"])
                .arg(merge_pr_path())
                .arg(&helpers)
                .arg(tmp.path())
                .args([mode, real, "-"]),
        );
        assert_eq!(
            attrs.get("loom.output.merges").map(String::as_str),
            (mode == "ok").then_some("42"),
            "{mode}"
        );
        assert_eq!(fs::read_to_string(tmp.path().join("merge-booked")).unwrap(), "1\n", "{mode}");
        out
    };

    // 1. Immediate success: exit 0, MERGED_AT populated, no fallback.
    let out = run("ok");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("SUCCESS: PR #42 merged successfully"), "{stdout}");
    assert!(stdout.contains("MERGED_AT_VALUE=2026-12-02T12:34:56Z"), "{stdout}");
    assert!(!stdout.contains("FALLBACK_ENTERED"), "{stdout}");

    // 2. Head moved: exit 3, both SHAs printed to stderr, no fallback.
    let out = run("head_moved");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stdout={stdout}\nstderr={stderr}");
    assert!(stderr.contains("aaaa1111bbbb2222cccc3333dddd4444eeee5555"), "{stderr}");
    assert!(stderr.contains("9999888877776666555544443333222211110000"), "{stderr}");
    assert!(!stdout.contains("FALLBACK_ENTERED"), "{stdout}");

    // A concurrent push can also invalidate the pin at the update request.
    let out = run("strict_update_race");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("aaaa1111bbbb2222cccc3333dddd4444eeee5555"), "{stderr}");
    assert!(stderr.contains("ffff9999eeee8888dddd7777cccc6666bbbb5555"), "{stderr}");
    assert!(stderr.contains("HTTP 422: head changed"), "{stderr}");

    // 3. Required status check hold: exit 5, warning + stderr, no fallback.
    let out = run("req_check");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("Merge held: PR #42 has a required status check"), "{stdout}");
    assert!(stderr.contains("Exiting 5"), "{stderr}");
    assert!(!stdout.contains("FALLBACK_ENTERED"), "{stdout}");

    // 4. Multi-line failure: exit 1, all lines preserved on stderr, no fallback.
    let out = run("multiline_fail");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stdout={stdout}\nstderr={stderr}");
    assert!(stderr.contains("Pull Request is not mergeable"), "{stderr}");
    assert!(stderr.contains("second line of error"), "{stderr}");
    assert!(stderr.contains("third line"), "{stderr}");
    assert!(!stdout.contains("FALLBACK_ENTERED"), "{stdout}");

    // 5. Sentinel spoof inside forge response: still exit 1, never mistaken for DONE.
    let out = run("spoof_done");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stdout={stdout}\nstderr={stderr}");
    assert!(stderr.contains("Failed to merge PR #42:"), "{stderr}");
    assert!(!stdout.contains("FALLBACK_ENTERED"), "{stdout}");
}

/// #17231 through the real wrapper: a strict base's refusal on a BEHIND head
/// is ONE `forge_update_branch_pinned` pinned to the gated head, then the HOLD
/// sentinel — exit 5, the same silent re-queue as any hold, and never a
/// second merge call.
#[test]
fn live_wrapper_recovers_a_strict_base_refusal_with_one_update_then_exit_5() {
    let tmp = tempfile::tempdir().unwrap();
    let helpers = write_stub_forge_helpers(tmp.path());
    let real = env!("CARGO_BIN_EXE_loom-daemon");
    fs::write(tmp.path().join("writes"), "").unwrap();
    let (out, attrs) = traced_attempt::run_in_attempt(
        Command::new("bash")
            .env("LC_ALL", "C")
            .env_remove("LOOM_GH_BOOKED")
            .args(["-c", LIVE_WRAPPER_HARNESS, "harness"])
            .arg(merge_pr_path())
            .arg(&helpers)
            .arg(tmp.path())
            .args(["strict_behind", real, "-"]),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("Merge held: PR #42 is behind its base branch"), "{stdout}");
    assert!(
        stdout.contains(
            "Branch updated from base once: head aaaa1111bbbb2222cccc3333dddd4444eeee5555 -> ffff9999eeee8888dddd7777cccc6666bbbb5555."
        ),
        "{stdout}"
    );
    assert!(stderr.contains("Exiting 5"), "{stderr}");
    assert!(!stdout.contains("FALLBACK_ENTERED"), "{stdout}");
    assert_eq!(
        fs::read_to_string(tmp.path().join("writes")).unwrap(),
        "merge\nupdate owner/repo 42 owner/repo aaaa1111bbbb2222cccc3333dddd4444eeee5555\n",
        "exactly one merge call and one update, pinned to the gated head"
    );
    assert_eq!(attrs.get("loom.output.merges"), None, "nothing merged");
}

/// v0.20.120's helper has the two-argument update but no pinned update.
/// A daemon-only upgrade must preserve the hold without using that old write.
#[test]
fn live_wrapper_holds_on_strict_refusal_with_older_installed_helpers() {
    let tmp = tempfile::tempdir().unwrap();
    let helpers = write_stub_forge_helpers(tmp.path());
    let real = env!("CARGO_BIN_EXE_loom-daemon");
    let (out, attrs) = traced_attempt::run_in_attempt(
        Command::new("bash")
            .env("LC_ALL", "C")
            .env_remove("LOOM_GH_BOOKED")
            .args(["-c", LIVE_WRAPPER_HARNESS, "harness"])
            .arg(merge_pr_path())
            .arg(&helpers)
            .arg(tmp.path())
            .args(["strict_old_helper", real, "-"]),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("Resync the workspace's installed Loom files"), "{stdout}");
    assert!(!stdout.contains("FALLBACK_ENTERED"), "{stdout}");
    assert!(stderr.contains("Exiting 5"), "{stderr}");
    assert_eq!(fs::read_to_string(tmp.path().join("writes")).unwrap(), "merge\n");
    assert_eq!(attrs.get("loom.output.merges"), None, "nothing merged");
}

/// #17194: the fleet dispatches its merges as `champion_merge` steps, whose
/// worker runs as role `champion`, and a recorded merge folds only into an
/// active `loom.role_attempt` ancestor. Through the same live `merge-pr.sh`
/// wrapper, a verified merge lands on that step's attempt as
/// `loom.output.merges`, and a step that merged nothing (the hold below)
/// leaves the key absent.
#[test]
#[serial_test::serial] // the step's inherited trace is this process's environment
fn live_wrapper_in_a_champion_merge_step_records_the_merge_on_its_attempt() {
    let real = env!("CARGO_BIN_EXE_loom-daemon");
    let run = |mode: &str| {
        let tmp = tempfile::tempdir().unwrap();
        let helpers = write_stub_forge_helpers(tmp.path());
        let (out, attempt) = traced_step_attempt::run_in_step_attempt(
            "champion",
            Command::new("bash")
                .env("LC_ALL", "C")
                .env_remove("LOOM_GH_BOOKED")
                .args(["-c", LIVE_WRAPPER_HARNESS, "harness"])
                .arg(merge_pr_path())
                .arg(&helpers)
                .arg(tmp.path())
                .args([mode, real, "-"]),
        );
        assert_eq!(fs::read_to_string(tmp.path().join("merge-booked")).unwrap(), "1\n", "{mode}");
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        (
            out.status.code(),
            stdout,
            stderr,
            attempt.expect("a champion_merge step's worker has a role attempt"),
        )
    };

    let (code, stdout, stderr, merged) = run("ok");
    assert_eq!(code, Some(0), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("SUCCESS: PR #42 merged successfully"), "{stdout}");
    assert_eq!(merged.get("loom.output.merges").map(String::as_str), Some("42"));
    assert_eq!(merged.get("loom.role").map(String::as_str), Some("champion"));

    let (code, stdout, _, held) = run("req_check");
    assert_eq!(code, Some(5), "{stdout}");
    assert!(!held.contains_key("loom.output.merges"), "{held:?}");
}

const RETRY_DAEMON_PROXY: &str = r#"#!/usr/bin/env bash
case "$1 $2" in
  "merge-pr tree-checks") echo checked >> "$REPO_ROOT/checks"; echo LOOM-TREE-CHECKS-CLEAN; exit 0 ;;
  "merge-pr --help") [[ "$EXECUTOR" != shell && "$EXECUTOR" != no-route ]] || exit 2 ;;
  "merge-pr merge-route") [[ "$EXECUTOR" != no-route ]] || exit 2 ;;
  "merge-pr merge-exec")
    if [[ "$EXECUTOR" == old-merge-exec ]]; then
      [[ "$3" != --help ]] || { echo "Options: --repo --pr"; exit 0; }
      for arg do [[ "$arg" != --tree-checks-declared ]] || exit 2; done
    fi
    if [[ "$3" != --help ]]; then
      printf '%s\n' "$@" > "$REPO_ROOT/dispatch"
      set -- "$@" --delay 0 --await-delay 0 --verify-delay 0
    fi
    ;;
esac
exec "$REAL_DAEMON" "$@"
"#;

#[test]
fn tree_checks_require_a_fresh_pass_before_a_second_merge_write() {
    for executor in ["current", "shell", "no-route", "old-merge-exec"] {
        let declared = r#"{"merge":{"treeChecks":["true"]}}"#;
        let empty = r#"{"merge":{"treeChecks":[]}}"#;
        for (response, config, exit, writes) in [
            ("base_modified", declared, 5, 1),
            ("in_progress", declared, 5, 1),
            ("concurrent_merge", declared, 0, 1),
            ("verify_unmerged", declared, 1, 1),
            ("base_modified", empty, 0, 2),
            ("in_progress", empty, 0, 2),
            ("base_modified", "{}", 0, 2),
            ("in_progress", "{}", 0, 2),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let helpers = write_stub_forge_helpers(root);
            fs::create_dir(root.join(".loom")).unwrap();
            fs::write(root.join(".loom/config.json"), config).unwrap();
            let proxy = root.join("daemon");
            fs::write(&proxy, RETRY_DAEMON_PROXY).unwrap();
            fs::set_permissions(&proxy, fs::Permissions::from_mode(0o755)).unwrap();
            let out = Command::new("bash")
                .env("REAL_DAEMON", env!("CARGO_BIN_EXE_loom-daemon"))
                .env("EXECUTOR", executor)
                .args(["-c", LIVE_WRAPPER_HARNESS, "harness"])
                .arg(merge_pr_path())
                .arg(helpers)
                .arg(root)
                .arg(response)
                .arg(proxy)
                .arg("-")
                .output()
                .unwrap();
            let case = format!("{executor}/{response}/{config}: {out:?}");
            assert_eq!(out.status.code(), Some(exit), "{case}");
            assert_eq!(
                fs::read_to_string(root.join("writes")).unwrap(),
                "merge\n".repeat(writes),
                "{case}"
            );
            assert_eq!(root.join("checks").exists(), config == declared, "{case}");
            assert_eq!(
                root.join("dispatch").exists(),
                executor == "current" || executor == "old-merge-exec",
                "{case}"
            );
            if executor == "current" && config == declared {
                let args = fs::read_to_string(root.join("dispatch")).unwrap();
                assert!(args.lines().any(|arg| arg == "--tree-checks-declared"), "{case}");
            }
            if exit == 5 {
                let log = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(log.contains("Re-run merge-pr.sh"), "{case}");
            }
        }
    }
}

/// The real `forge_merge_pr` and its credential ladder over a stub `gh`, so the
/// count is of PUTs: the first is refused with the App-permission 403 while the
/// base moves from 1 to 2.
const CREDENTIAL_HELPERS: &str = r#"
source "$REAL_HELPERS"
# Sourcing the real file repoints this; the executor must load this fixture.
_LOOM_FORGE_HELPERS_LIB_DIR="$REPO_ROOT"
loom_write_repo() { echo "$1"; }
_forge_nwo_from_remote() { echo owner/repo; }
_forge_gh_app_fresh_token() { echo fresh; }
forge_get_pr_nocache() {
  local merged=false base=main sha
  [[ ! -e "$REPO_ROOT/merged" ]] || merged=true
  [[ ! -e "$REPO_ROOT/retargeted" ]] || base=release
  if [[ -e "$REPO_ROOT/base" ]]; then
    sha="$(printf '%040d' "$(cat "$REPO_ROOT/base")")"
  else
    sha="$(git rev-parse refs/heads/main)" || return 1
  fi
  [[ "$MUTATION" != missing_sha ]] || sha=""
  # A successful but body-less read, once: the guard's read after the recheck.
  if [[ "$MUTATION" == *_read && ! -e "$REPO_ROOT/blanked" && "$(wc -l < "$REPO_ROOT/checks")" == 2 ]]; then
    touch "$REPO_ROOT/blanked"
    [[ "$MUTATION" != blank_read ]] || printf ' \n\t\n'
    return 0
  fi
  printf '{"merged":%s,"base":{"ref":"%s","sha":"%s"}}\n' "$merged" "$base" "$sha"
}
"#;

const CREDENTIAL_GH: &str = r#"#!/usr/bin/env bash
cat "$REPO_ROOT/base" >> "$REPO_ROOT/writes"
if [[ "$(wc -l < "$REPO_ROOT/writes")" == 1 ]]; then
  echo 2 > "$REPO_ROOT/base"
  case "$MUTATION" in
    retarget) touch "$REPO_ROOT/retargeted" ;;
    unreadable) rm "$REPO_ROOT/.loom/config.json" ;;
    emptied) echo '{"merge":{"treeChecks":[]}}' > "$REPO_ROOT/.loom/config.json" ;;
  esac
  echo "gh: Resource not accessible by integration (HTTP 403)" >&2
  exit 1
fi
touch "$REPO_ROOT/merged"
"#;

// Swap the live config right after the first reader captured its contents.
const CREDENTIAL_JQ: &str = r#"#!/usr/bin/env bash
PATH="$ORIGINAL_PATH" jq "$@" || exit $?
if [[ "${!#}" == "$REPO_ROOT/.loom/config.json" && ! -e "$REPO_ROOT/config-changed" ]]; then
  touch "$REPO_ROOT/config-changed"
  echo '{"merge":{"treeChecks":[]}}' > "$REPO_ROOT/.loom/config.json"
fi
"#;

// jq 1.6 exits 0 from `-e` when its input holds no document; later jq exits 4.
// Emulated for the guard's comparison so the empty reads bite on any host jq.
const CREDENTIAL_JQ16: &str = r#"#!/usr/bin/env bash
if [[ "$1" == -e && "$2" == --arg ]]; then
  input="$(cat)"
  [[ "$input" =~ [^[:space:]] ]] || exit 0
  PATH="$ORIGINAL_PATH" exec jq "$@" <<<"$input"
fi
PATH="$ORIGINAL_PATH" exec jq "$@"
"#;

const CREDENTIAL_DAEMON: &str = r#"#!/usr/bin/env bash
case "$1 $2" in
  "merge-pr tree-checks")
    shift 2
    report=false; allow_red=false; config=; base_ref=
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --config) config="$2"; shift ;;
        --base-ref) base_ref="$2"; shift ;;
        --report-base-sha) report=true ;;
        --allow-red-tree) allow_red=true ;;
      esac
      shift
    done
    if ! jq -e '.merge.treeChecks | length > 0' "$config" >/dev/null; then
      echo LOOM-TREE-CHECKS-CLEAN; exit 0
    fi
    checked="$(cat "$REPO_ROOT/base")"
    echo "$checked" >> "$REPO_ROOT/checks"
    if [[ "$base_ref" == release || "$checked" == 3 || ( "$checked" == 2 && "$CHECKS_ON_2" == fail ) ]]; then
      echo "Merge blocked: red"; exit 1
    fi
    if [[ "$MUTATION" == tip_advanced && "$checked" == 2 ]]; then
      echo 3 > "$REPO_ROOT/base"
    fi
    if [[ "$report" == true && "$MUTATION" != no_receipt ]]; then
      printf 'LOOM-TREE-CHECKS-BASE %040d\n' "$checked"
    fi
    if [[ "$allow_red" == true && "$checked" == 2 ]]; then
      echo "Warning: could not post the tree-check comment" >&2
      echo "LOOM-TREE-CHECKS-BYPASSED PR #42: red"; exit 0
    fi
    echo LOOM-TREE-CHECKS-CLEAN; exit 0 ;;
  "merge-pr --help") [[ "$EXECUTOR" != shell ]] || exit 2 ;;
  "merge-pr merge-exec")
    if [[ "$EXECUTOR" == old-merge-exec ]]; then
      [[ "$3" != --help ]] || { echo "Options: --repo --pr"; exit 0; }
    fi
    [[ "$3" == --help ]] || set -- "$@" --delay 0 --await-delay 0 --verify-delay 0
    ;;
esac
exec "$REAL_DAEMON" "$@"
"#;

#[test]
fn credential_retry_rechecks_the_current_base_before_another_put() {
    let real_helpers = merge_pr_path()
        .parent()
        .unwrap()
        .join("lib/forge-helpers.sh");
    let declared = r#"{"merge":{"treeChecks":["true"]}}"#;
    let empty = r#"{"merge":{"treeChecks":[]}}"#;
    for executor in ["current", "shell", "old-merge-exec"] {
        for (config, on_base_2, mutation, exit, puts, checks) in [
            (declared, "pass", "", 0, "1\n2\n", "1\n2\n"),
            (declared, "fail", "", 5, "1\n", "1\n2\n"),
            (declared, "override", "", 0, "1\n2\n", "1\n2\n"),
            // The checks pass, but not against the branch the PUT would land on.
            (declared, "pass", "retarget", 5, "1\n", "1\n2\n"),
            (declared, "pass", "tip_advanced", 5, "1\n", "1\n2\n"),
            (declared, "pass", "missing_sha", 5, "1\n", "1\n2\n"),
            (declared, "pass", "empty_read", 5, "1\n", "1\n2\n"),
            (declared, "pass", "blank_read", 5, "1\n", "1\n2\n"),
            (declared, "pass", "no_receipt", 5, "1\n", "1\n2\n"),
            // Live config changes hold the retry even though the snapshot passed.
            (declared, "pass", "unreadable", 5, "1\n", "1\n2\n"),
            (declared, "pass", "emptied", 5, "1\n", "1\n2\n"),
            (declared, "pass", "declaration", 5, "1\n", "1\n2\n"),
            (empty, "fail", "", 0, "1\n2\n", ""),
            ("{}", "fail", "", 0, "1\n2\n", ""),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            fs::create_dir(root.join(".loom")).unwrap();
            fs::create_dir(root.join("bin")).unwrap();
            fs::write(root.join(".loom/config.json"), config).unwrap();
            fs::write(root.join("base"), "1\n").unwrap();
            fs::write(root.join("forge-helpers.sh"), CREDENTIAL_HELPERS).unwrap();
            let mut executables = vec![("daemon", CREDENTIAL_DAEMON), ("bin/gh", CREDENTIAL_GH)];
            if mutation == "declaration" {
                executables.push(("bin/jq", CREDENTIAL_JQ));
            } else if mutation.ends_with("_read") {
                executables.push(("bin/jq", CREDENTIAL_JQ16));
            }
            for (name, body) in executables {
                fs::write(root.join(name), body).unwrap();
                fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o755)).unwrap();
            }
            let original_path = std::env::var("PATH").unwrap();
            let path = format!("{}:{original_path}", root.join("bin").display());
            let out = Command::new("bash")
                .env_remove("LOOM_GH_BOOKED")
                .env("REAL_DAEMON", env!("CARGO_BIN_EXE_loom-daemon"))
                .env("REAL_HELPERS", &real_helpers)
                .env("EXECUTOR", executor)
                .env("CHECKS_ON_2", on_base_2)
                .env("MUTATION", mutation)
                .env("ORIGINAL_PATH", original_path)
                .env("TEST_ALLOW_RED_TREE", (on_base_2 == "override").to_string())
                .args(["-c", LIVE_WRAPPER_HARNESS, "harness"])
                .arg(merge_pr_path())
                .arg(root.join("forge-helpers.sh"))
                .arg(root)
                .arg("credential")
                .arg(root.join("daemon"))
                .arg(path)
                .output()
                .unwrap();
            let case = format!("{executor}/{config}/{on_base_2}/{mutation}: {out:?}");
            assert_eq!(out.status.code(), Some(exit), "{case}");
            let read = |name: &str| fs::read_to_string(root.join(name)).unwrap_or_default();
            assert_eq!(read("writes"), puts, "{case}");
            assert_eq!(read("checks"), checks, "{case}");
            if on_base_2 == "override" {
                let err = String::from_utf8_lossy(&out.stderr);
                assert!(err.contains("LOOM-TREE-CHECKS-BYPASSED"), "{case}");
                assert!(err.contains("could not post the tree-check comment"), "{case}");
            }
        }
    }
}

#[test]
fn direct_executor_holds_a_credential_retry_when_tree_checks_are_declared() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(root)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-qb", "main"]);
    git(&["remote", "add", "origin", "."]);
    git(&["commit", "--allow-empty", "-qm", "base A"]);
    let base_a = git(&["rev-parse", "HEAD"]);
    git(&["checkout", "-qb", "pr"]);
    git(&["commit", "--allow-empty", "-qm", "PR head"]);
    let head = git(&["rev-parse", "HEAD"]);
    git(&["update-ref", "refs/pull/42/head", &head]);
    git(&["checkout", "-qb", "next-base", "main"]);
    fs::write(root.join("red-tree"), "").unwrap();
    git(&["add", "red-tree"]);
    git(&["commit", "-qm", "base B fails tree checks"]);
    let base_b = git(&["rev-parse", "HEAD"]);

    fs::create_dir(root.join(".loom")).unwrap();
    fs::write(
        root.join(".loom/config.json"),
        r#"{"merge":{"treeChecks":["test ! -e red-tree"]}}"#,
    )
    .unwrap();
    fs::write(root.join("forge-helpers.sh"), CREDENTIAL_HELPERS).unwrap();
    let gh = root.join("gh");
    fs::write(
        &gh,
        r#"#!/usr/bin/env bash
set -eu
[[ "$1" == api && "$2" == repos/owner/repo/pulls/42/merge && "$3" == -X && "$4" == PUT ]]
git rev-parse refs/heads/main >> writes
if [[ "$(wc -l < writes)" == 1 ]]; then
  git update-ref refs/heads/main refs/heads/next-base
  echo "gh: Resource not accessible by integration (HTTP 403)" >&2
  exit 1
fi
touch merged
"#,
    )
    .unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(root.to_owned())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let daemon = |subcommand| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
        cmd.current_dir(root)
            .env_remove("LOOM_MERGE_RETRY_GUARD")
            .args(["merge-pr", subcommand, "--repo", "owner/repo", "--pr", "42"]);
        cmd
    };
    let check = || {
        daemon("tree-checks")
            .args([
                "--head-sha",
                &head,
                "--base-ref",
                "main",
                "--dry-run",
                "--report-base-sha",
            ])
            .output()
            .unwrap()
    };
    let checked = check();
    assert!(checked.status.success(), "{checked:?}");
    assert_eq!(
        String::from_utf8(checked.stdout).unwrap(),
        format!("LOOM-TREE-CHECKS-BASE {base_a}\nLOOM-TREE-CHECKS-CLEAN\n")
    );

    let execute = |helpers: &Path| {
        daemon("merge-exec")
            .env("PATH", &path)
            .env("REPO_ROOT", root)
            .env("MUTATION", "")
            .env("REAL_HELPERS", merge_pr_path().with_file_name("lib/forge-helpers.sh"))
            .args([
                "--precondition-sha",
                &head,
                "--tree-checks-declared",
                "--max-retries",
                "1",
            ])
            .arg("--forge-helpers")
            .arg(helpers)
            .output()
            .unwrap()
    };
    let out = execute(&root.join("forge-helpers.sh"));
    let puts = fs::read_to_string(root.join("writes")).unwrap();
    assert_eq!(git(&["rev-parse", "main"]), base_b);
    let rejected = check();
    assert_eq!(rejected.status.code(), Some(1), "{rejected:?}");
    assert_eq!(out.status.code(), Some(5), "{out:?}, PUT bases: {puts}");
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains("LOOM-MERGE-EXEC HOLD"));
    assert_eq!(puts, format!("{base_a}\n"));

    // A helper without the retry guard cannot safely make even the first call.
    let old_helpers = root.join("old-forge-helpers.sh");
    fs::write(&old_helpers, format!("{CREDENTIAL_HELPERS}\nunset -f _forge_cmd_retry\n")).unwrap();
    let out = execute(&old_helpers);
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    assert_eq!(fs::read_to_string(root.join("writes")).unwrap(), puts);
}

#[test]
fn tree_checks_refuse_a_named_config_that_cannot_be_read() {
    let tmp = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
        .current_dir(tmp.path())
        .args([
            "merge-pr",
            "tree-checks",
            "--pr",
            "42",
            "--repo",
            "owner/repo",
        ])
        .args([
            "--head-sha",
            "abc",
            "--base-ref",
            "main",
            "--dry-run",
            "--config",
        ])
        .arg(tmp.path().join("missing.json"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("cannot read"), "{out:?}");
}

#[test]
fn live_wrapper_version_skew_matrix_falls_back_safely() {
    let tmp = tempfile::tempdir().unwrap();
    let helpers = write_stub_forge_helpers(tmp.path());
    let real = env!("CARGO_BIN_EXE_loom-daemon");

    // Helper: create a fake binary.
    let mk_bin = |name: &str, body: &str, mode: u32| -> PathBuf {
        let p = tmp.path().join(name);
        fs::write(&p, body).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
        p
    };

    let stale = mk_bin("stale-daemon", "#!/usr/bin/env bash\nexit 2\n", 0o755);
    let older = mk_bin(
        "older-daemon",
        r#"#!/usr/bin/env bash
if [[ "$*" == "merge-pr --help" ]]; then
  printf 'Commands:\n  merge-route  Route a response for merge-exec\n'
  exit 0
fi
echo "unexpected dispatch" >> "$REPO_ROOT/writes"
exit 2
"#,
        0o755,
    );
    let nonexec = mk_bin("nonexec-daemon", "#!/usr/bin/env bash\nexit 0\n", 0o644);
    let muted = mk_bin("muted-daemon", "#!/usr/bin/env bash\nexit 0\n", 0o755);

    // Put a WORKING loom-daemon on a synthetic PATH to prove a pinned unusable
    // LOOM_DAEMON_BIN does NOT silently fall through to PATH.
    let good_path_dir = tmp.path().join("good-path");
    fs::create_dir_all(&good_path_dir).unwrap();
    let path_bin = good_path_dir.join("loom-daemon");
    fs::write(&path_bin, format!("#!/usr/bin/env bash\nexec '{real}' \"$@\"\n")).unwrap();
    fs::set_permissions(&path_bin, fs::Permissions::from_mode(0o755)).unwrap();
    let good_path = format!("{}:/usr/bin:/bin", good_path_dir.display());

    // A PATH with NO loom-daemon at all.
    let empty_path_dir = tmp.path().join("empty-path");
    fs::create_dir_all(&empty_path_dir).unwrap();
    let empty_path = format!("{}:/usr/bin:/bin", empty_path_dir.display());

    let cases: Vec<(&str, String, String)> = vec![
        ("missing_on_path", "UNSET".to_string(), empty_path),
        (
            "verb_absent_from_command_list",
            older.to_string_lossy().into_owned(),
            "-".into(),
        ),
        ("stale_exit_2", stale.to_string_lossy().into_owned(), "-".to_string()),
        ("non_executable", nonexec.to_string_lossy().into_owned(), "-".to_string()),
        (
            "pinned_missing_does_not_use_path",
            tmp.path()
                .join("no-such-bin")
                .to_string_lossy()
                .into_owned(),
            good_path,
        ),
        (
            "muted_exit_0_without_sentinel",
            muted.to_string_lossy().into_owned(),
            "-".to_string(),
        ),
    ];

    for (label, bin_override, path_override) in cases {
        fs::write(tmp.path().join("writes"), "").unwrap();
        let out = Command::new("bash")
            .env("LC_ALL", "C")
            .args(["-c", LIVE_WRAPPER_HARNESS, "harness"])
            .arg(merge_pr_path())
            .arg(&helpers)
            .arg(tmp.path())
            .arg("ok")
            .arg(&bin_override)
            .arg(&path_override)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "skew case {label} should fall back cleanly, not abort: stdout={stdout}\nstderr={stderr}"
        );
        assert!(
            stdout.contains("FALLBACK_ENTERED"),
            "skew case {label} must enter the shell fallback, not claim merged: stdout={stdout}\nstderr={stderr}"
        );
        assert!(
            stdout.contains("WARNING:"),
            "skew case {label} must warn about the unavailable verb: stdout={stdout}\nstderr={stderr}"
        );
        assert_eq!(
            fs::read(tmp.path().join("writes")).unwrap(),
            b"merge\n",
            "skew case {label} must perform exactly one fallback merge"
        );
    }
}

#[test]
fn live_wrapper_never_replays_an_uncertain_merge() {
    let tmp = tempfile::tempdir().unwrap();
    let helpers = write_stub_forge_helpers(tmp.path());
    let proxy = tmp.path().join("proxy");
    fs::write(
        &proxy,
        r#"#!/usr/bin/env bash
if [[ "$*" == *--help* ]]; then exec "$REAL_DAEMON" "$@"; fi
"$REAL_DAEMON" "$@" >/dev/null
rc=$?
case "$BREAK_RESULT" in
  muted) exit "$rc" ;;
  mismatched) echo "LOOM-MERGE-EXEC DONE"; exit "$rc" ;;
  interrupted) kill -KILL "$$" ;;
  trailing) printf 'LOOM-MERGE-EXEC DONE\npartial failure\n'; exit "$rc" ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&proxy, fs::Permissions::from_mode(0o755)).unwrap();
    for (fault, mode) in [
        ("muted", "req_check"),
        ("muted", "ok"),
        ("mismatched", "req_check"),
        ("interrupted", "req_check"),
        ("trailing", "ok"),
    ] {
        fs::write(tmp.path().join("writes"), "").unwrap();
        let out = Command::new("bash")
            .env("REAL_DAEMON", env!("CARGO_BIN_EXE_loom-daemon"))
            .env("BREAK_RESULT", fault)
            .args(["-c", LIVE_WRAPPER_HARNESS, "harness"])
            .arg(merge_pr_path())
            .arg(&helpers)
            .arg(tmp.path())
            .arg(mode)
            .arg(&proxy)
            .arg("-")
            .output()
            .unwrap();
        assert_eq!(fs::read(tmp.path().join("writes")).unwrap(), b"merge\n", "{fault}");
        assert_eq!(out.status.code(), Some(1), "{fault}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("outcome is unknown"),
            "{fault}: {out:?}"
        );
    }
}

#[test]
fn live_wrapper_preserves_the_failed_state_reads_status_and_stderr() {
    let tmp = tempfile::tempdir().unwrap();
    let helpers = write_stub_forge_helpers(tmp.path());
    let expected = Command::new("bash")
        .args([
            "-c",
            "echo 'upstream temporarily unavailable' | jq -r '.merged // false'",
        ])
        .output()
        .unwrap();
    assert!(!expected.status.success());
    let out = Command::new("bash")
        .args(["-c", LIVE_WRAPPER_HARNESS, "harness"])
        .arg(merge_pr_path())
        .arg(&helpers)
        .arg(tmp.path())
        .args(["bad_state", env!("CARGO_BIN_EXE_loom-daemon"), "-"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), expected.status.code());
    assert_eq!(out.stderr, expected.stderr);
    assert_eq!(fs::read(tmp.path().join("writes")).unwrap(), b"merge\n");
}
