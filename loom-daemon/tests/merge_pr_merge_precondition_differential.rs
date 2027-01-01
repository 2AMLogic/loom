//! Differential + real-wrapper tests for `loom-daemon merge-pr
//! merge-precondition` (#8191 slice: the merge-precondition gate as one
//! callable sequence).
//!
//! **Differential against the frozen retired shell**
//! (`tests/fixtures/merge-pr-merge-precondition-retired.sh`): the block
//! and the two functions it called, each a `$(...)` capture around the
//! `required-checks` verb, versus the live `_run_merge_precondition`
//! wrapper extracted from `defaults/scripts/merge-pr.sh`, and versus the
//! same wrapper on a daemon that lacks the verb (the retained shell
//! fallback). All three drive the SAME compiled binary, the same stub `gh`,
//! the same recording forge helpers and byte-identical repositories. Every
//! logging call with the stream it was printed on, the raw stdout and
//! stderr bytes, every `gh` call in order, every forge write in order, the
//! parent pin, the handed-back precondition and the exit code must match,
//! with `compared == 3 * corpus.len()` (no slack), and every scenario also
//! asserts its own expected exit and output, so two equally wrong sides
//! cannot pass.
//!
//! **Version-skew matrix** through the real wrapper under `set -euo
//! pipefail`: a binary that is missing, lacks the verb, or is dispatched and
//! gives no result hands the steps back to the shell — unless a record
//! claimed a forge write, in which case the wrapper stops without a second
//! write; a terminator spelled inside an announced payload is only payload.
//!
//! **The guarded entry point**: the corpus above doubles as it. A refusal,
//! a hold and a moved head each stop the block with no forge write and no
//! return to the merge call; the hold release is written only after the
//! gate passed. The source-order assertions `test-merge-pr-required-checks.sh`
//! and `test-merge-pr-expected-head.sh` still carry for the retained
//! fallback.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn fixture_path() -> PathBuf {
    manifest().join("tests/fixtures/merge-pr-merge-precondition-retired.sh")
}

fn merge_pr_path() -> PathBuf {
    manifest().join("../defaults/scripts/merge-pr.sh")
}

fn tmp(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("loom-merge-precondition-{tag}-"))
        .tempdir()
        .unwrap()
}

/// Every call is logged; each answer comes from the scenario directory.
const GH_STUB: &str = r#"#!/usr/bin/env bash
# Every call is logged; each answer comes from the scenario directory. The
# gate's reads go through `gh api --include`, so their answers carry the
# status line and headers that form returns.
printf '%s\n' "$*" >> "$D/gh.trace"
case "$*" in
  "api --include repos/owner/repo/rules/branches/main"*)
    [[ ! -e "$D/forge.fail" ]] || { echo boom >&2; exit 1; }
    printf 'HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n\r\n'
    cat "$D/rules.json" ;;
  "api graphql "*) : ;;
  "api --include repos/owner/repo/commits/"*"/check-runs"*)
    printf 'HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n\r\n'
    cat "$D/check-runs.json" ;;
  "api repos/owner/repo/commits/"*"/status"*) printf '{"statuses":[],"total_count":0}\n' ;;
  "api --include repos/owner/repo/commits/"*"/status"*)
    printf 'HTTP/2.0 200 OK\r\n\r\n{"statuses":[],"total_count":0}\n' ;;
  "api repos/owner/repo/issues/42/comments --input "*)
    printf 'BYPASS-COMMENT\t%s\n' "$(cat "${!#}")" >> "$D/write.trace"
    printf '{}\n' ;;
  *) echo "unexpected gh call: $*" >&2; exit 1 ;;
esac
"#;

/// `lib/forge-helpers.sh` for the live side: the bridge sources it and calls
/// `forge_get_pr_nocache` and the hold release's two writers, which here only
/// record — in the DRIVER's own formats, so both sides' traces compare.
const HELPERS_STUB: &str = r#"
forge_detect() { :; }
forge_get_pr_nocache() { printf 'HEAD-READ\t%s\t%s\t%s\n' "$1" "$2" "$3" >> "$D/read.trace"; [[ ! -e "$D/head.fail" ]] || return 1; cat "$D/pr.json"; }
forge_gh_comment_rl_safe() { printf 'COMMENT\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "${4:-0}" >> "$D/write.trace"; [[ ! -e "$D/comment.fail" ]] || return 1; }
forge_gh_remove_label_rl_safe() { printf 'REMOVE-LABEL\t%s\t%s\t%s\n' "$1" "$2" "$3" >> "$D/write.trace"; [[ ! -e "$D/label.fail" ]] || return 1; }
"#;

/// One side of the differential. `which` is `retired`, `live` or `fallback`.
const DRIVER: &str = r#"
set -euo pipefail
D="$1"; mp="$2"; fixture="$3"; which="$4"
export D
export PATH="$D/bin:$PATH"
export LOOM_GH_BIN="$D/bin/gh"
export LOOM_DAEMON_BIN="$5"
export _LOOM_FORGE_HELPERS_LIB_DIR="$D"
# shellcheck source=/dev/null
source "$D/scenario.sh"
: > "$D/gh.trace"; : > "$D/out.trace"; : > "$D/write.trace"; : > "$D/read.trace"
RETURNED=0
# The handed-back state is compared only where the script goes on to merge.
trap 'if [[ "$RETURNED" == 1 ]]; then printf "STATE pre=%s pending=%s\n" "${MERGE_PRECONDITION_SHA:-}" "${_HOLD_RELEASE_PENDING:-}" >> "$D/out.trace"; fi' EXIT
# A warning records the stream it was printed on: `>&2` dups stderr onto the
# function's stdout, and then both describe the same pipe.
warning() { if [[ /dev/fd/1 -ef /dev/fd/2 ]]; then printf 'STDERR-WARNING\t%s\n' "$*" >> "$D/out.trace"; else printf 'WARNING\t%s\n' "$*" >> "$D/out.trace"; fi; }
error() { printf 'ERROR\t%s\n' "$*" >> "$D/out.trace"; exit 1; }
info() { printf 'INFO\t%s\n' "$*" >> "$D/out.trace"; }
success() { printf 'SUCCESS\t%s\n' "$*" >> "$D/out.trace"; }
forge_get_pr_nocache() { printf 'HEAD-READ\t%s\t%s\t%s\n' "$1" "$2" "$3" >> "$D/read.trace"; [[ ! -e "$D/head.fail" ]] || return 1; cat "$D/pr.json"; }
forge_gh_comment_rl_safe() { printf 'COMMENT\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "${4:-0}" >> "$D/write.trace"; [[ ! -e "$D/comment.fail" ]] || return 1; }
forge_gh_remove_label_rl_safe() { printf 'REMOVE-LABEL\t%s\t%s\t%s\n' "$1" "$2" "$3" >> "$D/write.trace"; [[ ! -e "$D/label.fail" ]] || return 1; }
_mp_daemon_roll_hint() { :; }
RED=$'\033[0;31m'; NC=$'\033[0m'
case "$which" in
  retired)
    # shellcheck source=/dev/null
    source "$fixture"
    _retired_merge_precondition ;;
  live|fallback)
    # The live wrapper and the live top-level dispatch, as merge-pr.sh runs them.
    awk '/^_run_merge_precondition\(\) \{/ { on=1 }
         on { print }
         on && /^}$/ { exit }' "$mp" > "$D/wrapper.sh"
    if [[ "$which" == live ]]; then
      awk '/^_MP_WRITE_CLAIMED=false; _MP_RC=0$/ { on=1 }
           on && /^MERGE_PRECONDITION_SHA="\$PR_HEAD_SHA"$/ { exit }
           on { print }' "$mp" >> "$D/wrapper.sh"
      # The retained steps stand in as one marker: a resolved run never reaches them.
      printf '%s\n' 'echo "FALLBACK" >> "$D/out.trace"' 'MERGE_PRECONDITION_SHA=shell-fallback' 'fi' 'unset _MP_RC _MP_WRITE_CLAIMED' >> "$D/wrapper.sh"
    else
      awk '/^_MP_WRITE_CLAIMED=false; _MP_RC=0$/ { on=1 }
           on { print }
           on && /^unset _MP_RC _MP_WRITE_CLAIMED$/ { ok=1; exit }
           END { if (!ok) exit 99 }' "$mp" >> "$D/wrapper.sh"
      awk '/^_check_expected_head\(\) \{/ || /^_check_required_checks\(\) \{/ || /^_check_verdict_label_contradiction\(\) \{/ || /^_apply_champion_hold_release\(\) \{/ { print }' "$mp" > "$D/retained.sh"
      # shellcheck source=/dev/null
      source "$D/retained.sh"
    fi
    # shellcheck source=/dev/null
    source "$D/wrapper.sh" ;;
  *) echo "unknown side: $which" >&2; exit 99 ;;
