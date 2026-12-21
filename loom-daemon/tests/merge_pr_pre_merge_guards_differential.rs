//! Differential + real-wrapper tests for `loom-daemon merge-pr pre-merge-guards`
//! (#8191 slice: the pre-merge policy guards as one callable sequence).
//!
//! 1. **Differential against the frozen retired shell**
//!    (`tests/fixtures/merge-pr-pre-merge-guards-retired.sh`): the three
//!    retained guards, each capturing its own verb, versus the live
//!    `_run_pre_merge_guards` wrapper extracted from `defaults/scripts/merge-pr.sh`.
//!    Both drive the SAME compiled binary, the same stub `gh` and byte-identical
//!    repositories. Every `warning`/`error` call (as one call, not per line),
//!    every forge call, the parent pin ref, the pin flag and the exit code must
//!    match, with `compared == corpus.len()` (no slack).
//! 2. **Version-skew matrix** through the real wrapper under `set -euo pipefail`:
//!    a binary that is missing, lacks the verb, or is dispatched and gives no
//!    result hands the three guards back to the shell; a terminator spelled
//!    inside an announced multi-line warning is only payload.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn fixture_path() -> PathBuf {
    manifest().join("tests/fixtures/merge-pr-pre-merge-guards-retired.sh")
}

fn merge_pr_path() -> PathBuf {
    manifest().join("../defaults/scripts/merge-pr.sh")
}

const GH_STUB: &str = r#"#!/usr/bin/env bash
# Every call is logged; each answer comes from the scenario directory.
printf '%s\n' "$*" >> "$D/gh.trace"
case "$*" in
  "pr list --repo owner/repo --base feature/issue-42 --state open --json number,headRefName")
    [[ ! -f "$D/children.fail" ]] || exit 1
    cat "$D/children.json" ;;
  "api repos/owner/repo/pulls/42/files --paginate --jq .[].filename")
    [[ ! -f "$D/files.fail" ]] || { echo boom >&2; exit 1; }
    cat "$D/files.txt" ;;
  "api -i user")
    [[ ! -f "$D/user.fail" ]] || { echo rate limited >&2; exit 1; }
    printf 'HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n'
    [[ ! -f "$D/scopes.txt" ]] || printf 'X-Oauth-Scopes: %s\r\n' "$(cat "$D/scopes.txt")"
    printf '\r\n{"login":"op"}\n' ;;
  *) echo "unexpected gh call: $*" >&2; exit 1 ;;
esac
"#;

const CHECKER_STUB: &str = r#"#!/usr/bin/env bash
# The version-policy checker, reduced to the exit code and output a scenario
# names, so both sides judge the same "edit".
printf '%s\n' "$*" >> "$STUB_CHECKER_LOG"
printf '%s' "${STUB_CHECKER_OUT:-}"
exit "${STUB_CHECKER_RC:-0}"
"#;

/// One side of the differential. `which` is `retired` or `live`.
const DRIVER: &str = r#"
set -euo pipefail
D="$1"; mp="$2"; fixture="$3"; which="$4"
export D
export PATH="$D/bin:$PATH"
export LOOM_GH_BIN="$D/bin/gh"
export LOOM_DAEMON_BIN="$5"
: > "$D/gh.trace"; : > "$D/out.trace"
warning() { printf 'warning\t%s\n' "$*" >> "$D/out.trace"; }
error() { printf 'ERROR\t%s\n' "$*" >> "$D/out.trace"; exit 1; }
_mp_daemon_roll_hint() { :; }
REPO_NWO=owner/repo; PR_NUMBER=42; PR_BRANCH=feature/issue-42; REPO_ROOT="$D/repo"
PR_HEAD_SHA="$6"; DEFAULT_BRANCH_NAME=main; FORGE_TYPE="$7"; SCRIPT_DIR=/s
DRY_RUN="$8"; ALLOW_STACKED_CHILDREN="$9"; STACKED_CHILDREN_PIN_WRITTEN=""
if [[ "$which" == retired ]]; then
  # shellcheck source=/dev/null
  source "$fixture"
  _retired_pre_merge_guards
