//! Differential + real-wrapper tests for `loom-daemon merge-pr
//! review-signal-guards` (#8191 slice: the review-signal guards as one
//! callable sequence).
//!
//! 1. **Differential against the frozen retired shell**
//!    (`tests/fixtures/merge-pr-review-signal-guards-retired.sh`): the three
//!    guards, each a verb capture or a forge read of its own, versus the live
//!    `_run_review_signal_guards` wrapper extracted from
//!    `defaults/scripts/merge-pr.sh`. Both drive the SAME compiled binary, the
//!    same stub `gh` and the same recording forge-write stub. Every
//!    `warning`/`error` call (as one call, not per line), the stream each was
//!    printed on, every forge call in order, the override audit comment, the
//!    deferred hold release, the label set after the strip and the exit code
//!    must match, with `compared == corpus.len()` (no slack).
//! 2. **Version-skew matrix** through the real wrapper under `set -euo
//!    pipefail`: a binary that is missing, lacks the verb, or is dispatched
//!    and gives no result hands the three guards back to the shell, without
//!    posting a second override comment; a terminator spelled inside an
//!    announced payload is only payload.
//! 3. **The guarded entry point**, table-driven: each guard's refusal and the
//!    sequencing hold stop the script at the dispatch with no forge write; an
//!    approved fixture continues. The test also checks dispatch order in the
//!    full script. The named successor of the two
//!    source-order assertions the slice retires.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn fixture_path() -> PathBuf {
    manifest().join("tests/fixtures/merge-pr-review-signal-guards-retired.sh")
}

fn merge_pr_path() -> PathBuf {
    manifest().join("../defaults/scripts/merge-pr.sh")
}

const SHA: &str = "aaaa1111bbbb2222cccc3333dddd4444eeee5555";

const GH_STUB: &str = r#"#!/usr/bin/env bash
# Every call is logged; each answer comes from the scenario directory.
printf '%s\n' "$*" >> "$D/gh.trace"
case "$*" in
  "api repos/owner/repo/issues/42/comments --paginate"|"api repos/owner/repo/issues/42/comments?per_page=100 --paginate")
    [[ ! -f "$D/comments.fail" ]] || { echo boom >&2; exit 1; }
    cat "$D/comments.json" ;;
  "api user --jq .login // empty")
    [[ ! -f "$D/login.fail" ]] || { echo boom >&2; exit 1; }
    printf 'alice\n' ;;
  "api repos/owner/repo/rules/branches/main"*) printf '[]\n' ;;
  "api graphql "*) : ;;
  *) echo "unexpected gh call: $*" >&2; exit 1 ;;
esac
"#;