esac
RETURNED=1
printf 'RETURNED\n' >> "$D/out.trace"
"#;

/// A daemon that answers from files: `help.txt` for the probe, `reply.txt`
/// with `REPLY_RC` for the dispatch. Every call is logged.
const FAKE_DAEMON: &str = r#"#!/usr/bin/env bash
printf '%s\n' "$*" >> "$D/dispatch.trace"
if [[ "$1" == merge-pr && "$2" == --help ]]; then cat "$D/help.txt"; exit 0; fi
cat "$D/reply.txt"
exit "${REPLY_RC:-0}"
"#;

const HELP_WITH_VERB: &str = "  merge-exec  x\n  merge-precondition  The gate\n  merge-route  y\n";
const HELP_WITHOUT_VERB: &str = "  merge-exec  x\n  merge-route  y\n";
const DONE: &str = "LOOM-MERGE-PRECONDITION DONE";

const CLEAN_RUNS: &str = r#"{"total_count":1,"check_runs":[{"name":"lint","status":"completed","conclusion":"success","started_at":"2026-10-11T10:00:00Z"}]}"#;
const RED_RUNS: &str = r#"{"total_count":1,"check_runs":[{"name":"lint","status":"completed","conclusion":"failure","started_at":"2026-10-11T10:00:00Z"}]}"#;
const NO_RUNS: &str = r#"{"total_count":0,"check_runs":[]}"#;
const LINT_REQUIRED: &str = r#"[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"lint"}]}}]"#;
const PENDING_RUNS: &str = r#"{"total_count":1,"check_runs":[{"name":"lint","status":"in_progress","started_at":"2026-10-11T10:00:00Z"}]}"#;
/// #15371: settled by `conclusion` + `completed_at` while `status` lags.
const DISAGREEING_RUNS: &str = r#"{"total_count":1,"check_runs":[{"name":"lint","status":"in_progress","conclusion":"success","started_at":"2026-11-24T17:28:46Z","completed_at":"2026-11-24T17:28:53Z"}]}"#;

const HOLD_BODY: &str = "## Champion Hold Released\n\n<!-- champion:hold-release operator=alice -->\nsecond line of the audit body";

/// What a scenario's forge answers, the flags the script was given, and what
/// the block must do. `expect` are substrings of the combined output.
#[derive(Clone)]
struct Scenario {
    name: &'static str,
    /// The uncached PR read's document; `None` = the read failed.
    pr_doc: Option<&'static str>,
    /// `$PR_HEAD_SHA` is empty too, so no head is known at all.
    blank_first_head: bool,
    expected: Expected,
    /// The `rules/branches/<base>` answer: the branch requires `lint`.
    rules: &'static str,
    check_runs: &'static str,
    forge_fail: bool,
    allow_red: &'static [&'static str],
    allow_missing: &'static [&'static str],
    dry_run: bool,
    cleanup: bool,
    release_hold: bool,
    pending: bool,
    comment_fail: bool,
    label_fail: bool,
    pin_written: bool,
    branch_exists: bool,
    gitea: bool,
    exit: i32,
    expect: &'static [&'static str],
    refute: &'static [&'static str],
    /// The parent pin after the run: `__FIRST__`, `__FRESH__` or `none`;
    /// empty = not asserted.
    pin: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expected {
    /// `$PR_HEAD_SHA`, the script's first read.
    First,
    /// The fresh head the uncached read answered.
    Fresh,
}

impl Scenario {
    fn base(name: &'static str) -> Self {
        Self {
            name,
            pr_doc: None,
            blank_first_head: false,
            expected: Expected::Fresh,
            rules: LINT_REQUIRED,
            check_runs: CLEAN_RUNS,
            forge_fail: false,
            allow_red: &[],
            allow_missing: &[],
            dry_run: false,
            cleanup: true,
            release_hold: false,
            pending: false,
            comment_fail: false,
            label_fail: false,
            pin_written: false,
            branch_exists: true,
            gitea: false,
            exit: 0,
            expect: &[],
            refute: &[],
            pin: "",
        }
    }
}

const FIRST_PR_DOC: &str = r#"{"head":{"sha":"__FIRST__"}}"#;
const FRESH_PR_DOC: &str = r#"{"head":{"sha":"__FRESH__"}}"#;

