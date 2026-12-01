//! CLI contract for `loom-daemon forge check-branch <issue> [--branch NAME]
//! [--closed-pr-head]` (#9453 Phase 4, #10027, #16198).
//!
//! `sweep-lease-fence.sh` maps this command's exit codes onto its own abort
//! codes, so the codes are pinned here end to end through the real binary:
//!
//! | Exit | Meaning |
//! |---|---|
//! | `0` | branch exists — BRANCH_COLLISION |
//! | `1` | verified absent |
//! | `2` | unsafe `--branch` operand (refused before any `git` runs) |
//! | `6` | `--closed-pr-head` only: a dead PR's preserved head — of a PR closed without merging (#10027), or of a PR merged with its head an ancestor of the default branch (#16198) — and the issue has no open linked PR |
//!
//! `git` is a fake on `LOOM_GIT_BIN` that logs every invocation (`git.log`), so
//! a test can assert a read was NEVER spent; the forge is a fake `gh` that is
//! BOTH on a minimal `PATH` (the closed/merged-PR `pr list` probe resolves
//! `gh` off `PATH`, exactly like `worktree.sh`'s closed-unmerged arm) and on
//! `LOOM_GH_BIN` (the open-linked-PR union reads that seam), and logs every
//! invocation too (`gh.log`).
//!
//! The merged-head verdict (#16198) additionally asks a real `git merge-base
//! --is-ancestor` against `origin/<default branch>`, so its decisive cases run
//! the REAL `git` against a throwaway repository whose `origin` is a local
//! bare repo ([`merged_fixture`]); only the forge is still fake.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn write_exec(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
    }
    path
}

/// A fake `git` whose `ls-remote` reports `MOCK_LS_REMOTE` and answers nothing
/// else (`exit 1`). Every invocation is appended to `git.log`.
const FAKE_GIT: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$MOCK_DIR/git.log"
case "$1" in
  ls-remote)
    printf '%s\n' "$@" > "$MOCK_DIR/ls-remote.args"
    [ -n "${MOCK_LS_REMOTE:-}" ] && printf '%s\n' "$MOCK_LS_REMOTE"
    exit 0
    ;;
  *) exit 1 ;;
esac
"#;

/// A fake `gh`: `pr list` (the closed/merged-PR probe), `repo view` + `api
/// graphql` + `api …/timeline` (the open-linked-PR union). Every invocation is
/// appended to `gh.log`.
const FAKE_GH: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$MOCK_DIR/gh.log"
case "$1" in
  pr) printf '%s' "${MOCK_PR_LIST:-[]}" ;;
  repo) printf '%s\n' "rjwalters/loom" ;;
  api)
    case "$2" in
      graphql) printf '%s' "${MOCK_GRAPHQL_OUT:-}" ;;
      *) printf '%s' "${MOCK_TIMELINE_OUT:-}" ;;
    esac
    ;;
  *) exit 1 ;;
esac
"#;

/// A forge that cannot be asked at all: every call fails.
const FAILING_GH: &str = "#!/bin/sh\nexit 1\n";

fn graphql_nodes(nodes: &str) -> String {
    format!(
        "{{\"data\":{{\"repository\":{{\"issue\":{{\
         \"closedByPullRequestsReferences\":{{\"nodes\":[{nodes}]}}}}}}}}}}"
    )
}

/// The environment every harness here gives the daemon: the fake forge on both
/// seams, and nothing that could reach a real `gh`.
fn base_env(cmd: &mut Command, bin: &Path, mock_dir: &Path) {
    cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("MOCK_DIR", mock_dir)
        .env("LOOM_GH_BIN", bin.join("gh"))
        .env("LOOM_FORGE_TYPE", "github")
        .env("LOOM_CONFIG_DEFAULTS_FILE", "")
        .env("LOOM_WORKSPACES_PATH", mock_dir.join("workspaces.json"))
        .env_remove("LOOM_BRANCH_LANDED_OFFLINE")
        .env_remove("LOOM_DEFAULT_BRANCH");
}