/// `lib/forge-helpers.sh` for the live side's one forge write: the bridge
/// sources it and calls `forge_gh_comment_rl_safe`, which here only records.
const HELPERS_STUB: &str = r#"
forge_detect() { :; }
forge_gh_comment_rl_safe() { printf 'COMMENT\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "${4:-0}" >> "$D/write.trace"; }
"#;

/// One side of the differential. `which` is `retired` or `live`.
const DRIVER: &str = r#"
set -euo pipefail
D="$1"; mp="$2"; fixture="$3"; which="$4"
export D
export PATH="$D/bin:$PATH"
export LOOM_GH_BIN="$D/bin/gh"
export LOOM_DAEMON_BIN="$5"
: > "$D/gh.trace"; : > "$D/out.trace"; : > "$D/write.trace"
# A warning records the stream it was printed on: `>&2` dups stderr onto the
# function's stdout, and a dup shares its open file description.
warning() { if [[ /dev/fd/1 -ef /dev/fd/2 ]]; then printf 'STDERR\t%s\n' "$*" >> "$D/out.trace"; else printf 'WARNING\t%s\n' "$*" >> "$D/out.trace"; fi; }
error() { printf 'ERROR\t%s\n' "$*" >> "$D/out.trace"; exit 1; }
forge_gh_comment_rl_safe() { printf 'COMMENT\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "${4:-0}" >> "$D/write.trace"; }
_mp_daemon_roll_hint() { :; }
REPO_NWO=owner/repo; PR_NUMBER=42; PR_HEAD_SHA="$6"; PR_JSON='{"base":{"ref":"main"}}'
PR_LABELS="$7"; DEFAULT_BRANCH_NAME=main; FORGE_TYPE="$8"
DRY_RUN="$9"; ALLOW_UNAPPROVED="${10}"; RELEASE_HOLD="${11}"; ALLOW_STALE_CHECKS="${12}"
_HOLD_RELEASE_PENDING=false; _HOLD_RELEASE_OP=""; _HOLD_RELEASE_COMMENT=""
_LOOM_PR_OVERRIDE_COMMENTED=false; _LOOM_FORGE_HELPERS_LIB_DIR="$D"
if [[ "$which" == retired ]]; then
  # shellcheck source=/dev/null
  source "$fixture"
  _retired_review_signal_guards
else
  # The live wrapper and the live top-level dispatch, as merge-pr.sh runs them.
  awk '/^_run_review_signal_guards\(\) \{/ { on=1 }
       on { print }
       on && /^}$/ { exit }' "$mp" > "$D/wrapper.sh"
  awk '/^_RSG_LABELS_BEFORE="\$PR_LABELS"; _REVIEW_SIGNAL_GUARDS_RC=0$/ { on=1 }
       on { print }
       on && /^unset _REVIEW_SIGNAL_GUARDS_RC _RSG_LABELS_BEFORE$/ { ok=1; exit }
       END { if (!ok) exit 99 }' "$mp" >> "$D/wrapper.sh"
  # Run the real override fallback against the same recording comment helper.
  source <(awk '/^_check_loom_pr_label\(\) \{/ { on=1 }
                on { print }
                on && /^}$/ { exit }' "$mp")
  _release_champion_hold() { echo "FALLBACK release" >> "$D/out.trace"; }
  _check_verdict_label_contradiction() { echo "FALLBACK verdict" >> "$D/out.trace"; }
  # shellcheck source=/dev/null
  source "$D/wrapper.sh"
fi
printf 'STATE pending=%s op=%s commented=%s labels<<%s>>\n' "$_HOLD_RELEASE_PENDING" "$_HOLD_RELEASE_OP" "${_LOOM_PR_OVERRIDE_COMMENTED:-false}" "$PR_LABELS" >> "$D/out.trace"
printf 'STATE release-comment<<%s>>\n' "$_HOLD_RELEASE_COMMENT" >> "$D/out.trace"
echo DONE >> "$D/out.trace"
"#;

const NO_COMMENTS: &str = "[]\n";
const STALE_HOLD: &str = r#"[{"user":{"login":"champion-bot"},"author_association":"OWNER","body":"<!-- champion:hold-state head=bbbb2222cccc3333dddd4444eeee5555ffff6666 -->"}]
"#;
const SAME_HOLD: &str = r#"[{"user":{"login":"champion-bot"},"author_association":"OWNER","body":"<!-- champion:hold-state head=aaaa1111bbbb2222cccc3333dddd4444eeee5555 -->"}]
"#;
const UNTRUSTED_HOLD: &str = r#"[{"user":{"login":"stranger"},"author_association":"NONE","body":"<!-- champion:hold-state head=bbbb2222cccc3333dddd4444eeee5555ffff6666 -->"}]
"#;
/// The hold shape `merge-pr release-hold` releases: both markers name the head.
const RELEASABLE: &str = r#"[{"user":{"login":"champion-bot"},"author_association":"OWNER","body":"<!-- champion:hold-state head=aaaa1111bbbb2222cccc3333dddd4444eeee5555 -->\n<!-- loom:verdict-sha sha=aaaa1111bbbb2222cccc3333dddd4444eeee5555 verdict=approved -->"}]
"#;
const LOOM_PR: &str = "loom:pr";
const HOLD: &str = "loom:pr\nloom:blocked";
const CONTRADICTION: &str = "loom:pr\nloom:changes-requested";
const SEQUENCED: &str = "loom:pr\nloom:sequenced";

/// What a scenario's forge answers, and the flags the script was given.
#[derive(Clone)]
struct Scenario {
    name: &'static str,
    labels: &'static str,
    comments: &'static str,
    login_fail: bool,
    comments_fail: bool,
    dry_run: bool,
    allow_unapproved: bool,
    release_hold: bool,
    allow_stale_checks: bool,
    gitea: bool,
}

impl Scenario {
    const fn new(name: &'static str, labels: &'static str) -> Self {
        Self {
            name,
            labels,
            comments: NO_COMMENTS,
            login_fail: false,
            comments_fail: false,
            dry_run: false,
            allow_unapproved: false,
            release_hold: false,
            allow_stale_checks: false,
            gitea: false,
        }
    }

    const fn comments(mut self, json: &'static str) -> Self {
        self.comments = json;
        self
    }

    const fn dry_run(mut self) -> Self {
        self.dry_run = true;
        self
    }

    const fn allow_unapproved(mut self) -> Self {
        self.allow_unapproved = true;
        self
    }

    const fn release_hold(mut self) -> Self {
        self.release_hold = true;
        self
    }

    const fn allow_stale_checks(mut self) -> Self {
        self.allow_stale_checks = true;
        self
    }

    const fn gitea(mut self) -> Self {
        self.gitea = true;
        self
    }

    const fn login_fail(mut self) -> Self {
        self.login_fail = true;
        self
    }

    const fn comments_fail(mut self) -> Self {
        self.comments_fail = true;
        self
    }
}

fn corpus() -> Vec<Scenario> {
    vec![
        Scenario::new("approved_clean", LOOM_PR),
        Scenario::new("approved_stale_hold", LOOM_PR).comments(STALE_HOLD),
        Scenario::new("approved_same_head", LOOM_PR).comments(SAME_HOLD),
        Scenario::new("approved_untrusted_marker", LOOM_PR).comments(UNTRUSTED_HOLD),
        Scenario::new("approved_comments_unreadable", LOOM_PR).comments_fail(),
        Scenario::new("missing_loom_pr_blocked", "loom:other"),
        Scenario::new("missing_loom_pr_dry_run", "loom:other").dry_run(),
        Scenario::new("override_real", "loom:other").allow_unapproved(),
        Scenario::new("override_multiple_labels", "documentation\nenhancement").allow_unapproved(),
        Scenario::new("dry_run_missing_approval_and_blocked", "loom:blocked")
            .dry_run()
            .release_hold(),
        Scenario::new("override_dry_run", "loom:other")
            .allow_unapproved()
            .dry_run(),
        Scenario::new("override_stale_hold_read_skipped", "loom:other").allow_unapproved(),
        Scenario::new("contradiction_blocked", CONTRADICTION),
        Scenario::new("contradiction_dry_run", CONTRADICTION).dry_run(),
        Scenario::new("sequenced_hold", SEQUENCED),
        Scenario::new("sequenced_dry_run", SEQUENCED).dry_run(),
        Scenario::new("sequenced_with_stale_hold", SEQUENCED).comments(STALE_HOLD),
        Scenario::new("hold_shape_without_release", HOLD),
        Scenario::new("release_ok", HOLD)
            .release_hold()
            .comments(RELEASABLE),
        Scenario::new("release_dry_run", HOLD)
            .release_hold()
            .comments(RELEASABLE)
            .dry_run(),
        Scenario::new("release_allow_stale", HOLD)
            .release_hold()
            .allow_stale_checks()
            .comments(RELEASABLE),
        Scenario::new("release_refused_shape", LOOM_PR)
            .release_hold()
            .comments(RELEASABLE),
        Scenario::new("release_refused_dry_run", LOOM_PR)
            .release_hold()
            .comments(RELEASABLE)
            .dry_run(),
        Scenario::new("release_no_marker", HOLD).release_hold(),
        Scenario::new("release_operator_unreadable", HOLD)
            .release_hold()
            .login_fail()
            .comments(RELEASABLE),
        Scenario::new("release_after_missing_loom_pr", "loom:other")
            .release_hold()
            .comments(RELEASABLE),
        Scenario::new("release_then_sequenced", "loom:pr\nloom:sequenced")
            .release_hold()
            .comments(RELEASABLE),
        Scenario::new("gitea_approved", LOOM_PR).gitea(),
        Scenario::new("gitea_release", HOLD)
            .release_hold()
            .gitea()
            .comments(RELEASABLE),
    ]
}

/// Build the scenario's directory: the stub `gh`, its answers, and a git
/// checkout for the workspace root the trust policy reads.
fn build(sc: &Scenario, dir: &Path) {
    fs::create_dir_all(dir.join("bin")).unwrap();
    let gh = dir.join("bin/gh");
    fs::write(&gh, GH_STUB).unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(dir.join("comments.json"), sc.comments).unwrap();
    if sc.login_fail {
        fs::write(dir.join("login.fail"), "").unwrap();
    }
    if sc.comments_fail {
        fs::write(dir.join("comments.fail"), "").unwrap();
    }
    fs::write(dir.join("forge-helpers.sh"), HELPERS_STUB).unwrap();
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let out = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(&repo)
        .args(["init", "-q", "-b", "main"])
        .output()
        .unwrap();
    assert!(out.status.success(), "git init: {:?}", String::from_utf8_lossy(&out.stderr));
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

/// Audit comments carry a sign-off timestamp; both sides stamp their own.
fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &s[i..];
        if rest.starts_with(|c: char| c.is_ascii_digit()) {
            let stamp: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '-')
                .collect();
            // 2026-12-21T06:00:00Z
            let after = &rest[stamp.len()..];
            if stamp.len() == 10 && stamp.as_bytes()[4] == b'-' && after.starts_with('T') {
                let tail: String = after[1..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == ':')
                    .collect();
                if tail.len() == 8 && after[1 + tail.len()..].starts_with('Z') {
                    out.push_str("<TS>");
                    i += stamp.len() + 1 + tail.len() + 1;
                    continue;
                }
            }
            out.push_str(&stamp);
            i += stamp.len();
            continue;
        }
        let c = rest.chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

struct Side {
    rc: i32,
    trace: String,
    gh: String,
    writes: String,
    stdout: String,
}

fn run_side(which: &str, sc: &Scenario, dir: &Path) -> Side {
    let mut cmd = Command::new("bash");
    cmd.arg("-c").arg(DRIVER).arg("driver");
    let cmd = clean_env(&mut cmd);
    cmd.current_dir(dir.join("repo"));
    let out = cmd
        .arg(dir)
        .arg(merge_pr_path())
        .arg(fixture_path())
        .arg(which)
        .arg(env!("CARGO_BIN_EXE_loom-daemon"))
        .arg(SHA)
        .arg(sc.labels)
        .arg(if sc.gitea { "gitea" } else { "github" })
        .arg(if sc.dry_run { "true" } else { "false" })
        .arg(if sc.allow_unapproved { "true" } else { "false" })
        .arg(if sc.release_hold { "true" } else { "false" })
        .arg(if sc.allow_stale_checks {
            "true"
        } else {
            "false"
        })
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let trace = fs::read_to_string(dir.join("out.trace")).unwrap_or_default();
    // A refusal is `error` and a hold is `exit 7`, either of which ends the
    // driver before its last line; every other run ends with `DONE`.
    let finished = match out.status.code() {
        Some(0) => trace.ends_with("\nDONE\n"),
        Some(1) => trace.contains("ERROR\t"),
        Some(7) => stdout.contains("LOOM-SEQUENCED-HOLD pr=42 after="),
        _ => false,
    };
    assert!(
        finished,
        "{which}/{}: driver did not finish ({:?})\ntrace:\n{trace}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        sc.name,
        out.status,
    );
    Side {
        rc: out.status.code().unwrap_or(-1),
        trace: normalize(&trace),
        gh: fs::read_to_string(dir.join("gh.trace")).unwrap(),
        writes: normalize(&fs::read_to_string(dir.join("write.trace")).unwrap()),
        stdout,
    }
}

fn tmp(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("loom-review-signal-guards-{tag}-"))
        .tempdir()
        .unwrap()
}