fn corpus() -> Vec<Scenario> {
    let mut v = Vec::new();
    let mut s = Scenario::base("clean-fresh-head");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.expect = &[
        "STATE pre=__FRESH__ pending=false",
        "HEAD-READ\towner/repo\t42\tgh",
    ];
    v.push(s);

    let mut s = Scenario::base("head-read-fails");
    s.expected = Expected::First;
    s.expect = &["STATE pre=__FIRST__ pending=false"];
    s.refute = &["WARNING", "ERROR"];
    v.push(s);

    for (name, doc) in [
        ("head-doc-unparseable", Some("{not json")),
        ("head-doc-empty-object", Some("{}")),
        ("head-doc-null-sha", Some(r#"{"head":{"sha":null}}"#)),
    ] {
        let mut s = Scenario::base(name);
        s.pr_doc = doc;
        s.expected = Expected::First;
        s.expect = &["STATE pre=__FIRST__ pending=false"];
        v.push(s);
    }

    let mut s = Scenario::base("pin-matches-fresh-head");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.expect = &["STATE pre=__FRESH__ pending=false"];
    v.push(s);

    let mut s = Scenario::base("pin-matches-first-head-read-fails");
    s.pr_doc = None;
    s.expected = Expected::First;
    s.expect = &["STATE pre=__FIRST__ pending=false"];
    v.push(s);

    let mut s = Scenario::base("moved-head-exits-8");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.expected = Expected::First;
    s.pending = true;
    s.exit = 8;
    s.expect = &[
        "LOOM-EXPECTED-HEAD-MISMATCH pr=42 expected=__FIRST__ actual=__FRESH__\n",
        "Error: Merge refused: PR #42 head is __FRESH__, not the --expected-head __FIRST__ the caller evaluated (#11859). Nothing was merged or written; re-evaluate the current head.",
    ];
    v.push(s);

    let mut s = Scenario::base("pin-when-both-heads-are-unreadable");
    s.blank_first_head = true;
    s.exit = 8;
    s.expect = &[
        "LOOM-EXPECTED-HEAD-MISMATCH pr=42 expected=__FRESH__ actual=unknown\n",
        "head is unreadable, not the --expected-head __FRESH__",
    ];
    v.push(s);

    let mut s = Scenario::base("red-required-context-refuses");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.check_runs = RED_RUNS;
    s.pending = true;
    s.exit = 1;
    s.expect = &[
        "ERROR\tMerge blocked: PR #42's head __FRESH__ has required status-check context(s) that concluded red: `lint` (failure) (#10688).",
    ];
    v.push(s);

    let mut s = Scenario::base("missing-required-context-holds");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.check_runs = NO_RUNS;
    s.pending = true;
    s.exit = 5;
    s.expect = &[
        "STDERR-WARNING\tMerge held: PR #42 — required status-check context(s) not concluded green on head __FRESH__: `lint` (not reported) (#10688).",
        "STDERR-WARNING\tExiting 5: not merged this pass (#10688). Re-attempt on a later pass.\n",
    ];
    s.refute = &["--release-hold:", "COMMENT\t", "REMOVE-LABEL\t"];
    v.push(s);

    let mut s = Scenario::base("pending-required-context-holds");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.check_runs = PENDING_RUNS;
    s.exit = 5;
    s.expect = &["`lint` (in_progress)", "Exiting 5"];
    s.refute = &["--release-hold:"];
    v.push(s);

    let mut s = Scenario::base("hold-under-release-hold-keeps-the-hold");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.check_runs = NO_RUNS;
    s.release_hold = true;
    s.pending = true;
    s.exit = 5;
    s.expect = &[
        "STDERR-WARNING\t--release-hold: the Champion hold on PR #42 was NOT released (loom:blocked left in place, no audit comment). The hold stands, so nothing merges on its own: clear it with a 'clear the hold — <why>' comment or apply loom:auto-merge-ok, then re-run --release-hold once the required context reports.\n",
    ];
    s.refute = &["COMMENT\t", "REMOVE-LABEL\t", "BYPASS-COMMENT"];
    v.push(s);

    let mut s = Scenario::base("allowed-red-context-is-audited");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.check_runs = RED_RUNS;
    s.allow_red = &["lint"];
    s.expect = &[
        "WARNING\tPR #42: red required context(s) `lint` (failure) overridden by --allow-red-required (#10688).\n",
        "BYPASS-COMMENT\t{\"body\":\"## Merge Proceeded Over Red Required Check(s)",
        "STATE pre=__FRESH__ pending=false",
    ];
    v.push(s);

    let mut s = Scenario::base("allowed-missing-context-is-audited");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.check_runs = NO_RUNS;
    s.allow_missing = &["lint"];
    s.expect = &[
        "WARNING\tPR #42: missing/pending required context(s) `lint` (not reported) overridden by --allow-missing-required (#17273).\n",
        "BYPASS-COMMENT\t{\"body\":\"## Merge Proceeded Over Missing/Pending Required Check(s)",
    ];
    v.push(s);

    let mut s = Scenario::base("allowed-missing-never-lifts-a-red-context");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.check_runs = RED_RUNS;
    s.allow_missing = &["lint"];
    s.exit = 1;
    s.expect = &["ERROR\tMerge blocked:"];
    s.refute = &["BYPASS-COMMENT"];
    v.push(s);

    let mut s = Scenario::base("allowed-red-for-one-context-admits-no-other");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.check_runs = RED_RUNS;
    s.allow_red = &["other"];
    s.exit = 1;
    s.expect = &["`lint` (failure)"];
    v.push(s);

    let mut s = Scenario::base("hold-release-writes-comment-then-label");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.pending = true;
    s.expect = &[
        "COMMENT\towner/repo\t42\t## Champion Hold Released\n\n<!-- champion:hold-release operator=alice -->\nsecond line of the audit body\t1\n",
        "REMOVE-LABEL\towner/repo\t42\tloom:blocked\n",
        "SUCCESS\tReleased Champion hold on PR #42 as @alice\n",
        "STATE pre=__FRESH__ pending=false",
    ];
    v.push(s);

    let mut s = Scenario::base("hold-release-comment-fails");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.pending = true;
    s.comment_fail = true;
    s.exit = 1;
    s.expect = &[
        "ERROR\t--release-hold: could not post the audit comment on PR #42; loom:blocked was NOT removed.\n",
        "COMMENT\towner/repo\t42\t",
    ];
    s.refute = &["REMOVE-LABEL\t", "SUCCESS\t"];
    v.push(s);

    let mut s = Scenario::base("hold-release-label-removal-fails");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.pending = true;
    s.label_fail = true;
    s.exit = 1;
    s.expect = &[
        "ERROR\t--release-hold: audit comment posted but could not remove loom:blocked from PR #42; remove it and re-run.\n",
        "REMOVE-LABEL\towner/repo\t42\tloom:blocked\n",
    ];
    s.refute = &["SUCCESS\t"];
    v.push(s);

    let mut s = Scenario::base("hold-release-is-not-written-past-a-red-gate");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.check_runs = RED_RUNS;
    s.pending = true;
    s.exit = 1;
    s.expect = &["ERROR\tMerge blocked:"];
    s.refute = &["COMMENT\t", "REMOVE-LABEL\t"];
    v.push(s);

    let mut s = Scenario::base("hold-release-is-not-written-past-a-moved-head");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.expected = Expected::First;
    s.pending = true;
    s.exit = 8;
    s.refute = &["COMMENT\t", "REMOVE-LABEL\t"];
    v.push(s);

    let mut s = Scenario::base("dry-run-clean");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.dry_run = true;
    s.expect = &[
        "INFO\t[dry-run] Would merge PR #42 (squash) and delete remote branch 'feature/issue-42'\n",
        "INFO\t[dry-run] Would clean up local worktree\n",
        "INFO\t[dry-run] Would delete local branch 'feature/issue-42'\n",
    ];
    s.refute = &["RETURNED", "STATE "];
    v.push(s);

    let mut s = Scenario::base("dry-run-no-cleanup-worktree");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.dry_run = true;
    s.cleanup = false;
    s.expect = &[
        "INFO\t[dry-run] --no-cleanup-worktree: would leave local worktree and local branch 'feature/issue-42' in place\n",
    ];
    s.refute = &["Would clean up local worktree"];
    v.push(s);

    let mut s = Scenario::base("dry-run-without-a-local-branch");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.dry_run = true;
    s.branch_exists = false;
    s.expect = &["INFO\t[dry-run] Would clean up local worktree\n"];
    s.refute = &["Would delete local branch"];
    v.push(s);

    let mut s = Scenario::base("dry-run-reports-a-refusal");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.dry_run = true;
    s.check_runs = RED_RUNS;
    s.expect = &[
        "WARNING\t[dry-run] Would BLOCK merge of PR #42: Merge blocked: PR #42's head __FRESH__ has required status-check context(s) that concluded red",
        "INFO\t[dry-run] Would merge PR #42",
    ];
    s.refute = &["BYPASS-COMMENT", "ERROR\t"];
    v.push(s);

    let mut s = Scenario::base("dry-run-reports-a-hold");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.dry_run = true;
    s.check_runs = NO_RUNS;
    s.release_hold = true;
    s.expect = &["WARNING\t[dry-run] Would HOLD merge of PR #42 (exit 5): Merge held: PR #42 — "];
    s.refute = &["STDERR-WARNING", "COMMENT\t", "REMOVE-LABEL\t", "Exiting 5"];
    v.push(s);

    let mut s = Scenario::base("dry-run-overrides-are-reported-not-posted");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.dry_run = true;
    s.check_runs = RED_RUNS;
    s.allow_red = &["lint"];
    s.expect = &["WARNING\tPR #42: red required context(s) `lint` (failure) overridden by --allow-red-required (#10688).\n"];
    s.refute = &["BYPASS-COMMENT", "Would BLOCK"];
    v.push(s);

    // The review-signal guards never leave a release pending under --dry-run,
    // so a dry run reaches this block with nothing to write. (The verb itself
    // refuses to write a pending release under --dry-run even if asked; its
    // unit test pins that unreachable state.)
    let mut s = Scenario::base("dry-run-release-hold-writes-nothing");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.dry_run = true;
    s.release_hold = true;
    s.refute = &["COMMENT\t", "REMOVE-LABEL\t", "Would release"];
    v.push(s);

    let mut s = Scenario::base("unreadable-forge-refuses");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.forge_fail = true;
    s.exit = 1;
    s.expect = &[
        "ERROR\tMerge blocked: PR #42's required-context conclusion gate (#10688) could not read the forge: ",
        "An unreadable gate is not permission to merge; re-run once the forge API is healthy.\n",
    ];
    v.push(s);

    let mut s = Scenario::base("dry-run-reports-an-unreadable-forge");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.dry_run = true;
    s.forge_fail = true;
    s.expect = &["WARNING\t[dry-run] Would BLOCK merge of PR #42: Merge blocked: PR #42's required-context conclusion gate (#10688) could not read the forge"];
    v.push(s);

    let mut s = Scenario::base("gitea-skips-the-github-only-gate");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.gitea = true;
    s.forge_fail = true;
    s.expect = &["STATE pre=__FRESH__ pending=false"];
    s.refute = &["rules/branches"];
    v.push(s);

    let mut s = Scenario::base("status-disagreement-is-noted-on-stderr");
    s.pr_doc = Some(FRESH_PR_DOC);
    s.check_runs = DISAGREEING_RUNS;
    s.expect = &["required check `lint` reported status `in_progress` with conclusion `success` and completed_at set; treating as settled (#15371)."];
    s.refute = &["WARNING\t", "ERROR\t"];
    v.push(s);

    for (name, dry_run, doc, pin, expect_pin) in [
        (
            "parent-pin-follows-the-merged-head",
            false,
            Some(FRESH_PR_DOC),
            true,
            "__FRESH__",
        ),
        (
            "parent-pin-stays-when-the-head-did-not-move",
            false,
            Some(FIRST_PR_DOC),
            true,
            "__FIRST__",
        ),
        (
            "parent-pin-is-never-written-in-a-dry-run",
            true,
            Some(FRESH_PR_DOC),
            true,
            "__FIRST__",
        ),
        ("no-pin-no-re-pin", false, Some(FRESH_PR_DOC), false, "none"),
    ] {
        let mut s = Scenario::base(name);
        s.pr_doc = doc;
        s.dry_run = dry_run;
        s.pin_written = pin;
        s.pin = expect_pin;
        s.expected = match doc {
            Some(FIRST_PR_DOC) => Expected::First,
            _ => Expected::Fresh,
        };
        v.push(s);
    }
    v
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Observed {
    rc: i32,
    trace: String,
    stdout: String,
    stderr: String,
    gh: String,
    writes: String,
    reads: String,
    pin: String,
}

impl Observed {
    fn everything(&self) -> String {
        format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            self.trace, self.stdout, self.stderr, self.gh, self.writes, self.reads
        )
    }
}

fn git(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "loom-test")
        .env("GIT_AUTHOR_EMAIL", "loom-test@example.invalid")
        .env("GIT_COMMITTER_NAME", "loom-test")
        .env("GIT_COMMITTER_EMAIL", "loom-test@example.invalid")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

/// Two empty commits at fixed instants: the same SHAs in every repository,
/// so both sides of the differential name the same objects and `git
/// update-ref` can write them.
fn seed_repo(repo: &Path) -> (String, String) {
    fs::create_dir_all(repo).unwrap();
    let init = git(repo, &["init", "-q", "-b", "main"]);
    assert!(init.status.success(), "git init: {:?}", String::from_utf8_lossy(&init.stderr));
    let mut shas = Vec::new();
    for (i, message) in ["first", "fresh"].iter().enumerate() {
        let stamp = format!("2026-01-01T00:00:0{i}Z +0000");
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "loom-test")
            .env("GIT_AUTHOR_EMAIL", "loom-test@example.invalid")
            .env("GIT_COMMITTER_NAME", "loom-test")
            .env("GIT_COMMITTER_EMAIL", "loom-test@example.invalid")
            .env("GIT_AUTHOR_DATE", &stamp)
            .env("GIT_COMMITTER_DATE", &stamp)
            .current_dir(repo)
            .args(["commit", "-q", "--allow-empty", "-m", message])
            .output()
            .unwrap();
        assert!(out.status.success(), "git commit: {:?}", String::from_utf8_lossy(&out.stderr));
        shas.push(
            String::from_utf8_lossy(&git(repo, &["rev-parse", "HEAD"]).stdout)
                .trim()
                .to_string(),
        );
    }
    (shas[0].clone(), shas[1].clone())
}

/// Drop everything ambient that could route a forge call or alter the run.
fn clean_env(cmd: &mut Command) -> &mut Command {
    for (k, _) in std::env::vars_os() {
        let name = k.to_string_lossy();
        if name.starts_with("LOOM_") || name.starts_with("GH_") || name.starts_with("GITHUB_") {
            cmd.env_remove(&k);
        }
    }
    cmd.env("LC_ALL", "C")
}

fn write_exec(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn fill(text: &str, first: &str, fresh: &str) -> String {
    text.replace("__FIRST__", first).replace("__FRESH__", fresh)
}

fn stage(dir: &Path, sc: &Scenario, first: &str, fresh: &str) {
    fs::create_dir_all(dir.join("bin")).unwrap();
    write_exec(&dir.join("bin/gh"), GH_STUB);
    fs::write(dir.join("forge-helpers.sh"), HELPERS_STUB).unwrap();
    fs::write(dir.join("rules.json"), sc.rules).unwrap();
    fs::write(dir.join("check-runs.json"), sc.check_runs).unwrap();
    fs::write(dir.join("pr.json"), fill(sc.pr_doc.unwrap_or("{}"), first, fresh)).unwrap();
    fs::write(dir.join("hold-body"), HOLD_BODY).unwrap();
    let on = |flag: &str| match flag {
        "head.fail" => sc.pr_doc.is_none(),
        "forge.fail" => sc.forge_fail,
        "comment.fail" => sc.comment_fail,
        "label.fail" => sc.label_fail,
        _ => unreachable!(),
    };
    for flag in ["head.fail", "forge.fail", "comment.fail", "label.fail"] {
        if on(flag) {
            fs::write(dir.join(flag), "").unwrap();
        }
    }
    let bash_array = |name: &str, items: &'static [&'static str]| {
        items
            .iter()
            .map(|c| format!("{name}+=({c:?})"))
            .collect::<Vec<_>>()
            .join("; ")
    };
    let scenario = format!(
        r#"REPO_NWO=owner/repo
PR_NUMBER=42
PR_HEAD_SHA='{}'
PR_JSON='{{"base":{{"ref":"main"}}}}'
GH=gh
EXPECTED_HEAD_SHA='{}'
PR_BRANCH=feature/issue-42
REPO_MERGE_METHOD=squash
REPO_ROOT="$D/repo"
DEFAULT_BRANCH_NAME=main
FORGE_TYPE={}
DRY_RUN={}
CLEANUP_WORKTREE={}
RELEASE_HOLD={}
ALLOW_RED_REQUIRED=()
ALLOW_MISSING_REQUIRED=()
{}
{}
STACKED_CHILDREN_PIN_WRITTEN={}
_HOLD_RELEASE_PENDING={}
_HOLD_RELEASE_OP=alice
_HOLD_RELEASE_COMMENT="$(cat "$D/hold-body")"
"#,
        if sc.blank_first_head { "" } else { first },
        match sc.expected {
            Expected::First => first,
            Expected::Fresh => fresh,
        },
        if sc.gitea { "gitea" } else { "github" },
        sc.dry_run,
        sc.cleanup,
        sc.release_hold,
        bash_array("ALLOW_RED_REQUIRED", sc.allow_red),
        bash_array("ALLOW_MISSING_REQUIRED", sc.allow_missing),
        sc.pin_written,
        sc.pending,
    );
    fs::write(dir.join("scenario.sh"), scenario).unwrap();
    let repo = dir.join("repo");
    seed_repo(&repo);
    if sc.branch_exists {
        git(&repo, &["branch", "feature/issue-42", first]);
    }
    if sc.pin_written {
        git(&repo, &["update-ref", "refs/loom/parent/feature/issue-42", first]);
    }
}

fn parent_pin(dir: &Path) -> String {
    let out = git(
        &dir.join("repo"),
        &[
            "rev-parse",
            "--verify",
            "-q",
            "refs/loom/parent/feature/issue-42",
        ],
    );
    if out.status.success() {
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    } else {
        "none".to_string()
    }
}

/// Run the DRIVER once. `daemon` is what `LOOM_DAEMON_BIN` names.
fn run_driver(dir: &Path, which: &str, daemon: &Path, env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new("bash");
    cmd.arg("-c").arg(DRIVER).arg("driver");
    clean_env(&mut cmd);
    cmd.envs(env.iter().copied())
        .current_dir(dir)
        .arg(dir)
        .arg(merge_pr_path())
        .arg(fixture_path())
        .arg(which)
        .arg(daemon)
        .output()
        .unwrap()
}

/// The side's own directory, and the private file a comment POST reads its
/// body from (`--input <tmpfile>`: a name neither side chooses).
fn normalize(text: &str, dir: &Path) -> String {
    let text = text.replace(dir.to_string_lossy().as_ref(), "$D");
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(i) = rest.find("--input ") {
        out.push_str(&rest[..i + "--input ".len()]);
        let tail = &rest[i + "--input ".len()..];
        let end = tail.find('\n').unwrap_or(tail.len());
        out.push_str(if tail.starts_with('/') {
            "<body>"
        } else {
            &tail[..end]
        });
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn observe(dir: &Path, out: &Output) -> Observed {
    let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap_or_default();
    Observed {
        rc: out.status.code().unwrap_or(-1),
        trace: read("out.trace"),
        stdout: normalize(&String::from_utf8_lossy(&out.stdout), dir),
        stderr: normalize(&String::from_utf8_lossy(&out.stderr), dir),
        gh: normalize(&read("gh.trace"), dir),
        writes: read("write.trace"),
        reads: read("read.trace"),
        pin: parent_pin(dir),
    }
}

/// A daemon whose `merge-pr --help` does not list the verb: what a host one
/// release behind runs. Everything else passes through to the real binary,
/// which `REAL` names in the environment. Every call is logged.
const OLD_DAEMON: &str = r#"#!/usr/bin/env bash
printf '%s\n' "$*" >> "$D/dispatch.trace"
if [[ "$1" == merge-pr && "$2" == --help ]]; then "$REAL" "$@" 2>/dev/null | grep -Ev '^[[:blank:]]*merge-precondition([[:blank:]]|$)'; exit 0; fi
exec "$REAL" "$@"
"#;

fn real_daemon() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_loom-daemon"))
}

/// The SHAs the corpus names: two empty commits at fixed instants, so every
/// repository the test seeds holds the same two objects.
fn corpus_shas() -> (String, String) {
    let reference = tmp("shas");
    let shas = seed_repo(&reference.path().join("repo"));
    assert_ne!(shas.0, shas.1);
    shas
}

/// `label | help | reply | exit`: a dispatched run that gives no result.
const UNRESOLVED: &[(&str, &str, &str, i32)] = &[
    ("muted: exit 0, nothing said", HELP_WITH_VERB, "", 0),
    ("crashed after a record", HELP_WITH_VERB, "WARNING\tpartial\n", 139),
    ("truncated payload", HELP_WITH_VERB, "WARNING-LINES\t3\na\nb\n", 0),
    (
        "terminator with the wrong exit",
        HELP_WITH_VERB,
        "PRECONDITION\tx\nLOOM-MERGE-PRECONDITION DONE\n",
        1,
    ),
    (
        "BLOCK without its message",
        HELP_WITH_VERB,
        "LOOM-MERGE-PRECONDITION BLOCK\n",
        1,
    ),
    ("text after DONE", HELP_WITH_VERB, "LOOM-MERGE-PRECONDITION DONE\nmore\n", 0),
    ("unknown record", HELP_WITH_VERB, "WHAT\tx\n", 0),
    ("bad line count", HELP_WITH_VERB, "WARNING-LINES\tx\n", 0),
    ("exit 5 without HOLD", HELP_WITH_VERB, "", 5),
];

#[test]
fn the_rust_gate_matches_the_frozen_shell_and_the_fallback() {
    let (first, fresh) = corpus_shas();
    let corpus = corpus();
    assert!(corpus.len() >= 37, "the corpus shrank: {}", corpus.len());

    let mut compared = 0usize;
    for sc in &corpus {
        let dir = tmp(sc.name);
        let mut sides = Vec::new();
        for which in ["retired", "live", "fallback"] {
            let side = dir.path().join(which);
            fs::create_dir_all(&side).unwrap();
            stage(&side, sc, &first, &fresh);
            // Both sides of the comparison read the same first and fresh heads.
            let real = real_daemon().to_string_lossy().into_owned();
            let (daemon, env): (PathBuf, Vec<(&str, &str)>) = if which == "fallback" {
                let old = side.join("bin/old-daemon");
                write_exec(&old, OLD_DAEMON);
                (old, vec![("REAL", real.as_str())])
            } else {
                (PathBuf::from(&real), Vec::new())
            };
            let out = run_driver(&side, which, &daemon, &env);
            sides.push((which, observe(&side, &out)));
        }

        for (which, observed) in &sides {
            let all = observed.everything();
            assert_eq!(observed.rc, sc.exit, "{which}/{}: exit\n{all}", sc.name);
            for needle in sc.expect {
                let needle = fill(needle, &first, &fresh);
                assert!(all.contains(&needle), "{which}/{}: missing {needle:?}\n{all}", sc.name);
            }
            for needle in sc.refute {
                let needle = fill(needle, &first, &fresh);
                assert!(
                    !all.contains(&needle),
                    "{which}/{}: unexpected {needle:?}\n{all}",
                    sc.name
                );
            }
            if !sc.pin.is_empty() {
                assert_eq!(
                    observed.pin,
                    fill(sc.pin, &first, &fresh),
                    "{which}/{}: parent pin",
                    sc.name
                );
            }
        }
        let retired = &sides[0].1;
        for (which, observed) in &sides[1..] {
            assert_ne!(which, &"retired");
            assert_eq!(
                observed,
                retired,
                "{which}/{} differs from the frozen shell\n--- retired\n{}\n--- {which}\n{}",
                sc.name,
                retired.everything(),
                observed.everything()
            );
            compared += 1;
        }
        let dispatches = fs::read_to_string(dir.path().join("live/dispatch.trace")).ok();
        assert!(
            dispatches.is_none(),
            "{}/live: the real binary was dispatched through a logger?\n{dispatches:?}",
            sc.name
        );
        assert!(!sides[1].1.trace.contains("FALLBACK"), "{}/live fell back", sc.name);
        let old =
            fs::read_to_string(dir.path().join("fallback/dispatch.trace")).unwrap_or_default();
        let mut calls = old.lines();
        assert_eq!(calls.next(), Some("merge-pr --help"), "{}/fallback: the probe\n{old}", sc.name);
        let gate_ran = sc.exit != 8 && !sc.gitea;
        match (gate_ran, calls.next()) {
            (false, None) => {}
            (true, Some(call)) => assert!(
                call.starts_with("merge-pr required-checks --pr 42 --repo owner/repo --head-sha "),
                "{}/fallback: the retained gate runs through its own verb\n{old}",
                sc.name
            ),
            (_, call) => panic!("{}/fallback: unexpected daemon calls\n{old}\n{call:?}", sc.name),
        }
        assert!(
            calls.next().is_none(),
            "{}/fallback: no merge-precondition dispatch\n{old}",
            sc.name
        );
        compared += 1;
    }
    assert_eq!(compared, 3 * corpus.len());
}

/// Prove the harness can go RED before believing it green: one byte of one
/// side's output, one forge call or one missing fixture must move the verdict.
#[test]
fn the_differential_goes_red_when_a_side_diverges() {
    let (first, fresh) = corpus_shas();
    let sc = {
        let mut sc = Scenario::base("red-proof");
        sc.pr_doc = Some(FRESH_PR_DOC);
        sc.pending = true;
        sc.rules = LINT_REQUIRED;
        sc
    };
    let both = |dir: &Path| {
        let mut sides = Vec::new();
        for which in ["retired", "live"] {
            let side = dir.join(which);
            fs::create_dir_all(&side).unwrap();
            stage(&side, &sc, &first, &fresh);
            let out = run_driver(&side, which, &real_daemon(), &[]);
            sides.push(observe(&side, &out));
        }
        sides
    };
    let dir = tmp("red-proof");
    let sides = both(dir.path());
    assert_eq!(sides[0], sides[1], "the control must be green first");

    let dir = tmp("red-proof-byte");
    let sides = both(dir.path());
    let mut moved = sides[1].clone();
    moved.trace.replace_range(0..1, "X");
    assert_ne!(sides[0], moved, "one byte of output");

    let dir = tmp("red-proof-fixture");
    fs::create_dir_all(dir.path()).unwrap();
    let side = dir.path().join("live");
    stage(&side, &sc, &first, &fresh);
    fs::remove_file(side.join("check-runs.json")).unwrap();
    let out = run_driver(&side, "live", &real_daemon(), &[]);
    let observed = observe(&side, &out);
    assert_ne!(observed, sides[0], "a removed fixture must not read as the same run");
    assert_eq!(
        observed.rc,
        1,
        "the gate refuses rather than reading a missing rollup as clean\n{}",
        observed.everything()
    );
    assert_eq!(
        sides[0].rc,
        0,
        "the control with the fixture in place merged on\n{}",
        sides[0].everything()
    );
}

/// One fake-daemon answer: what the probe lists, what the dispatch prints
/// and how it exits; `daemon: None` = there is no binary at all.
struct Case<'a> {
    help: &'a str,
    reply: &'a str,
    rc: i32,
    daemon: Option<&'a str>,
}

impl Case<'_> {
    /// A daemon that answers `reply` and exits `rc`.
    fn new<'a>(help: &'a str, reply: &'a str, rc: i32) -> Case<'a> {
        Case {
            help,
            reply,
            rc,
            daemon: Some(FAKE_DAEMON),
        }
    }
}