else
  # The live wrapper and the live top-level dispatch, as merge-pr.sh runs them.
  awk '/^_run_pre_merge_guards\(\) \{/ { on=1 }
       on { print }
       on && /^}$/ { exit }' "$mp" > "$D/wrapper.sh"
  awk '/^_PRE_MERGE_GUARDS_RC=0$/ { on=1 }
       on { print }
       on && /^unset _PRE_MERGE_GUARDS_RC$/ { ok=1; exit }
       END { if (!ok) exit 99 }' "$mp" >> "$D/wrapper.sh"
  _check_no_open_stacked_children() { echo "FALLBACK stacked" >> "$D/out.trace"; }
  _check_defaults_version_bump_collision() { echo "FALLBACK version" >> "$D/out.trace"; }
  _check_workflow_scope() { echo "FALLBACK scope" >> "$D/out.trace"; }
  # shellcheck source=/dev/null
  source "$D/wrapper.sh"
fi
echo "PIN_WRITTEN=${STACKED_CHILDREN_PIN_WRITTEN:-}" >> "$D/out.trace"
echo DONE >> "$D/out.trace"
"#;

const NO_CHILDREN: &str = "[]\n";
const TWO_CHILDREN: &str = r#"[{"number":501,"headRefName":"feature/issue-501"},{"number":502,"headRefName":"feature/issue-502"}]
"#;
const NO_WORKFLOW: &str = "README.md\nsrc/x.rs\n";
const WORKFLOW: &str = "README.md\n.github/workflows/deploy.yml\n";

/// What a scenario's forge and checker answer.
#[derive(Clone)]
struct Scenario {
    name: &'static str,
    children: &'static str,
    files: &'static str,
    /// `None` = the scope header is absent (App / fine-grained token).
    scopes: Option<&'static str>,
    files_fail: bool,
    user_fail: bool,
    /// `Some((exit, output))` installs the checker stub with that answer;
    /// `None` leaves no checker, which skips the version policy guard.
    checker: Option<(i32, &'static str)>,
    dry_run: bool,
    allow_stacked_children: bool,
    gitea: bool,
    /// The PR head names a commit this checkout cannot obtain.
    detached_head: bool,
}

impl Scenario {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            children: NO_CHILDREN,
            files: NO_WORKFLOW,
            scopes: None,
            files_fail: false,
            user_fail: false,
            checker: None,
            dry_run: false,
            allow_stacked_children: false,
            gitea: false,
            detached_head: false,
        }
    }

    const fn children(mut self, json: &'static str) -> Self {
        self.children = json;
        self
    }

    const fn workflow(mut self, scopes: Option<&'static str>) -> Self {
        self.files = WORKFLOW;
        self.scopes = scopes;
        self
    }

    const fn checker(mut self, rc: i32, out: &'static str) -> Self {
        self.checker = Some((rc, out));
        self
    }

    const fn dry_run(mut self) -> Self {
        self.dry_run = true;
        self
    }

    const fn allow_stacked_children(mut self) -> Self {
        self.allow_stacked_children = true;
        self
    }

    const fn detached_head(mut self, yes: bool) -> Self {
        self.detached_head = yes;
        self
    }
}

fn corpus() -> Vec<Scenario> {
    vec![
        Scenario::new("clean_pr"),
        Scenario::new("children_pinned").children(TWO_CHILDREN),
        Scenario::new("children_bypassed")
            .children(TWO_CHILDREN)
            .allow_stacked_children(),
        Scenario::new("children_dry_run")
            .children(TWO_CHILDREN)
            .dry_run(),
        Scenario::new("tip_unpinnable")
            .children(TWO_CHILDREN)
            .detached_head(true),
        Scenario::new("workflow_blocked").workflow(Some("repo, gist")),
        Scenario::new("workflow_blocked_dry_run")
            .workflow(Some("repo, gist"))
            .dry_run(),
        Scenario::new("workflow_scope_present").workflow(Some("repo, workflow")),
        Scenario::new("workflow_no_scope_header").workflow(None),
        Scenario::new("children_then_workflow_blocked")
            .children(TWO_CHILDREN)
            .workflow(Some("gist")),
        Scenario::new("version_blocked").checker(1, "VERSION: 1.2.3 -> 1.2.4"),
        Scenario::new("version_blocked_dry_run")
            .checker(1, "VERSION: 1.2.3 -> 1.2.4")
            .dry_run(),
        Scenario::new("version_checker_fault").checker(2, "cannot read VERSION"),
        Scenario::new("version_blocked_after_children")
            .children(TWO_CHILDREN)
            .checker(1, "VERSION: 1.2.3 -> 1.2.4"),
        Scenario::new("gitea_skips_the_github_guards")
            .children(TWO_CHILDREN)
            .workflow(Some("gist"))
            .checker(1, "VERSION: 1.2.3 -> 1.2.4"),
    ]
}