#[test]
fn release_hold_requires_a_trusted_approval_even_with_a_trusted_hold() {
    let sc = Scenario::new("untrusted_approval", HOLD).release_hold().comments(
        r#"[
            {
                "user": {"login": "champion-bot"},
                "author_association": "OWNER",
                "body": "<!-- champion:hold-state head=aaaa1111bbbb2222cccc3333dddd4444eeee5555 -->"
            },
            {
                "user": {"login": "stranger"},
                "author_association": "NONE",
                "body": "<!-- loom:verdict-sha sha=aaaa1111bbbb2222cccc3333dddd4444eeee5555 verdict=approved -->"
            }
        ]"#,
    );
    let dir = tmp(sc.name);
    build(&sc, dir.path());
    let live = run_side("live", &sc, dir.path());
    assert_eq!(live.rc, 1, "{}", live.trace);
    assert!(
        live.trace
            .contains("the newest trusted Judge verdict is not an approval"),
        "{}",
        live.trace
    );
    assert!(live.writes.is_empty(), "{}", live.writes);
}

#[test]
fn interrupted_daemon_leaves_the_override_claim_for_the_shell_fallback() {
    let sc = Scenario::new("interrupted_override", "documentation").allow_unapproved();
    let dir = tmp(sc.name);
    build(&sc, dir.path());
    // The daemon launches bash to call the helper. Interrupt that daemon
    // immediately after its helper has recorded the write, before it returns.
    fs::write(
        dir.path().join("forge-helpers.sh"),
        r#"
forge_detect() { :; }
forge_gh_comment_rl_safe() {
    printf 'COMMENT\t%s\n' "$3" >> "$D/write.trace"
    kill -TERM "$PPID"
}
"#,
    )
    .unwrap();

    let live = run_side("live", &sc, dir.path());
    assert_eq!(live.rc, 0);
    assert!(live.trace.contains("gave no result"), "{}", live.trace);
    assert!(live.trace.contains("FALLBACK verdict"), "{}", live.trace);
    assert_eq!(live.writes.matches("COMMENT\t").count(), 1, "{}", live.writes);
    assert!(live.trace.contains("commented=true"), "{}", live.trace);
}