/// Run the live wrapper (the retained steps replaced by one FALLBACK marker)
/// under `set -euo pipefail` against the fake daemon a [`Case`] describes.
fn skew(dir: &Path, sc: &Scenario, shas: &(String, String), case: Case<'_>) -> (i32, Observed) {
    stage(dir, sc, &shas.0, &shas.1);
    let fake = dir.join("bin/fake-daemon");
    if let Some(body) = case.daemon {
        write_exec(&fake, body);
    }
    fs::write(dir.join("help.txt"), case.help).unwrap();
    fs::write(dir.join("reply.txt"), case.reply).unwrap();
    let out = run_driver(dir, "live", &fake, &[("REPLY_RC", &case.rc.to_string())]);
    (out.status.code().unwrap_or(-1), observe(dir, &out))
}

const FALLBACK_WARNING: &str = "WARNING\tThe merge-precondition gate (#8191) gave no result";

fn clean() -> Scenario {
    let mut sc = Scenario::base("skew");
    sc.pr_doc = Some(FRESH_PR_DOC);
    sc
}

#[test]
fn an_older_or_unresolved_daemon_hands_the_steps_to_the_shell() {
    let shas = corpus_shas();

    // A daemon that predates the verb, or none at all: the shell steps, silently.
    for (label, case) in [
        (
            "missing binary",
            Case {
                daemon: None,
                ..Case::new(HELP_WITH_VERB, "", 0)
            },
        ),
        ("lacks the verb", Case::new(HELP_WITHOUT_VERB, "", 0)),
    ] {
        let dir = tmp("older");
        let (code, observed) = skew(dir.path(), &clean(), &shas, case);
        assert_eq!(
            code,
            0,
            "{label}: the shell steps decide, as before\n{}",
            observed.everything()
        );
        assert!(
            observed.trace.contains("FALLBACK\nRETURNED\n"),
            "{label}: the retained steps must run\n{}",
            observed.trace
        );
        assert!(
            observed
                .trace
                .ends_with("STATE pre=shell-fallback pending=false\n"),
            "{label}: the shell steps hand the block back\n{}",
            observed.trace
        );
        assert!(
            !observed.trace.contains(FALLBACK_WARNING),
            "{label}: nothing is said\n{}",
            observed.trace
        );
        assert!(
            !observed.stderr.contains("gave no result"),
            "{label}: nothing is said\n{}",
            observed.stderr
        );
    }

    // Dispatched and no result: said out loud, then the same steps.
    let mut checked = 0;
    for (label, help, reply, rc) in UNRESOLVED {
        let dir = tmp("unresolved");
        let (code, observed) = skew(dir.path(), &clean(), &shas, Case::new(help, reply, *rc));
        assert_eq!(
            code,
            0,
            "{label}: the shell steps decide, as before\n{}",
            observed.everything()
        );
        assert!(
            observed.trace.contains("FALLBACK\nRETURNED\n"),
            "{label}: the retained steps must run\n{}",
            observed.trace
        );
        assert!(
            observed
                .trace
                .ends_with("STATE pre=shell-fallback pending=false\n"),
            "{label}: the shell steps hand the block back\n{}",
            observed.trace
        );
        assert!(
            observed.trace.contains(FALLBACK_WARNING),
            "{label}: said out loud\n{}",
            observed.trace
        );
        assert!(
            observed.gh.is_empty() && observed.writes.is_empty(),
            "{label}: nothing was written\n{}",
            observed.everything()
        );
        checked += 1;
    }
    assert_eq!(checked, UNRESOLVED.len());
}