/// The forge's "issue N has no open linked PR" answer for the fake `gh`.
fn none_open() -> Vec<(String, String)> {
    vec![
        ("MOCK_GRAPHQL_OUT".to_string(), graphql_nodes("")),
        ("MOCK_TIMELINE_OUT".to_string(), String::new()),
    ]
}

fn owned(env: &[(&str, &str)]) -> Vec<(String, String)> {
    env.iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

fn read_log(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap_or_default()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).trim().to_string()
}

/// One forge row: PR `number`, `state`, merged iff `merged` is set, head `sha`.
fn pr_row(number: u32, state: &str, merged: bool, sha: &str) -> String {
    let merged_at = if merged {
        "\"2026-11-30T00:00:00Z\""
    } else {
        "null"
    };
    format!(
        "{{\"number\":{number},\"state\":\"{state}\",\"mergedAt\":{merged_at},\"headRefOid\":\"{sha}\",\"url\":\"\"}}"
    )
}

fn pr_list(rows: &[String]) -> String {
    format!("[{}]", rows.join(","))
}

// --- the fake-git harness ------------------------------------------------------

struct Run {
    out: Output,
    ls_remote_args: String,
    gh_calls: String,
    git_calls: String,
}

fn run(args: &[&str], env: &[(String, String)]) -> Run {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let git = write_exec(&bin, "fake-git", FAKE_GIT);
    write_exec(&bin, "gh", FAKE_GH);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
    cmd.args(["forge", "check-branch"])
        .args(args)
        .current_dir(dir.path());
    base_env(&mut cmd, &bin, dir.path());
    cmd.env("LOOM_GIT_BIN", &git);
    cmd.envs(env.iter().map(|(k, v)| (k, v)));
    let out = cmd.output().unwrap();
    Run {
        out,
        ls_remote_args: read_log(dir.path(), "ls-remote.args"),
        gh_calls: read_log(dir.path(), "gh.log"),
        git_calls: read_log(dir.path(), "git.log"),
    }
}

const EXISTS: &str = "aef1c2d\trefs/heads/feature/issue-42";

#[test]
fn default_branch_is_feature_issue_n_and_absence_is_exit_one() {
    let r = run(&["42"], &[]);
    assert_eq!(r.out.status.code(), Some(1), "{:?}", r.out);
    assert!(r.ls_remote_args.contains("refs/heads/feature/issue-42"), "{}", r.ls_remote_args);
}

#[test]
fn branch_flag_probes_the_requested_branch() {
    let r = run(&["42", "--branch", "topic/mining-log"], &[]);
    assert_eq!(r.out.status.code(), Some(1));
    assert!(r.ls_remote_args.contains("refs/heads/topic/mining-log"), "{}", r.ls_remote_args);
    assert!(!r.ls_remote_args.contains("feature/issue-42"), "{}", r.ls_remote_args);
}

#[test]
fn an_unsafe_branch_operand_is_refused_with_exit_two_before_git_runs() {
    let r = run(&["42", "--branch=--upload-pack=/tmp/x"], &[]);
    assert_eq!(r.out.status.code(), Some(2));
    assert!(r.ls_remote_args.is_empty(), "git must not run: {}", r.ls_remote_args);
    assert!(r.git_calls.is_empty(), "git must not run: {}", r.git_calls);
}

/// Exit `0` on a bare existence answer — and, the contract the flag's doc
/// pins, NOT ONE forge call: without `--closed-pr-head` the command is one
/// `git ls-remote` plus the best-effort local date lookup, exactly as before
/// the flag existed (#16198 leaves this untouched).
#[test]
fn an_existing_branch_without_the_flag_is_exit_zero_and_makes_zero_forge_calls() {
    let r = run(&["42"], &owned(&[("MOCK_LS_REMOTE", EXISTS)]));
    assert_eq!(r.out.status.code(), Some(0));
    assert!(stderr(&r.out).contains("BRANCH_COLLISION"));
    let calls: Vec<&str> = r.git_calls.lines().collect();
    assert_eq!(
        calls,
        [
            "ls-remote --heads origin -- refs/heads/feature/issue-42",
            "log -1 --format=%cI aef1c2d",
        ],
        "{}",
        r.git_calls
    );
    assert!(r.gh_calls.is_empty(), "no forge call without the flag, got: {}", r.gh_calls);
}