#[test]
fn differential_corpus_matches_the_retired_shell_byte_for_byte() {
    let corpus = corpus();
    let mut compared = 0;
    let (mut warned, mut refused, mut held, mut posted, mut released, mut asked, mut stderrred) =
        (0, 0, 0, 0, 0, 0, 0);
    for sc in &corpus {
        let base = tmp(sc.name);
        build(sc, base.path());
        let retired_dir = base.path().join("retired");
        let live_dir = base.path().join("live");
        fs::create_dir_all(&retired_dir).unwrap();
        fs::create_dir_all(&live_dir).unwrap();
        copy_dir(base.path(), &retired_dir, &["retired", "live"]);
        copy_dir(base.path(), &live_dir, &["retired", "live"]);

        let retired = run_side("retired", sc, &retired_dir);
        let live = run_side("live", sc, &live_dir);
        assert_eq!(retired.rc, live.rc, "{}/exit code", sc.name);
        assert_eq!(retired.trace, live.trace, "{}/warnings, refusals and state", sc.name);
        assert_eq!(retired.gh, live.gh, "{}/forge calls", sc.name);
        assert_eq!(retired.writes, live.writes, "{}/forge writes", sc.name);
        assert_eq!(retired.stdout, live.stdout, "{}/stdout", sc.name);
        assert!(
            !live.trace.contains("FALLBACK"),
            "{}: the live wrapper fell back:\n{}",
            sc.name,
            live.trace
        );
        if retired.trace.contains("WARNING\t") {
            warned += 1;
        }
        refused += i32::from(retired.rc == 1);
        held += i32::from(retired.rc == 7);
        posted += usize::from(retired.writes.contains("COMMENT\t"));
        released += usize::from(retired.trace.contains("STATE pending=true"));
        stderrred += usize::from(retired.trace.contains("STDERR\t"));
        asked += usize::from(!retired.gh.is_empty());
        compared += 1;
    }
    assert_eq!(compared, corpus.len());
    // The comparison is only evidence if the corpus made both sides say and
    // do something on every path the slice ports.
    assert!(warned >= 8, "corpus must replay warnings: {warned}");
    assert!(refused >= 7, "corpus must refuse: {refused}");
    assert!(held >= 1, "corpus must hold with exit 7: {held}");
    assert!(posted >= 1, "corpus must post the override comment: {posted}");
    assert!(released >= 1, "corpus must defer a hold release: {released}");
    assert!(stderrred >= 1, "corpus must print to stderr: {stderrred}");
    assert!(asked >= 15, "the stub gh must have been asked: {asked}");
}