/// Build the scenario's repository, stub `gh` and files under `dir`.
/// Returns the PR head SHA the run is pinned to.
fn build(sc: &Scenario, dir: &Path) -> String {
    fs::create_dir_all(dir.join("bin")).unwrap();
    let gh = dir.join("bin/gh");
    fs::write(&gh, GH_STUB).unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(dir.join("children.json"), sc.children).unwrap();
    fs::write(dir.join("files.txt"), sc.files).unwrap();
    if let Some(scopes) = sc.scopes {
        fs::write(dir.join("scopes.txt"), scopes).unwrap();
    }
    if sc.files_fail {
        fs::write(dir.join("files.fail"), "").unwrap();
    }
    if sc.user_fail {
        fs::write(dir.join("user.fail"), "").unwrap();
    }

    let origin = dir.join("origin.git");
    let repo = dir.join("repo");
    let git = |cwd: &Path, args: &[&str]| -> String {
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(dir, &["init", "--bare", "-q", "origin.git"]);
    git(dir, &["init", "-q", "-b", "main", "repo"]);
    let checker = repo.join("defaults/scripts/check-defaults-version-bump.sh");
    fs::create_dir_all(checker.parent().unwrap()).unwrap();
    fs::write(&checker, CHECKER_STUB).unwrap();
    fs::set_permissions(&checker, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(repo.join("README.md"), "base\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            origin.canonicalize().unwrap().to_str().unwrap(),
        ],
    );
    git(&repo, &["push", "-q", "origin", "main"]);
    git(&repo, &["checkout", "-q", "-b", "feature/issue-42"]);
    fs::write(repo.join("README.md"), "head\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "pr"]);
    git(&repo, &["push", "-q", "origin", "feature/issue-42"]);
    if sc.checker.is_none() {
        // Not executable: the version policy guard has no oracle and skips.
        fs::set_permissions(&checker, fs::Permissions::from_mode(0o644)).unwrap();
    }
    if sc.detached_head {
        // A commit no ref names: `git fetch origin -- <branch>` cannot bring it.
        let tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);
        return git(&origin, &["commit-tree", tree.as_str(), "-m", "detached"]);
    }
    git(&repo, &["rev-parse", "HEAD"])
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
        .env("STUB_CHECKER_LOG", "/dev/null")
        .env_remove("STUB_CHECKER_RC")
        .env_remove("STUB_CHECKER_OUT")
}

struct Side {
    rc: i32,
    trace: String,
    gh: String,
    pin: String,
}

fn run_side(which: &str, sc: &Scenario, dir: &Path, head: &str) -> Side {
    let mut cmd = Command::new("bash");
    cmd.arg("-c").arg(DRIVER).arg("driver");
    let mut cmd = clean_env(&mut cmd);
    if let Some((rc, out)) = sc.checker {
        cmd = cmd
            .env("STUB_CHECKER_RC", rc.to_string())
            .env("STUB_CHECKER_OUT", out);
    }
    let out = cmd
        .arg(dir)
        .arg(merge_pr_path())
        .arg(fixture_path())
        .arg(which)
        .arg(env!("CARGO_BIN_EXE_loom-daemon"))
        .arg(head)
        .arg(if sc.gitea { "gitea" } else { "github" })
        .arg(if sc.dry_run { "true" } else { "false" })
        .arg(if sc.allow_stacked_children {
            "true"
        } else {
            "false"
        })
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let trace = fs::read_to_string(dir.join("out.trace")).unwrap_or_default();
    // A refusal is `error`, which exits the driver before its last line; every
    // other run ends its trace with `DONE`, after the pin flag.
    let finished = matches!(out.status.code(), Some(0) | Some(1))
        && ((out.status.code() == Some(0) && trace.ends_with("\nDONE\n"))
            || (out.status.code() == Some(1) && trace.contains("ERROR\t")));
    assert!(
        finished,
        "{which}/{}: driver did not finish ({:?})\ntrace:\n{trace}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        sc.name,
        out.status,
    );
    let pin = Command::new("git")
        .current_dir(dir.join("repo"))
        .args(["rev-parse", "refs/loom/parent/feature/issue-42"])
        .output()
        .unwrap();
    Side {
        rc: out.status.code().unwrap_or(-1),
        trace,
        gh: fs::read_to_string(dir.join("gh.trace")).unwrap(),
        pin: if pin.status.success() {
            String::from_utf8_lossy(&pin.stdout).trim().to_string()
        } else {
            String::new()
        },
    }
}

fn tmp(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("loom-pre-merge-guards-{tag}-"))
        .tempdir()
        .unwrap()
}