#[test]
fn closed_pr_head_with_no_open_linked_pr_is_exit_six_with_the_pr_number() {
    let mut env = owned(&[
        ("MOCK_LS_REMOTE", EXISTS),
        ("MOCK_PR_LIST", &pr_list(&[pr_row(721, "CLOSED", false, "aef1c2d")])),
    ]);
    env.extend(none_open());
    let r = run(&["42", "--closed-pr-head"], &env);
    assert_eq!(r.out.status.code(), Some(6), "stderr: {}", stderr(&r.out));
    assert_eq!(stdout(&r.out), "721");
    assert!(stderr(&r.out).starts_with("CLOSED_PR_HEAD:"), "{}", stderr(&r.out));
    // A closed head never asks about ancestry: that read is the merged head's.
    assert!(!r.git_calls.contains("merge-base"), "{}", r.git_calls);
}

/// The #9447 shape: a racing claimant's fresh push has no PR at all yet.
#[test]
fn a_fresh_push_with_no_pr_stays_a_collision_under_the_flag() {
    let r = run(
        &["42", "--closed-pr-head"],
        &owned(&[("MOCK_LS_REMOTE", EXISTS), ("MOCK_PR_LIST", "[]")]),
    );
    assert_eq!(r.out.status.code(), Some(0));
    assert!(stderr(&r.out).contains("BRANCH_COLLISION"));
    assert!(!r.git_calls.contains("merge-base"), "{}", r.git_calls);
}