fn copy_dir(src: &Path, dst: &Path, skip: &[&str]) {
    for entry in fs::read_dir(src).unwrap().flatten() {
        let name = entry.file_name();
        if skip.iter().any(|s| *s == name.to_str().unwrap_or("")) {
            continue;
        }
        let to = dst.join(&name);
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir_all(&to).unwrap();
            copy_dir(&entry.path(), &to, &[]);
        } else {
            fs::copy(entry.path(), &to).unwrap_or_else(|e| {
                panic!("copy {} -> {}: {e}", entry.path().display(), to.display())
            });
        }
    }
}

#[test]
fn the_corpus_exercises_every_guard_and_outcome() {
    let names: Vec<&str> = corpus().iter().map(|s| s.name).collect();
    for wanted in [
        "approved_stale_hold",
        "missing_loom_pr_blocked",
        "override_real",
        "contradiction_blocked",
        "sequenced_hold",
        "release_ok",
        "release_refused_shape",
        "release_then_sequenced",
        "gitea_release",
    ] {
        assert!(names.contains(&wanted), "corpus lost {wanted}");
    }
}

/// The live wrapper under `set -euo pipefail`, with the three fallback guards
/// stubbed to record that the shell took them back, and a marker for the
/// first statement after the guarded entry point.
const SKEW_HARNESS: &str = r#"
set -euo pipefail
mp="$1"; bin="$2"; D="$3"
export D
export LOOM_DAEMON_BIN="$bin"
unset LOOM_DAEMON_SELF_BIN
warning() { printf 'warning\t%s\n' "$*" >&2; }
error() { printf 'ERROR\t%s\n' "$*" >&2; exit 1; }
forge_gh_comment_rl_safe() { printf 'COMMENT\n' >> "$D/writes"; }
REPO_NWO=owner/repo; PR_NUMBER=42; PR_HEAD_SHA=aaaa1111bbbb2222cccc3333dddd4444eeee5555
PR_JSON='{"base":{"ref":"main"}}'; PR_LABELS="$4"; DEFAULT_BRANCH_NAME=main; FORGE_TYPE=github
DRY_RUN="$5"; ALLOW_UNAPPROVED="$6"; RELEASE_HOLD="$7"; ALLOW_STALE_CHECKS="$8"
_HOLD_RELEASE_PENDING=false; _HOLD_RELEASE_OP=""; _HOLD_RELEASE_COMMENT=""
_LOOM_PR_OVERRIDE_COMMENTED=false; _LOOM_FORGE_HELPERS_LIB_DIR=/x
_check_loom_pr_label() { echo "FALLBACK loom-pr" >&2; }
_release_champion_hold() { echo "FALLBACK release" >&2; }
_check_verdict_label_contradiction() { echo "FALLBACK verdict" >&2; }
# shellcheck source=/dev/null
source <(awk '/^_run_review_signal_guards\(\) \{/ { on=1 }
              on { print }
              on && /^}$/ { exit }' "$mp")