#[test]
fn differential_corpus_matches_the_retired_shell_byte_for_byte() {
    let corpus = corpus();
    let mut compared = 0;
    let (mut warned, mut refused, mut pinned, mut multi_line, mut asked) = (0, 0, 0, 0, 0);
    for sc in &corpus {
        // One repository, copied before either side runs, so the base SHA the
        // version policy messages name is the same bytes on both sides.
        let base = tmp(sc.name);
        let head = build(sc, base.path());
        let retired_dir = base.path().join("retired");
        let live_dir = base.path().join("live");
        fs::create_dir_all(&retired_dir).unwrap();
        fs::create_dir_all(&live_dir).unwrap();
        copy_dir(base.path(), &retired_dir, &["retired", "live"]);
        copy_dir(base.path(), &live_dir, &["retired", "live"]);

        let retired = run_side("retired", sc, &retired_dir, &head);
        let live = run_side("live", sc, &live_dir, &head);
        assert_eq!(retired.rc, live.rc, "{}/exit code", sc.name);
        assert_eq!(retired.trace, live.trace, "{}/warnings and refusals", sc.name);
        assert_eq!(retired.gh, live.gh, "{}/forge calls", sc.name);
        assert_eq!(retired.pin, live.pin, "{}/parent pin", sc.name);
        assert!(
            !live.trace.contains("FALLBACK"),
            "{}: the live wrapper fell back:\n{}",
            sc.name,
            live.trace
        );
        if retired.trace.contains("warning\t") {
            warned += 1;
        }
        refused += i32::from(retired.rc == 1);
        pinned += usize::from(!retired.pin.is_empty());
        multi_line += usize::from(retired.trace.contains("\n\n"));
        asked += usize::from(!retired.gh.is_empty());
        compared += 1;
    }
    assert_eq!(compared, corpus.len());
    // The comparison is only evidence if the corpus made both sides say and
    // do something: a refusal, a warning, a written pin, and a warning that
    // spans lines (the one-call shape) must each have been compared.
    assert!(warned >= 6, "corpus must replay warnings: {warned}");
    assert!(refused >= 4, "corpus must refuse: {refused}");
    assert!(pinned >= 3, "corpus must write the parent pin: {pinned}");
    assert!(multi_line >= 3, "corpus must replay a multi-line warning: {multi_line}");
    assert!(asked >= 10, "the stub gh must have been asked: {asked}");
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
            fs::copy(entry.path(), &to).unwrap();
        }
    }
}

#[test]
fn the_corpus_exercises_every_guard_and_outcome() {
    let names: Vec<&str> = corpus().iter().map(|s| s.name).collect();
    for wanted in [
        "children_pinned",
        "children_bypassed",
        "tip_unpinnable",
        "workflow_blocked",
        "workflow_blocked_dry_run",
        "version_blocked",
        "version_checker_fault",
        "version_blocked_after_children",
        "gitea_skips_the_github_guards",
    ] {
        assert!(names.contains(&wanted), "corpus lost {wanted}");
    }
}