#[test]
fn closed_pr_head_but_an_open_linked_pr_stays_a_collision() {
    let env = owned(&[
        ("MOCK_LS_REMOTE", EXISTS),
        ("MOCK_PR_LIST", &pr_list(&[pr_row(721, "CLOSED", false, "aef1c2d")])),
        ("MOCK_GRAPHQL_OUT", &graphql_nodes(r#"{"number":900,"state":"OPEN"}"#)),
    ]);
    let r = run(&["42", "--closed-pr-head"], &env);
    assert_eq!(r.out.status.code(), Some(0), "stderr: {}", stderr(&r.out));
    assert!(stderr(&r.out).contains("open linked PR #900"), "stderr: {}", stderr(&r.out));
}

// --- a merged head against the fake git: which read is spent, and when (#16198)

fn merged_head_env(sha: &str) -> Vec<(String, String)> {
    let mut env = owned(&[
        ("MOCK_LS_REMOTE", EXISTS),
        ("MOCK_PR_LIST", &pr_list(&[pr_row(7900, "MERGED", true, sha)])),
    ]);
    env.extend(none_open());
    env
}

/// The default branch does not resolve (not a repository): the ancestry
/// question cannot even be asked, and an unanswerable check never loosens the
/// verdict. No `merge-base` is spent, because there is nothing to ask it
/// against.
#[test]
fn a_merged_head_whose_default_branch_does_not_resolve_stays_a_collision() {
    let r = run(&["42", "--closed-pr-head"], &merged_head_env("aef1c2d"));
    assert_eq!(r.out.status.code(), Some(0), "stderr: {}", stderr(&r.out));
    let err = stderr(&r.out);
    assert!(err.contains("BRANCH_COLLISION"), "{err}");
    assert!(err.contains("head of merged PR #7900"), "{err}");
    assert!(err.contains("could not be answered"), "{err}");
    assert!(!err.contains("MERGED_PR_HEAD"), "{err}");
    assert!(!r.git_calls.contains("merge-base"), "{}", r.git_calls);
}

/// The ancestry read is spent EXACTLY ONCE, and only after a merged head
/// matched: here the fake `git` gives git's own definite "not an ancestor"
/// (exit 1), the squash-merge shape, which stays a collision.
#[test]
fn a_merged_head_git_places_off_the_default_branch_stays_a_collision() {
    let mut env = merged_head_env("aef1c2d");
    env.push(("LOOM_DEFAULT_BRANCH".to_string(), "main".to_string()));
    let r = run(&["42", "--closed-pr-head"], &env);
    assert_eq!(r.out.status.code(), Some(0), "stderr: {}", stderr(&r.out));
    let err = stderr(&r.out);
    assert!(err.contains("BRANCH_COLLISION"), "{err}");
    assert!(err.contains("head of merged PR #7900"), "{err}");
    assert!(err.contains("NOT an ancestor"), "{err}");
    assert!(!err.contains("MERGED_PR_HEAD"), "{err}");
    let merge_base_calls: Vec<&str> = r
        .git_calls
        .lines()
        .filter(|l| l.starts_with("merge-base"))
        .collect();
    assert_eq!(
        merge_base_calls,
        ["merge-base --is-ancestor -- aef1c2d refs/remotes/origin/main"],
        "{}",
        r.git_calls
    );
}

/// Two PRs at one tip, one merged and one closed without merging: the
/// pre-#16198 closed-head answer wins, and ancestry is never asked.
#[test]
fn a_closed_unmerged_head_outranks_a_merged_one_at_the_same_tip() {
    let env = owned(&[
        ("MOCK_LS_REMOTE", EXISTS),
        (
            "MOCK_PR_LIST",
            &pr_list(&[
                pr_row(7900, "MERGED", true, "aef1c2d"),
                pr_row(721, "CLOSED", false, "aef1c2d"),
            ]),
        ),
        ("MOCK_GRAPHQL_OUT", &graphql_nodes("")),
        ("MOCK_TIMELINE_OUT", ""),
    ]);
    let r = run(&["42", "--closed-pr-head"], &env);
    assert_eq!(r.out.status.code(), Some(6), "stderr: {}", stderr(&r.out));
    assert_eq!(stdout(&r.out), "721");
    let err = stderr(&r.out);
    assert!(err.starts_with("CLOSED_PR_HEAD:"), "{err}");
    assert!(!err.contains("MERGED_PR_HEAD"), "{err}");
    assert!(!r.git_calls.contains("merge-base"), "{}", r.git_calls);
}

// --- a merged head against REAL git (#16198) -----------------------------------
//
// The incident (klayout-tools#7986): a Builder returns to an open issue after
// its first PR merged, the repository retained `feature/issue-N`, and the
// pre-push fence aborted the ordinary follow-up push as a collision although
// the retained tip was already on the default branch.

/// The ambient `git`, by absolute path, so the daemon's ancestry read runs
/// the same binary the fixture itself was built with.
fn real_git() -> PathBuf {
    let out = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .expect("sh -c 'command -v git'");
    PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(real_git())
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    Command::new(real_git())
        .args(args)
        .current_dir(dir)
        .output()
        .is_ok_and(|o| o.status.success())
}

fn commit_all(dir: &Path, file: &str, text: &str, msg: &str) -> String {
    std::fs::write(dir.join(file), text).unwrap();
    git_out(dir, &["add", "-A"]);
    git_out(dir, &["commit", "-q", "-m", msg]);
    git_out(dir, &["rev-parse", "HEAD"])
}

fn path(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// The #16198 shape, built with the real `git`:
///
/// ```text
///   default:  I ───────────M────A      M = the merge of PR #7900
///                 \       /    \      A = the default branch, advanced
///   issue-42:       H ────┘             H = PR #7900's head, RETAINED on origin
/// ```
///
/// `H` is an ancestor of `origin/<default>`; `feature/issue-42` was never
/// deleted; and a push of `A` over it is an ordinary fast-forward.
struct MergedFixture {
    dir: tempfile::TempDir,
    /// The clone the daemon runs in: on the default branch, every `origin/*`
    /// ref current.
    work: PathBuf,
    /// A `--single-branch` clone taken BEFORE the PR branch existed: its
    /// `origin/<default>` predates the merge and `H`'s commit was never
    /// fetched, so it is not locally reachable there.
    stale: PathBuf,
    /// The fake forge's directory.
    bin: PathBuf,
    /// A directory whose only forge is one that cannot be asked.
    dead_bin: PathBuf,
    /// PR #7900's head commit: the retained tip of `feature/issue-42`.
    head: String,
}

fn merged_fixture(default_branch: &str) -> MergedFixture {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("origin.git");
    let work = dir.path().join("work");
    let stale = dir.path().join("stale");
    let bin = dir.path().join("bin");
    let dead_bin = dir.path().join("dead-bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::create_dir(&dead_bin).unwrap();
    write_exec(&bin, "gh", FAKE_GH);
    write_exec(&dead_bin, "gh", FAILING_GH);

    git_out(dir.path(), &["init", "-q", "-b", default_branch, "--bare", &path(&origin)]);
    git_out(dir.path(), &["init", "-q", "-b", default_branch, &path(&work)]);
    for (k, v) in [
        ("user.email", "t@t"),
        ("user.name", "t"),
        ("commit.gpgsign", "false"),
    ] {
        git_out(&work, &["config", k, v]);
    }
    git_out(&work, &["commit", "--allow-empty", "-q", "-m", "init"]);
    git_out(&work, &["remote", "add", "origin", &path(&origin)]);
    git_out(&work, &["push", "-q", "origin", default_branch]);

    // Taken now, single-branch: this clone never sees the PR branch or the
    // merge, which is what keeps H unreachable from it below.
    git_out(
        dir.path(),
        &[
            "clone",
            "-q",
            "--single-branch",
            "--branch",
            default_branch,
            &path(&origin),
            &path(&stale),
        ],
    );

    // PR #7900's head.
    git_out(&work, &["checkout", "-q", "-b", "feature/issue-42"]);
    let head = commit_all(&work, "first.txt", "first increment\n", "feat: first increment");
    git_out(&work, &["push", "-q", "origin", "feature/issue-42"]);

    // The PR merges (a true merge, so H lands on the default branch), the head
    // branch is retained, and the default branch moves on.
    git_out(&work, &["checkout", "-q", default_branch]);
    git_out(
        &work,
        &[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "Merge pull request #7900 from example/feature/issue-42",
            "feature/issue-42",
        ],
    );
    commit_all(&work, "advance.txt", "later\n", "default: advance past the merge");
    git_out(&work, &["push", "-q", "origin", default_branch]);

    let origin_default = format!("refs/remotes/origin/{default_branch}");
    assert!(
        git_ok(&work, &["merge-base", "--is-ancestor", &head, &origin_default]),
        "fixture: the merged head must be an ancestor of {origin_default}"
    );
    let retained = git_out(&work, &["ls-remote", "--heads", "origin", "feature/issue-42"]);
    assert!(
        retained.starts_with(&head),
        "fixture: the branch must be retained on origin at the merged head: {retained}"
    );
    assert!(
        !git_ok(&stale, &["cat-file", "-e", &head]),
        "fixture: the merged head must NOT be reachable in the stale clone"
    );

    MergedFixture {
        dir,
        work,
        stale,
        bin,
        dead_bin,
        head,
    }
}

impl MergedFixture {
    /// The forge's answer for this fixture: PR `number` merged at `head`.
    fn merged_pr(&self, number: u32) -> String {
        pr_list(&[pr_row(number, "MERGED", true, &self.head)])
    }

    /// Run the real binary from `cwd` with the REAL `git`, the forge in `bin`
    /// alone first on `PATH`, and `MOCK_PR_LIST` set to `prs`.
    fn run_from(
        &self,
        cwd: &Path,
        bin: &Path,
        issue: u32,
        prs: &str,
        env: &[(String, String)],
    ) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
        cmd.args([
            "forge",
            "check-branch",
            &issue.to_string(),
            "--closed-pr-head",
        ])
        .current_dir(cwd);
        base_env(&mut cmd, bin, self.dir.path());
        // The ancestry read goes through LOOM_GIT_BIN; the default-branch
        // ladder resolves `git` off PATH, so the real binary's own directory
        // is on it too.
        let git = real_git();
        cmd.env(
            "PATH",
            format!("{}:{}:/usr/bin:/bin", bin.display(), git.parent().unwrap().display()),
        )
        .env("LOOM_GIT_BIN", &git)
        .env("MOCK_PR_LIST", prs);
        cmd.envs(env.iter().map(|(k, v)| (k, v)));
        cmd.output().unwrap()
    }

    fn run(&self, cwd: &Path, issue: u32, prs: &str, env: &[(String, String)]) -> Output {
        self.run_from(cwd, &self.bin, issue, prs, env)
    }
}

/// A `0` collision whose stderr explains itself with every `needle`, and
/// which is not the merged-head exemption.
fn assert_collision(out: &Output, must_contain: &[&str]) {
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(out));
    let err = stderr(out);
    assert!(err.contains("BRANCH_COLLISION"), "{err}");
    assert!(!err.contains("MERGED_PR_HEAD"), "{err}");
    for needle in must_contain {
        assert!(err.contains(needle), "{needle:?} missing from: {err}");
    }
}

/// The acceptance: retained merged head, on the default branch, no open PR, no
/// open linked PR → exit `6` with the merged PR's number and the
/// `MERGED_PR_HEAD:` diagnostic — and the follow-up push really is an ordinary
/// fast-forward, no force needed.
#[test]
fn a_merged_prs_retained_head_on_the_default_branch_is_exit_six_and_pushes_fast_forward() {
    let f = merged_fixture("main");
    let out = f.run(&f.work, 42, &f.merged_pr(7900), &none_open());
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(6), "stderr: {err}");
    assert_eq!(stdout(&out), "7900");
    assert!(err.starts_with("MERGED_PR_HEAD:"), "{err}");
    assert!(err.contains("PR #7900, MERGED,"), "{err}");
    assert!(err.contains("fast-forward push"), "{err}");
    assert!(!err.contains("BRANCH_COLLISION"), "{err}");
    assert!(!err.contains("CLOSED WITHOUT MERGING"), "{err}");
    assert!(!err.contains("different branch"), "{err}");

    // The Builder's next increment, built on the advanced default branch,
    // pushes over the retained tip WITHOUT --force.
    let next = git_out(&f.work, &["rev-parse", "HEAD"]);
    git_out(&f.work, &["push", "-q", "origin", "HEAD:refs/heads/feature/issue-42"]);
    let tip = git_out(&f.work, &["ls-remote", "--heads", "origin", "feature/issue-42"]);
    assert!(tip.starts_with(&next), "the fast-forward push did not land: {tip}");
}

/// The default branch is resolved through the shared ladder, never hard-coded
/// as `main`: a `master`-default repository gets the same verdict.
#[test]
fn the_default_branch_is_resolved_not_hard_coded() {
    let f = merged_fixture("master");
    let out = f.run(&f.work, 42, &f.merged_pr(7900), &none_open());
    assert_eq!(out.status.code(), Some(6), "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "7900");
    assert!(stderr(&out).starts_with("MERGED_PR_HEAD:"), "{}", stderr(&out));
}

/// The squash-merge shape: the forge says MERGED, but the PR head never landed
/// on the default branch (its content did, as a different commit), so a push
/// over it would still need a force.
#[test]
fn a_merged_head_off_the_default_branch_is_still_a_collision() {
    let f = merged_fixture("main");
    git_out(&f.work, &["checkout", "-q", "-b", "feature/issue-43"]);
    let squashed =
        commit_all(&f.work, "squash.txt", "landed as a squash\n", "feat: squash-merged work");
    git_out(&f.work, &["push", "-q", "origin", "feature/issue-43"]);
    git_out(&f.work, &["checkout", "-q", "main"]);
    git_out(&f.work, &["merge", "-q", "--squash", "feature/issue-43"]);
    git_out(&f.work, &["commit", "-q", "-m", "feat: squash-merged work (#7901)"]);
    git_out(&f.work, &["push", "-q", "origin", "main"]);
    assert!(
        !git_ok(
            &f.work,
            &[
                "merge-base",
                "--is-ancestor",
                &squashed,
                "refs/remotes/origin/main"
            ]
        ),
        "fixture: a squash-merged head is NOT an ancestor of main"
    );

    let out =
        f.run(&f.work, 43, &pr_list(&[pr_row(7901, "MERGED", true, &squashed)]), &none_open());
    assert_collision(&out, &["head of merged PR #7901", "NOT an ancestor"]);
}

/// The tip moved past the merged head: live work the merge never saw, so not
/// a dead head.
#[test]
fn a_tip_moved_past_the_merged_head_is_still_a_collision() {
    let f = merged_fixture("main");
    git_out(&f.work, &["checkout", "-q", "feature/issue-42"]);
    commit_all(&f.work, "second.txt", "a later push\n", "feat: a push the merge never saw");
    git_out(&f.work, &["push", "-q", "origin", "feature/issue-42"]);
    git_out(&f.work, &["checkout", "-q", "main"]);

    let out = f.run(&f.work, 42, &f.merged_pr(7900), &none_open());
    assert_collision(&out, &["not a closed-unmerged or merged PR's preserved head"]);
}

/// A later open PR heads the same branch: live work, not a dead head.
#[test]
fn a_merged_head_with_an_open_pr_on_the_branch_is_still_a_collision() {
    let f = merged_fixture("main");
    let prs = pr_list(&[
        pr_row(7900, "MERGED", true, &f.head),
        pr_row(7902, "OPEN", false, &f.head),
    ]);
    let out = f.run(&f.work, 42, &prs, &none_open());
    assert_collision(&out, &["not a closed-unmerged or merged PR's preserved head"]);
}

/// The issue-keyed leg: an open linked PR on ANY branch is a competing PR.
#[test]
fn a_merged_head_with_an_open_linked_pr_on_the_issue_is_still_a_collision() {
    let f = merged_fixture("main");
    let open = owned(&[("MOCK_GRAPHQL_OUT", &graphql_nodes(r#"{"number":900,"state":"OPEN"}"#))]);
    let out = f.run(&f.work, 42, &f.merged_pr(7900), &open);
    assert_collision(&out, &["It heads merged PR #7900", "open linked PR #900"]);
}

/// Ancestry unanswerable — the merged head's commit is not locally reachable
/// (a clone that never fetched it): unknown evidence never loosens the verdict.
#[test]
fn a_merged_head_that_is_not_locally_reachable_fails_closed() {
    let f = merged_fixture("main");
    let out = f.run(&f.stale, 42, &f.merged_pr(7900), &none_open());
    assert_collision(&out, &["head of merged PR #7900", "could not be answered"]);
}

/// A forge that cannot be asked is not a merged match: a `gh` that fails
/// outright, and the offline seam that short-circuits the probe before any
/// read, both keep the collision.
#[test]
fn an_unavailable_forge_is_still_a_collision_for_a_merged_head() {
    let f = merged_fixture("main");
    let out = f.run_from(&f.work, &f.dead_bin, 42, &f.merged_pr(7900), &none_open());
    assert_collision(&out, &["the forge could not be asked"]);

    let offline = owned(&[("LOOM_BRANCH_LANDED_OFFLINE", "1")]);
    let out = f.run(&f.work, 42, &f.merged_pr(7900), &offline);
    assert_collision(&out, &["the forge could not be asked"]);
}

// Fail this test binary on any spawn of the real `gh` (#10225, extends #10138).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;