#[test]
fn a_claimed_write_stops_the_run_without_a_second_one() {
    let shas = corpus_shas();

    for claim in ["HOLD-RELEASE\n", "BYPASS-COMMENT\n"] {
        let dir = tmp("claim");
        let mut sc = clean();
        sc.pending = true;
        let reply = format!("{claim}WARNING\tstarted\n");
        let (code, observed) = skew(dir.path(), &sc, &shas, Case::new(HELP_WITH_VERB, &reply, 139));
        assert_eq!(code, 1, "{claim:?}: the wrapper stops\n{}", observed.everything());
        assert!(
            observed.trace.contains("WARNING\tstarted\n"),
            "records before the claim are still replayed\n{}",
            observed.trace
        );
        assert!(
            observed
                .trace
                .contains("ERROR\tThe merge-precondition gate (#8191) stopped after"),
            "{}",
            observed.trace
        );
        assert!(observed.trace.contains("claimed a forge write"), "{}", observed.trace);
        assert!(observed.trace.contains("Re-run this merge."), "{}", observed.trace);
        assert!(
            !observed.trace.contains("FALLBACK"),
            "the shell steps are not re-run\n{}",
            observed.trace
        );
        assert!(
            observed.reads.is_empty() && observed.writes.is_empty(),
            "{}",
            observed.everything()
        );
    }
}