# shellcheck source=/dev/null
source <(awk '/^_RSG_LABELS_BEFORE="\$PR_LABELS"; _REVIEW_SIGNAL_GUARDS_RC=0$/ { on=1 }
              on { print }
              on && /^unset _REVIEW_SIGNAL_GUARDS_RC _RSG_LABELS_BEFORE$/ { exit }' "$mp")
echo "AFTER-DISPATCH commented=${_LOOM_PR_OVERRIDE_COMMENTED:-false} pending=$_HOLD_RELEASE_PENDING op=$_HOLD_RELEASE_OP labels=$PR_LABELS"
"#;

const HELP_WITH: &str = r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then
  printf '  review-signal-guards\n'; exit 0
fi
printf '%s\n' "$*" >> "$D/dispatch.log"
"#;
const HELP_WITHOUT: &str = r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then
  printf 'Usage: loom-daemon merge-pr [COMMAND]\nCommands:\n  loom-pr-guard\n'
  exit 0
fi
echo "a binary lacking the verb must not be dispatched" >&2; exit 99
"#;

fn write_daemon(dir: &Path, body: &str) -> PathBuf {
    let p = dir.join("loom-daemon");
    fs::write(&p, format!("#!/usr/bin/env bash\n{body}")).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn run_skew(
    dir: &Path,
    bin: Option<&Path>,
    labels: &str,
    dry_run: bool,
    allow_unapproved: bool,
    release_hold: bool,
) -> Output {
    let mut cmd = Command::new("bash");
    cmd.arg("-c").arg(SKEW_HARNESS).arg("harness");
    clean_env(&mut cmd)
        .arg(merge_pr_path())
        .arg(bin.unwrap_or(Path::new("/nonexistent/loom-daemon")))
        .arg(dir)
        .arg(labels)
        .arg(if dry_run { "true" } else { "false" })
        .arg(if allow_unapproved { "true" } else { "false" })
        .arg(if release_hold { "true" } else { "false" })
        .arg("false")
        .output()
        .unwrap()
}

fn dispatches(dir: &Path) -> usize {
    fs::read_to_string(dir.join("dispatch.log"))
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0)
}

fn writes(dir: &Path) -> usize {
    fs::read_to_string(dir.join("writes"))
        .map(|s| s.matches("COMMENT\n").count())
        .unwrap_or(0)
}

#[test]
fn live_wrapper_version_skew_matrix_hands_the_guards_back_to_the_shell() {
    // (name, daemon body, whether the fallback is said out loud, warnings replayed)
    let cases: &[(&str, &str, bool, usize)] = &[
        ("lacking", HELP_WITHOUT, false, 0),
        // Listed, then exits 0 having printed nothing: a muted binary.
        ("muted", HELP_WITH, true, 0),
        (
            "crashed",
            r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then printf '  review-signal-guards\n'; exit 0; fi
printf 'WARNING\tpartial record\n'
exit 1
"#,
            true,
            1,
        ),
        (
            "done_with_payload",
            r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then printf '  review-signal-guards\n'; exit 0; fi
printf 'LOOM-REVIEW-SIGNAL-GUARDS DONE\nstray\n'
"#,
            true,
            0,
        ),
        (
            "hold_with_payload",
            r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then printf '  review-signal-guards\n'; exit 0; fi
printf 'LOOM-REVIEW-SIGNAL-GUARDS SEQUENCED-HOLD\nstray\n'
exit 7
"#,
            true,
            0,
        ),
        (
            "block_without_message",
            r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then printf '  review-signal-guards\n'; exit 0; fi
printf 'LOOM-REVIEW-SIGNAL-GUARDS BLOCK\n'
exit 1
"#,
            true,
            0,
        ),
        (
            "uncounted_lines",
            r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then printf '  review-signal-guards\n'; exit 0; fi
printf 'STDERR-WARNING-LINES\t2\nonly one line\n'
"#,
            true,
            0,
        ),
        (
            // The daemon claimed the override comment and then died: the
            // shell guards run again, but the comment is never posted twice.
            "override_claimed_then_crashed",
            r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then printf '  review-signal-guards\n'; exit 0; fi
printf 'OVERRIDE-COMMENT\n'
exit 1
"#,
            true,
            0,
        ),
    ];
    for (name, body, said_out_loud, replayed) in cases {
        let dir = tmp(&format!("skew-{name}"));
        let bin = write_daemon(dir.path(), body);
        let out = run_skew(dir.path(), Some(&bin), "loom:other", false, true, false);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{name}: {stderr}");
        for guard in ["loom-pr", "release", "verdict"] {
            assert!(
                stderr.contains(&format!("FALLBACK {guard}")),
                "{name}: the shell did not take back the {guard} guard:\n{stderr}"
            );
        }
        assert_eq!(
            stderr.contains("no result"),
            *said_out_loud,
            "{name}: the fallback was {} out loud:\n{stderr}",
            if *said_out_loud { "not said" } else { "said" }
        );
        assert_eq!(
            stderr.matches("warning\tpartial record").count(),
            *replayed,
            "{name}: {stderr}"
        );
        assert_eq!(writes(dir.path()), 0, "{name}: the shell stubbed guards wrote nothing");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let claimed = stdout.contains(&format!(
            "AFTER-DISPATCH commented={} ",
            if *name == "override_claimed_then_crashed" {
                "true"
            } else {
                "false"
            }
        ));
        assert!(claimed, "{name}: the override claim was not kept:\n{stdout}");
        if *name == "uncounted_lines" {
            assert_eq!(stderr.matches("warning\tonly one line\n").count(), 1, "{stderr}");
        }
    }

    // A binary that cannot be resolved at all dispatched nothing, so that
    // fallback is the silent one, like a daemon that predates the verb.
    let dir = tmp("skew-unresolvable");
    let out = run_skew(dir.path(), None, LOOM_PR, false, false, false);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("FALLBACK loom-pr"), "{stderr}");
    assert!(!stderr.contains("no result"), "{stderr}");
    assert_eq!(out.status.code(), Some(0));
}