/// The live wrapper under `set -euo pipefail`, with the three fallback guards
/// stubbed to record that the shell took them back.
const SKEW_HARNESS: &str = r#"
set -euo pipefail
mp="$1"; bin="$2"
export LOOM_DAEMON_BIN="$bin"
unset LOOM_DAEMON_SELF_BIN
warning() { printf 'warning\t%s\n' "$*" >&2; }
error() { printf 'ERROR\t%s\n' "$*" >&2; exit 1; }
REPO_NWO=owner/repo; PR_NUMBER=42; PR_BRANCH=feature/issue-42; REPO_ROOT=/repo
PR_HEAD_SHA=aaaa1111bbbb2222cccc3333dddd4444eeee5555; DEFAULT_BRANCH_NAME=main
FORGE_TYPE=github; DRY_RUN="$3"; ALLOW_STACKED_CHILDREN="$4"; STACKED_CHILDREN_PIN_WRITTEN=""
_check_no_open_stacked_children() { echo "FALLBACK stacked" >&2; }
_check_defaults_version_bump_collision() { echo "FALLBACK version" >&2; }
_check_workflow_scope() { echo "FALLBACK scope" >&2; }
# shellcheck source=/dev/null
source <(awk '/^_run_pre_merge_guards\(\) \{/ { on=1 }
              on { print }
              on && /^}$/ { exit }' "$mp")