#[test]
fn each_terminator_carries_its_exit_and_replays_its_records() {
    let shas = corpus_shas();
    let (first, fresh) = (&shas.0, &shas.1);

    // A clean run hands MERGE_PRECONDITION_SHA back and the block returns.
    let dir = tmp("done");
    let reply = format!("PRECONDITION\t{fresh}\n{DONE}\n");
    let (code, observed) = skew(dir.path(), &clean(), &shas, Case::new(HELP_WITH_VERB, &reply, 0));
    assert_eq!(code, 0);
    assert_eq!(
        observed.trace,
        format!("RETURNED\nSTATE pre={fresh} pending=false\n"),
        "the marker block replaced the retained steps"
    );

    // A pending release the daemon completed is no longer pending.
    let dir = tmp("released");
    let mut sc = clean();
    sc.pending = true;
    let reply =
        format!("HOLD-RELEASE\nSUCCESS-LINES\t1\nReleased\nPRECONDITION\t{fresh}\n{DONE}\n");
    let (code, observed) = skew(dir.path(), &sc, &shas, Case::new(HELP_WITH_VERB, &reply, 0));
    assert_eq!(code, 0);
    assert_eq!(
        observed.trace,
        format!("SUCCESS\tReleased\nRETURNED\nSTATE pre={fresh} pending=false\n")
    );

    // Exit 5 replays its warnings on stderr, one call each, and nothing else.
    let dir = tmp("hold");
    let mut sc = clean();
    sc.release_hold = true;
    let reply = "STDERR-WARNING-LINES\t2\nheld\nagain\nSTDERR-WARNING\tExiting 5\nSTDERR-WARNING\tkept\nLOOM-MERGE-PRECONDITION HOLD\n";
    let (code, observed) = skew(dir.path(), &sc, &shas, Case::new(HELP_WITH_VERB, reply, 5));
    assert_eq!(code, 5);
    assert_eq!(
        observed.trace,
        "STDERR-WARNING\theld\nagain\nSTDERR-WARNING\tExiting 5\nSTDERR-WARNING\tkept\n"
    );

    // Exit 8 is the script's own two lines, on the script's two streams.
    let dir = tmp("mismatch");
    let reply = format!(
        "PLAIN\tLOOM-EXPECTED-HEAD-MISMATCH pr=42 expected={first} actual={fresh}\nSTDERR-ERROR\tMerge refused: PR #42 head is {fresh}\nLOOM-MERGE-PRECONDITION HEAD-MISMATCH\n"
    );
    let (code, observed) = skew(dir.path(), &clean(), &shas, Case::new(HELP_WITH_VERB, &reply, 8));
    assert_eq!(code, 8);
    assert_eq!(
        observed.stdout,
        format!("LOOM-EXPECTED-HEAD-MISMATCH pr=42 expected={first} actual={fresh}\n")
    );
    assert_eq!(
        observed.stderr,
        format!("\x1b[0;31mError: Merge refused: PR #42 head is {fresh}\x1b[0m\n")
    );
    assert!(
        observed.trace.is_empty(),
        "no logging call on the exit-8 path\n{}",
        observed.trace
    );

    // A refusal is `error`: the message verbatim, then exit 1.
    let dir = tmp("block");
    let (code, observed) = skew(
        dir.path(),
        &clean(),
        &shas,
        Case::new(HELP_WITH_VERB, "LOOM-MERGE-PRECONDITION BLOCK\nMerge blocked: no\n", 1),
    );
    assert_eq!(code, 1);
    assert_eq!(observed.trace, "ERROR\tMerge blocked: no\n");

    // --dry-run replays the summary and exits 0 before the merge call.
    let dir = tmp("dry");
    let mut sc = clean();
    sc.dry_run = true;
    let (code, observed) = skew(
        dir.path(),
        &sc,
        &shas,
        Case::new(
            HELP_WITH_VERB,
            "INFO\t[dry-run] Would merge PR #42\nLOOM-MERGE-PRECONDITION DRY-RUN\n",
            0,
        ),
    );
    assert_eq!(code, 0);
    assert_eq!(observed.trace, "INFO\t[dry-run] Would merge PR #42\n");

    // Leading tabs and empty texts survive the wire, byte for byte.
    let dir = tmp("bytes");
    let reply = "WARNING\t\nWARNING\t\tlead\tmid\nWARNING\ttail\t\nPRECONDITION-LINES\t2\nc\nd\nLOOM-MERGE-PRECONDITION DONE\n";
    let (code, observed) = skew(dir.path(), &clean(), &shas, Case::new(HELP_WITH_VERB, reply, 0));
    assert_eq!(code, 0);
    assert_eq!(observed.trace, "WARNING\t\nWARNING\t\tlead\tmid\nWARNING\ttail\t\nRETURNED\nSTATE pre=c\nd pending=false\n");
}