/// The guarded entry point, table-driven: what the two retired source-order
/// assertions (`test-merge-pr-loom-pr-label-guard.sh`,
/// `test-merge-pr-verdict-label-guard.sh`) now have as their successor.
#[test]
#[allow(clippy::type_complexity)] // one fixed-shape table of fixtures
fn live_wrapper_guarded_entry_point_table() {
    // The extracted dispatch below must guard the actual merge entry point.
    let script = fs::read_to_string(merge_pr_path()).unwrap();
    let dispatch = script
        .lines()
        .position(|line| line.starts_with("_run_review_signal_guards ||"))
        .expect("top-level review guard dispatch");
    let merge = script
        .lines()
        .position(|line| line == "_execute_merge_and_verify")
        .expect("top-level merge invocation");
    assert!(dispatch < merge, "review guards must run before the forge merge");

    const GUARD_BLOCK: &str = r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then printf '  review-signal-guards\n'; exit 0; fi
printf '%s\n' "$*" >> "$D/dispatch.log"
printf 'LOOM-REVIEW-SIGNAL-GUARDS BLOCK\nMerge blocked: PR #42 NAME\n'
exit 1
"#;
    const HOLD: &str = r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then printf '  review-signal-guards\n'; exit 0; fi
printf '%s\n' "$*" >> "$D/dispatch.log"
printf 'PLAIN\tLOOM-SEQUENCED-HOLD pr=42 after=41\n'
printf 'STDERR-WARNING-LINES\t1\nMerge blocked: PR #42 sequenced\n'
printf 'STDERR-WARNING-LINES\t1\nExiting 7: held by a sequencing order (#11330); nothing was written. Re-queue — never a failure comment.\n'
printf 'LOOM-REVIEW-SIGNAL-GUARDS SEQUENCED-HOLD\n'
exit 7
"#;
    const APPROVED: &str = r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then printf '  review-signal-guards\n'; exit 0; fi
printf '%s\n' "$*" >> "$D/dispatch.log"
printf 'LOOM-REVIEW-SIGNAL-GUARDS DONE\n'
"#;
    const OVERRIDE: &str = r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then printf '  review-signal-guards\n'; exit 0; fi
printf '%s\n' "$*" >> "$D/dispatch.log"
printf 'COMMENT\n' >> "$D/writes"
printf 'WARNING\toverride\nOVERRIDE-COMMENT\nLOOM-REVIEW-SIGNAL-GUARDS DONE\n'
"#;
    // (name, daemon body, labels, allow_unapproved, exit, dispatches, forge writes, after-dispatch runs)
    let cases: &[(&str, &str, &str, bool, i32, usize, usize, bool)] = &[
        ("loom_pr_refuses", GUARD_BLOCK, "loom:other", false, 1, 1, 0, false),
        ("override_reaches_the_forge_once", OVERRIDE, "loom:other", true, 0, 1, 1, true),
        ("contradiction_refuses", GUARD_BLOCK, CONTRADICTION, false, 1, 1, 0, false),
        ("sequenced_holds", HOLD, SEQUENCED, false, 7, 1, 0, false),
        ("approved_proceeds", APPROVED, LOOM_PR, false, 0, 1, 0, true),
    ];
    for (name, body, labels, allow, exit, want_dispatches, want_writes, after) in cases {
        let dir = tmp(&format!("entry-{name}"));
        let body = body.replace("NAME", name);
        let bin = write_daemon(dir.path(), &body);
        let out = run_skew(dir.path(), Some(&bin), labels, false, *allow, false);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(*exit), "{name}: {stderr}");
        assert_eq!(*want_dispatches, dispatches(dir.path()), "{name}: dispatches");
        assert_eq!(*want_writes, writes(dir.path()), "{name}: forge writes");
        assert!(!stderr.contains("FALLBACK"), "{name}: {stderr}");
        assert_eq!(
            stdout.contains("AFTER-DISPATCH"),
            *after,
            "{name}: statements after the dispatch {} run:\n{stderr}",
            if *after { "did not" } else { "must not" }
        );
        if *exit == 1 {
            assert!(stderr.contains(&format!("ERROR\tMerge blocked: PR #42 {name}\n")), "{stderr}");
        }
        if *exit == 7 {
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.contains("LOOM-SEQUENCED-HOLD pr=42 after=41\n"), "{stdout}");
            assert!(stderr.contains("warning\tMerge blocked: PR #42 sequenced\n"), "{stderr}");
            assert!(stderr.contains("warning\tExiting 7: held by a sequencing order"), "{stderr}");
        }
    }
}