# shellcheck source=/dev/null
source <(awk '/^_PRE_MERGE_GUARDS_RC=0$/ { on=1 }
              on { print }
              on && /^unset _PRE_MERGE_GUARDS_RC$/ { exit }' "$mp")
echo "PIN_WRITTEN=${STACKED_CHILDREN_PIN_WRITTEN:-}"
"#;

fn write_daemon(dir: &Path, body: &str) -> PathBuf {
    let p = dir.join("loom-daemon");
    fs::write(&p, format!("#!/usr/bin/env bash\n{body}")).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn run_skew(_dir: &Path, bin: Option<&Path>, dry_run: bool, allow_stacked: bool) -> Output {
    let mut cmd = Command::new("bash");
    cmd.arg("-c").arg(SKEW_HARNESS).arg("harness");
    clean_env(&mut cmd)
        .arg(merge_pr_path())
        .arg(bin.unwrap_or(Path::new("/nonexistent/loom-daemon")))
        .arg(if dry_run { "true" } else { "false" })
        .arg(if allow_stacked { "true" } else { "false" })
        .output()
        .unwrap()
}

#[test]
fn live_wrapper_version_skew_matrix_hands_the_guards_back_to_the_shell() {
    const HELP_WITH: &str = r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then
  printf '  pre-merge-guards\n'; exit 0
fi
"#;
    const HELP_WITHOUT: &str = r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then
  printf 'Usage: loom-daemon merge-pr [COMMAND]\nCommands:\n  stacked-children\n'
  exit 0
fi
echo "a binary lacking the verb must not be dispatched" >&2; exit 99
"#;
    // (name, daemon body, whether the fallback is said out loud, warnings replayed)
    let cases: &[(&str, &str, bool, usize)] = &[
        ("lacking", HELP_WITHOUT, false, 0),
        // Listed, then exits 0 having printed nothing: a muted binary.
        ("muted", HELP_WITH, true, 0),
        (
            "crashed",
            r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then printf '  pre-merge-guards\n'; exit 0; fi
printf 'WARNING\tpartial record\n'
exit 1
"#,
            true,
            1,
        ),
        (
            "done_with_payload",
            r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then printf '  pre-merge-guards\n'; exit 0; fi
printf 'LOOM-PRE-MERGE-GUARDS DONE\nstray\n'
"#,
            true,
            0,
        ),
        (
            "block_without_message",
            r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then printf '  pre-merge-guards\n'; exit 0; fi
printf 'LOOM-PRE-MERGE-GUARDS BLOCK\n'
exit 1
"#,
            true,
            0,
        ),
        (
            "uncounted_lines",
            r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then printf '  pre-merge-guards\n'; exit 0; fi
printf 'WARNING-LINES\t2\nonly one line\n'
"#,
            true,
            0,
        ),
    ];
    for (name, body, said_out_loud, replayed) in cases {
        let dir = tmp(&format!("skew-{name}"));
        let bin = write_daemon(dir.path(), body);
        let out = run_skew(dir.path(), Some(&bin), false, false);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{name}: {stderr}");
        for guard in ["stacked", "version", "scope"] {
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
        if *name == "uncounted_lines" {
            // The one line that did arrive is replayed as-is; the count it
            // announced was not met, so no terminator is looked for.
            assert_eq!(stderr.matches("warning\tonly one line\n").count(), 1, "{stderr}");
        }
    }

    // A binary that cannot be resolved at all dispatched nothing, so that
    // fallback is the silent one, like a daemon that predates the verb.
    let dir = tmp("skew-unresolvable");
    let out = run_skew(dir.path(), None, false, false);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("FALLBACK stacked"), "{stderr}");
    assert!(!stderr.contains("no result"), "{stderr}");
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn live_wrapper_takes_the_verb_and_replays_its_records_once() {
    let dir = tmp("taken");
    let bin = write_daemon(
        dir.path(),
        r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then
  printf '  pre-merge-guards\n'; exit 0
fi
[[ "$*" == "merge-pr pre-merge-guards --repo owner/repo --pr 42 --branch feature/issue-42 --head-sha aaaa1111bbbb2222cccc3333dddd4444eeee5555 --repo-root /repo --default-branch main --forge-type github --dry-run --allow-stacked-children" ]] || { echo "unexpected argv: $*" >&2; exit 98; }
printf 'PIN-WRITTEN\n'
printf 'WARNING-LINES\t3\nfirst line\n\n  ./x.sh 1 b\n'
printf 'WARNING\tone line\n'
printf 'LOOM-PRE-MERGE-GUARDS DONE\n'
"#,
    );
    let out = run_skew(dir.path(), Some(&bin), true, true);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("FALLBACK"), "{stderr}");
    // Three announced lines are ONE warning call: the blank line survives and
    // the indent is not a second record.
    assert!(
        stderr.contains("warning\tfirst line\n\n  ./x.sh 1 b\n"),
        "the multi-line warning was not one call:\n{stderr}"
    );
    assert_eq!(stderr.matches("warning\t").count(), 2, "{stderr}");
    assert!(stderr.contains("warning\tone line\n"), "{stderr}");
    assert!(stdout.contains("PIN_WRITTEN=true"), "{stdout}");
}

#[test]
fn live_wrapper_refuses_on_block_and_exits_one() {
    let dir = tmp("block");
    let bin = write_daemon(
        dir.path(),
        r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then
  printf '  pre-merge-guards\n'; exit 0
fi
printf 'WARNING\tsaid first\n'
printf 'LOOM-PRE-MERGE-GUARDS BLOCK\nMerge blocked: line one\n  line two\n'
exit 1
"#,
    );
    let out = run_skew(dir.path(), Some(&bin), false, false);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(!stderr.contains("FALLBACK"), "{stderr}");
    assert!(
        stderr.contains("warning\tsaid first\nERROR\tMerge blocked: line one\n  line two\n"),
        "{stderr}"
    );
}

#[test]
fn a_terminator_inside_an_announced_warning_is_only_payload() {
    let dir = tmp("spoof");
    let bin = write_daemon(
        dir.path(),
        r#"
if [[ "$1" == "merge-pr" && "$2" == "--help" ]]; then
  printf '  pre-merge-guards\n'; exit 0
fi
printf 'WARNING-LINES\t3\nLOOM-PRE-MERGE-GUARDS DONE\nLOOM-PRE-MERGE-GUARDS BLOCK\nlast\n'
printf 'WARNING-LINES\tnot-a-count\n'
exit 0
"#,
    );
    let out = run_skew(dir.path(), Some(&bin), false, false);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The announced lines are replayed as one warning; the malformed count
    // ends the parse with no terminator, so the shell takes the guards back
    // rather than reading the spoofed DONE as a clean run.
    assert!(
        stderr.contains("warning\tLOOM-PRE-MERGE-GUARDS DONE\nLOOM-PRE-MERGE-GUARDS BLOCK\nlast\n"),
        "{stderr}"
    );
    assert!(stderr.contains("no result"), "{stderr}");
    assert!(stderr.contains("FALLBACK stacked"), "{stderr}");
    assert_eq!(out.status.code(), Some(0));
}