#[test]
fn a_terminator_inside_an_announced_payload_is_only_payload() {
    let shas = corpus_shas();
    let dir = tmp("payload");
    let reply = format!(
        "WARNING-LINES\t2\n{DONE}\nLOOM-MERGE-PRECONDITION BLOCK\nPRECONDITION\t{}\n{DONE}\n",
        shas.1
    );
    let (code, observed) = skew(dir.path(), &clean(), &shas, Case::new(HELP_WITH_VERB, &reply, 0));
    assert_eq!(code, 0);
    assert_eq!(
        observed.trace,
        format!("WARNING\t{DONE}\nLOOM-MERGE-PRECONDITION BLOCK\nRETURNED\nSTATE pre={} pending=false\n", shas.1)
    );
}

#[test]
fn the_wrapper_dispatches_the_pending_release_with_its_body_on_stdin() {
    let shas = corpus_shas();
    let dir = tmp("stdin");
    let mut sc = clean();
    sc.pending = true;
    // The fake daemon keeps what it read, so the test sees the body and its
    // lack of a trailing newline.
    let recording =
        FAKE_DAEMON.replace("cat \"$D/reply.txt\"", "cat > \"$D/stdin.txt\"; cat \"$D/reply.txt\"");
    assert_ne!(recording, FAKE_DAEMON);
    let reply = format!("PRECONDITION\t{}\n{DONE}\n", shas.1);
    let (code, observed) = skew(
        dir.path(),
        &sc,
        &shas,
        Case {
            daemon: Some(&recording),
            ..Case::new(HELP_WITH_VERB, &reply, 0)
        },
    );
    assert_eq!(code, 0, "{}", observed.everything());
    assert_eq!(fs::read_to_string(dir.path().join("stdin.txt")).unwrap(), HOLD_BODY);
    let dispatch = fs::read_to_string(dir.path().join("dispatch.trace")).unwrap();
    assert!(
        dispatch.contains("--release-hold-pending --release-operator=alice"),
        "{dispatch}"
    );
    assert!(
        !dispatch.contains("Champion Hold Released"),
        "the body never travels on the command line"
    );
    assert!(
        dispatch.contains(&format!("--repo=owner/repo --pr=42 --head-sha={}", shas.0)),
        "{dispatch}"
    );

    // Without a pending release the verb is not offered one, and reads no stdin.
    let dir = tmp("no-stdin");
    let mut sc = clean();
    sc.dry_run = true;
    let hanging = FAKE_DAEMON
        .replace("cat \"$D/reply.txt\"", "printf 'INFO\\tx\\nLOOM-MERGE-PRECONDITION DRY-RUN\\n'");
    assert_ne!(hanging, FAKE_DAEMON);
    let (code, observed) = skew(
        dir.path(),
        &sc,
        &shas,
        Case {
            daemon: Some(&hanging),
            ..Case::new(HELP_WITH_VERB, "", 0)
        },
    );
    assert_eq!(code, 0, "{}", observed.everything());
    let dispatch = fs::read_to_string(dir.path().join("dispatch.trace")).unwrap();
    assert!(!dispatch.contains("release-hold-pending"), "{dispatch}");
}