#[test]
fn live_wrapper_takes_the_verb_and_replays_its_records_once() {
    let dir = tmp("taken");
    let bin = write_daemon(
        dir.path(),
        r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then printf '  review-signal-guards\n'; exit 0; fi
[[ "$*" == "merge-pr review-signal-guards --repo owner/repo --pr 42 --head-sha aaaa1111bbbb2222cccc3333dddd4444eeee5555 --base-ref main --forge-type github --forge-helpers /x/forge-helpers.sh --dry-run --allow-unapproved --release-hold" ]] || { echo "unexpected argv: $*" >&2; exit 98; }
[[ "$(cat)" == "loom:pr" ]] || { echo "unexpected labels on stdin" >&2; exit 97; }
printf 'WARNING-LINES\t2\ndry-run line one\nline two\n'
printf 'OVERRIDE-COMMENT\nHOLD-RELEASE-LINES\t2\talice\nbody one\nbody two\nLABELS-LINES\t1\nloom:pr\n'
printf 'LOOM-REVIEW-SIGNAL-GUARDS DONE\n'
"#,
    );
    let out = run_skew(dir.path(), Some(&bin), "loom:pr", true, true, true);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("FALLBACK"), "{stderr}");
    // Two announced lines are ONE warning call.
    assert!(
        stderr.contains("warning\tdry-run line one\nline two\n"),
        "the multi-line warning was not one call:\n{stderr}"
    );
    assert_eq!(stderr.matches("warning\t").count(), 1, "{stderr}");
    assert!(
        stdout.contains("AFTER-DISPATCH commented=true pending=true op=alice labels=loom:pr\n"),
        "{stdout}"
    );
}

#[test]
fn a_terminator_inside_an_announced_payload_is_only_payload() {
    let dir = tmp("spoof");
    let bin = write_daemon(
        dir.path(),
        r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then printf '  review-signal-guards\n'; exit 0; fi
printf 'LABELS-LINES\t3\nloom:pr\nLOOM-REVIEW-SIGNAL-GUARDS DONE\nLOOM-REVIEW-SIGNAL-GUARDS BLOCK\n'
printf 'WARNING-LINES\tnot-a-count\n'
"#,
    );
    let out = run_skew(dir.path(), Some(&bin), CONTRADICTION, false, false, false);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The malformed count ends the parse with no terminator, so the shell
    // takes the guards back rather than reading the spoofed DONE as a clean
    // run, and the label set is the one it read before the dispatch.
    assert!(stderr.contains("no result"), "{stderr}");
    assert!(stderr.contains("FALLBACK loom-pr"), "{stderr}");
}