/// #17954: the label guards ran on the labels the script read first, and a
/// reservation written since moves no SHA. Only the last PR read shows it, on
/// the daemon's gate and on the retained shell steps alike.
#[test]
fn a_reservation_that_arrives_mid_run_stops_the_merge() {
    // Run the whole installed script. The initial guards see only approval.
    // A second worker then adds the reservation without changing the head.
    const INITIAL: &str = r#"{"state":"open","merged":false,"head":{"sha":"__FRESH__","ref":"feature/issue-42"},"base":{"ref":"main"},"labels":[{"name":"loom:pr"}]}"#;
    const DAEMON: &str = r#"#!/usr/bin/env bash
case "$1 $2" in
  "merge-pr --help")
    printf '  pre-merge-guards\n  review-signal-guards\n'
    if [[ "$SIDE" == live ]]; then echo '  merge-precondition'; fi ;;
  "merge-pr pre-merge-guards") echo 'LOOM-PRE-MERGE-GUARDS DONE' ;;
  "merge-pr review-signal-guards")
    [[ "$(cat)" == loom:pr ]] || exit 99
    jq '.labels += [{"name":"loom:sequenced"}]' "$D/pr.json" > "$D/held.json"
    mv "$D/held.json" "$D/pr.json"
    echo 'LOOM-REVIEW-SIGNAL-GUARDS DONE' ;;
  "merge-pr merge-exec") echo merge >> "$D/write.trace"; exit 99 ;;
  "merge-pr merge-precondition"|"merge-pr verdict-contradiction")
    echo "$2" >> "$D/dispatch.trace"; exec "$REAL" "$@" ;;
  "merge-pr pr-state"|"merge-pr-refs "*) exec "$REAL" "$@" ;;
  *) exit 99 ;;
esac
"#;
    const LIB: &str = r#"
_LOOM_FORGE_HELPERS_LIB_DIR="$D/lib"
forge_detect() { FORGE_TYPE=github; }
loom_write_repo() { echo owner/repo; }
forge_detect_merge_method() { echo merge; }
check_branch_name() { [[ "$1" == feature/issue-42 ]]; }
forge_merge_pr() { echo merge >> "$D/write.trace"; exit 99; }
"#;
    let (first, head) = corpus_shas();
    let mut sc = Scenario::base("reserved-mid-run");
    sc.pr_doc = Some(INITIAL);
    for which in ["live", "fallback"] {
        let dir = tmp("reserved");
        let d = dir.path();
        stage(d, &sc, &first, &head);
        fs::copy(merge_pr_path(), d.join("merge-pr.sh")).unwrap();
        fs::create_dir(d.join("lib")).unwrap();
        fs::write(d.join("lib/forge-helpers.sh"), format!("{HELPERS_STUB}{LIB}")).unwrap();
        fs::write(d.join("lib/branch-landed.sh"), "").unwrap();
        fs::write(d.join("lib/default-branch.sh"), "loom_default_branch() { echo main; }").unwrap();
        write_exec(&d.join("bin/daemon"), DAEMON);
        let out = clean_env(&mut Command::new("bash"))
            .current_dir(d.join("repo"))
            .env("D", d)
            .env("SIDE", which)
            .env("REAL", real_daemon())
            .env("LOOM_DAEMON_BIN", d.join("bin/daemon"))
            .env("LOOM_GH_BIN", d.join("bin/gh"))
            .env(
                "PATH",
                format!("{}:{}", d.join("bin").display(), std::env::var("PATH").unwrap()),
            )
            .arg(d.join("merge-pr.sh"))
            .args(["42", "--expected-head", &head])
            .output()
            .unwrap();
        let seen = observe(d, &out);
        assert_eq!(seen.rc, 7, "{which}: {}", seen.everything());
        let gate = if which == "live" {
            "merge-precondition"
        } else {
            "verdict-contradiction"
        };
        assert_eq!(fs::read_to_string(d.join("dispatch.trace")).unwrap().trim(), gate);
        assert_eq!(seen.reads.lines().count(), 2, "{which}");
        assert!(seen.everything().contains("LOOM-SEQUENCED-HOLD pr=42"), "{which}");
        assert_eq!(seen.writes, "", "{which}: a forge write was sent");
    }
}
