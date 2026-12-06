//! `loom-daemon branch-update strategy` end to end, `branch-update apply`
//! against a fixture origin, and the Doctor prompt's update recipes run against
//! the real binary (#10771, #15913).
//!
//! The policy's pure decision is unit-tested next to it
//! (`src/branch_update_tests.rs`). This file pins the parts a unit test cannot:
//! the CLI's stdout contract, the forge read through a fake `gh`, the cache,
//! and — the incident itself — that the Doctor's own "Pin the lease" block, in
//! a merge-commit-only repository, updates a conflicting PR branch with a merge
//! commit and a plain push, keeping every commit other agents pushed. The bare
//! origin refuses non-fast-forward pushes, so a force push cannot pass.
//!
//! `apply` is the fetch, the base check and the merge-or-rebase in one verb:
//! no transcript can re-type the first and last while dropping the check
//! between them (#15913). Its contract — the tip on stdout, a distinct exit
//! code per outcome, a refusal that touches nothing — is pinned here against
//! the real binary.
//!
//! It also scans the role prompts: a `git rebase origin/...` in a fenced block
//! must sit behind the strategy answer, a `branch-update apply --mode rebase`
//! likewise, and a push may never carry a bare `--force-with-lease` (#10069) or
//! `--force`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod exec_support;
use exec_support::write_executable;

const BIN: &str = env!("CARGO_BIN_EXE_loom-daemon");

fn git(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .expect("git runs")
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let out = git(dir, args);
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A scratch dir holding a fake `gh` for repository settings and the PR
/// snapshot, and a `loom-daemon` symlink to the binary under test.
struct Tools {
    dir: tempfile::TempDir,
}

impl Tools {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("gh-calls.log");
        let answer = dir.path().join("repo.json");
        let pr_base = dir.path().join("pr-base");
        std::fs::write(&pr_base, "main\n").expect("default PR base");
        let pr_base_sha = dir.path().join("pr-base-sha");
        write_executable(
            &dir.path().join("gh"),
            format!(
                r#"#!/bin/sh
set -e
echo "$*" >> '{}'
if [ "$1" = api ] && [ -f '{}' ]; then cat '{}'; exit 0; fi
head_remote=${{FIXTURE_PR_REMOTE:-origin}}
case "$1 $2 $3" in
'config get git_protocol') echo https; exit 0 ;;
# gh's protocol need not be the transport origin uses: a same-repository push
# must use origin's own URL, so the gh-derived one here is unusable.
'repo view fixture.test/base/repo') echo /nonexistent/gh-derived-base.git; exit 0 ;;
'repo view fixture.test/fork/repo') echo "${{FIXTURE_FORK_URL:?}}"; exit 0 ;;
esac
if [ "$1 $2 $3" = 'pr view 1' ]; then
    base=$(cat '{}')
    [ -n "$base" ]
    head=$(git ls-remote "$head_remote" refs/heads/feature/x | cut -f1)
    base_sha=$(git ls-remote origin "refs/heads/$base" | cut -f1)
    [ ! -f '{}' ] || base_sha=$(cat '{}')
    printf '1\tOPEN\tfeature/x\t%s\t%s\t%s\t%s\n' "$head" "$base" "$base_sha" "${{FIXTURE_PR_REPO:-fixture.test/base/repo}}"
    exit 0
fi
echo 'HTTP 403: Resource not accessible' >&2; exit 1
"#,
                log.display(),
                answer.display(),
                answer.display(),
                pr_base.display(),
                pr_base_sha.display(),
                pr_base_sha.display(),
            ),
        );
        #[cfg(unix)]
        std::os::unix::fs::symlink(BIN, dir.path().join("loom-daemon")).expect("symlink");
        Tools { dir }
    }

    fn answer(&self, json: Option<&str>) {
        let p = self.dir.path().join("repo.json");
        match json {
            Some(j) => std::fs::write(p, j).expect("write"),
            None => {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    fn pr_base(&self, base: &str) {
        std::fs::write(self.dir.path().join("pr-base"), base).expect("PR base");
    }

    /// The PR's recorded base (`baseRefOid`) when it is not the live ref tip.
    fn pr_base_sha(&self, sha: Option<&str>) {
        let p = self.dir.path().join("pr-base-sha");
        match sha {
            Some(s) => std::fs::write(p, s).expect("write"),
            None => {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    fn gh_calls(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("gh-calls.log"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn path_env(&self) -> String {
        format!("{}:/usr/bin:/bin", self.dir.path().display())
    }

    fn apply(&self, cmd: &mut Command) {
        cmd.env("PATH", self.path_env())
            .env("LOOM_GH_BIN", self.dir.path().join("gh"))
            .env("LOOM_FORGE_TYPE", "github")
            .env("LOOM_CONFIG_DEFAULTS_FILE", "")
            .env_remove("LOOM_BRANCH_UPDATE_STRATEGY");
    }
}

/// A checkout whose origin names a GitHub repo (never contacted: `gh` is fake).
fn checkout() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    ok(dir.path(), &["init", "-q", "-b", "main"]);
    ok(
        dir.path(),
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widget.git",
        ],
    );
    dir
}

fn strategy(tools: &Tools, repo: &Path, args: &[&str], env: &[(&str, &str)]) -> (String, String) {
    let mut cmd = Command::new(BIN);
    cmd.args(["branch-update", "strategy"])
        .args(args)
        .current_dir(repo);
    tools.apply(&mut cmd);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("runs");
    assert!(out.status.success(), "strategy must always exit 0: {out:?}");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn auto_reads_the_forge_settings_and_fails_toward_merge() {
    let cases = [
        (Some(r#"{"allow_merge_commit":true,"allow_rebase_merge":true}"#), "rebase\n"),
        (
            Some(
                r#"{"allow_merge_commit":true,"allow_squash_merge":false,"allow_rebase_merge":false}"#,
            ),
            "merge\n",
        ),
        (Some(r#"{"allow_squash_merge":true}"#), "merge\n"),
        (Some("not json"), "merge\n"),
        (None, "merge\n"),
    ];
    for (answer, want) in cases {
        let tools = Tools::new();
        let repo = checkout();
        tools.answer(answer);
        let (out, err) = strategy(&tools, repo.path(), &[], &[]);
        assert_eq!(out, want, "answer {answer:?}: stderr {err}");
        assert!(err.starts_with("branch-update: "), "reason on stderr: {err}");
    }
}

#[test]
fn a_forge_answer_is_cached_per_run_and_no_cache_rereads() {
    let tools = Tools::new();
    let repo = checkout();
    tools.answer(Some(r#"{"allow_rebase_merge":true}"#));
    assert_eq!(strategy(&tools, repo.path(), &[], &[]).0, "rebase\n");
    tools.answer(Some(r#"{"allow_rebase_merge":false}"#));
    assert_eq!(strategy(&tools, repo.path(), &["--quiet"], &[]).0, "rebase\n");
    assert_eq!(tools.gh_calls(), 1, "the second call was answered from the cache");
    assert_eq!(strategy(&tools, repo.path(), &["--no-cache"], &[]).0, "merge\n");
    assert_eq!(tools.gh_calls(), 2);
}

#[test]
fn an_unknown_answer_is_not_cached() {
    let tools = Tools::new();
    let repo = checkout();
    tools.answer(None);
    assert_eq!(strategy(&tools, repo.path(), &[], &[]).0, "merge\n");
    tools.answer(Some(r#"{"allow_rebase_merge":true}"#));
    assert_eq!(strategy(&tools, repo.path(), &[], &[]).0, "rebase\n");
}

#[test]
fn overrides_beat_the_forge_and_an_unreadable_one_merges() {
    let tools = Tools::new();
    let repo = checkout();
    tools.answer(Some(r#"{"allow_rebase_merge":true}"#));
    let env_merge = [("LOOM_BRANCH_UPDATE_STRATEGY", "merge")];
    assert_eq!(strategy(&tools, repo.path(), &[], &env_merge).0, "merge\n");
    let env_bad = [("LOOM_BRANCH_UPDATE_STRATEGY", "squash")];
    let (out, err) = strategy(&tools, repo.path(), &[], &env_bad);
    assert_eq!(out, "merge\n");
    assert!(err.contains("failing toward merge"), "{err}");
    assert_eq!(tools.gh_calls(), 0, "an explicit override never reads the forge");

    tools.answer(Some(r#"{"allow_rebase_merge":false}"#));
    std::fs::create_dir_all(repo.path().join(".loom")).expect("mkdir");
    std::fs::write(repo.path().join(".loom/config.json"), r#"{"branchUpdateStrategy":"rebase"}"#)
        .expect("write");
    let (out, err) = strategy(&tools, repo.path(), &[], &[]);
    assert_eq!(out, "rebase\n", "{err}");
    assert!(err.contains("branchUpdateStrategy=rebase"), "{err}");
}

#[test]
fn gitea_is_not_probed_and_merges() {
    let tools = Tools::new();
    let repo = checkout();
    tools.answer(Some(r#"{"allow_rebase_merge":true}"#));
    let (out, err) = strategy(&tools, repo.path(), &[], &[("LOOM_FORGE_TYPE", "gitea")]);
    assert_eq!(out, "merge\n", "{err}");
    assert_eq!(tools.gh_calls(), 0);
}

// ---------------------------------------------------------------------------
// The Doctor prompt's merge-mode update, against the real binary.
// ---------------------------------------------------------------------------

fn doctor_prompt() -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../defaults/.claude/commands/loom/doctor.md");
    std::fs::read_to_string(p).expect("doctor.md")
}

/// The fenced bash block under `heading` in the Doctor prompt, verbatim.
fn prompt_block(heading: &str) -> String {
    let doctor = doctor_prompt();
    let from = doctor.find(heading).expect("heading");
    let rest = &doctor[from..];
    let open = rest.find("```bash\n").expect("fence") + "```bash\n".len();
    let close = rest[open..].find("```").expect("close");
    rest[open..open + close].to_string()
}

/// A merge-commit-only origin (non-fast-forward pushes refused, the forge
/// answering `allow_rebase_merge=false`) where another agent already merged
/// `main` into `feature/x`, and `main` then moved with a change that conflicts
/// with the PR. Returns (tmp, origin, doctor's checkout, the other agent's
/// merge commit).
fn merge_only_fixture(tools: &Tools) -> (tempfile::TempDir, PathBuf, PathBuf, String) {
    tools.answer(Some(
        r#"{"allow_merge_commit":true,"allow_squash_merge":false,"allow_rebase_merge":false}"#,
    ));
    let tmp = tempfile::tempdir().expect("tempdir");
    let origin = tmp.path().join("origin.git");
    ok(
        tmp.path(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    ok(&origin, &["config", "receive.denyNonFastForwards", "true"]);
    ok(&origin, &["config", "receive.denyDeletes", "true"]);

    let agent = tmp.path().join("agent");
    ok(
        tmp.path(),
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            agent.to_str().unwrap(),
        ],
    );
    let commit = |dir: &Path, file: &str, body: &str, msg: &str| {
        std::fs::write(dir.join(file), body).expect("write");
        ok(dir, &["add", file]);
        ok(dir, &["commit", "-q", "-m", msg]);
    };
    commit(&agent, "a.txt", "base\n", "base");
    ok(&agent, &["push", "-q", "origin", "main"]);
    ok(&agent, &["checkout", "-q", "-b", "feature/x"]);
    commit(&agent, "f.txt", "the PR's version\n", "feature");
    ok(&agent, &["push", "-q", "-u", "origin", "feature/x"]);
    // main moves; the other agent merges it in (the commit #10771 lost).
    ok(&agent, &["checkout", "-q", "main"]);
    commit(&agent, "b.txt", "b\n", "main moves");
    ok(&agent, &["push", "-q", "origin", "main"]);
    ok(&agent, &["checkout", "-q", "feature/x"]);
    ok(
        &agent,
        &[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "other agent: merge main",
            "main",
        ],
    );
    ok(&agent, &["push", "-q", "origin", "feature/x"]);
    let their_merge = ok(&agent, &["rev-parse", "HEAD"]);
    // main moves again, conflicting with the PR.
    ok(&agent, &["checkout", "-q", "main"]);
    commit(&agent, "f.txt", "main's version\n", "main conflicts");
    ok(&agent, &["push", "-q", "origin", "main"]);

    // The Doctor's checkout, on the PR head. Its origin is a local path; the
    // fake gh answers merge-only for whatever owner/repo that parses to.
    let work = tmp.path().join("work");
    ok(
        tmp.path(),
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            work.to_str().unwrap(),
        ],
    );
    ok(&work, &["checkout", "-q", "feature/x"]);
    (tmp, origin, work, their_merge)
}

/// Run `script` with bash in `dir`, through the fake `gh` and the real
/// `loom-daemon`, with `extra` environment variables on top.
fn bash_in(tools: &Tools, dir: &Path, script: &str, extra: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new("bash");
    cmd.arg("-c").arg(script).current_dir(dir);
    tools.apply(&mut cmd);
    cmd.env("PR_REPO", "fixture.test/base/repo")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t");
    for (k, v) in extra {
        cmd.env(k, v);
    }
    cmd.output().expect("bash runs")
}

fn bash(tools: &Tools, dir: &Path, script: &str) -> Output {
    bash_in(tools, dir, script, &[])
}

fn doctor_push_script(fix: &str) -> String {
    format!(
        "set -e\nN=1\nCLAIM_HEAD_SHA=$(git rev-parse HEAD)\n{}\n{fix}\n{}",
        prompt_block("### Verify the pin"),
        prompt_block("### Pin the lease")
    )
}

#[test]
fn the_doctor_merges_a_conflicting_branch_and_pushes_without_force() {
    let tools = Tools::new();
    let (_tmp, _origin, work, their_merge) = merge_only_fixture(&tools);
    let claim = ok(&work, &["rev-parse", "HEAD"]);

    // First pass: the Doctor's fix, then the block. The merge stops on the
    // conflict, before anything is pushed.
    let fix = "echo fix > g.txt && git add g.txt && git commit -q -m 'doctor: fix'";
    let first = bash(&tools, &work, &doctor_push_script(fix));
    assert!(!first.status.success(), "a conflict must stop the block");
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(stderr.contains("branch-update: merge"), "the strategy was asked: {stderr}");
    let live = ok(&work, &["ls-remote", "origin", "refs/heads/feature/x"]);
    assert!(live.starts_with(&their_merge), "nothing pushed mid-conflict: {live}");

    // Resolve in place, finish the merge, and resume at the block.
    std::fs::write(work.join("f.txt"), "resolved\n").expect("write");
    ok(&work, &["add", "f.txt"]);
    ok(&work, &["commit", "-q", "--no-edit"]);
    let resume = format!(
        "set -e\nN=1\nCLAIM_HEAD_SHA={claim}\n{}\n{}",
        prompt_block("### Verify the pin"),
        prompt_block("### Pin the lease")
    );
    let second = bash(&tools, &work, &resume);
    assert!(
        second.status.success(),
        "resume must push: {}",
        String::from_utf8_lossy(&second.stderr)
    );

    // The PR-lease fence ran before the push (#9401). This fixture is no
    // Loom checkout, so it finds no lease evidence and lets the push through.
    let err = String::from_utf8_lossy(&second.stderr);
    assert!(err.contains("lease pr: "), "the lease fence ran: {err}");
    let head = ok(&work, &["rev-parse", "HEAD"]);
    let live = ok(&work, &["ls-remote", "origin", "refs/heads/feature/x"]);
    assert!(live.starts_with(&head), "the remote is at the Doctor's head");
    let parents = ok(&work, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(parents.split_whitespace().count(), 3, "HEAD is a merge commit");
    let msg = ok(&work, &["log", "-1", "--format=%s"]);
    assert!(
        msg.starts_with("Merge origin/main into feature/x") && msg.contains("Doctor"),
        "the merge names its reason: {msg}"
    );
    for kept in [&their_merge, &claim] {
        assert!(
            git(&work, &["merge-base", "--is-ancestor", kept, "HEAD"])
                .status
                .success(),
            "{kept} (pushed before the Doctor ran) is still in the branch's history"
        );
    }
    assert!(
        git(&work, &["merge-base", "--is-ancestor", "origin/main", "HEAD"])
            .status
            .success(),
        "the branch now contains main"
    );
}

/// The same block in rebase mode, still through the real verb: the strategy
/// answers `rebase`, the one-line mode selection hands `--mode rebase` to the
/// verb, the branch is replayed onto the fetched tip, and the push is the
/// pinned lease. The fixture's origin is a local path, so the strategy comes
/// from the env override rather than the forge.
#[test]
fn doctor_push_block_rebases_through_the_real_verb_and_pushes_a_pinned_lease() {
    let tools = Tools::new();
    let (tmp, origin, work, _their_merge) = merge_only_fixture(&tools);
    ok(&origin, &["config", "receive.denyNonFastForwards", "false"]);
    advance_main_without_conflict(&tmp);
    let tip = remote_tip(&work, "refs/heads/main");

    let fix = "echo fix > g.txt && git add g.txt && git commit -q -m 'doctor: fix'";
    let out = bash_in(
        &tools,
        &work,
        &doctor_push_script(fix),
        &[("LOOM_BRANCH_UPDATE_STRATEGY", "rebase")],
    );
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("branch-update: rebase"), "the strategy answered rebase: {err}");
    assert!(
        git(&work, &["merge-base", "--is-ancestor", &tip, "HEAD"])
            .status
            .success(),
        "the branch was replayed onto the fetched tip"
    );
    assert_eq!(
        ok(&work, &["rev-list", "--parents", "-n", "1", "HEAD"])
            .split_whitespace()
            .count(),
        2,
        "rebase mode leaves no merge commit"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("f.txt")).expect("read"),
        "the PR's version\n",
        "the PR's own change survived the replay"
    );
    assert_eq!(ok(&work, &["log", "-1", "--format=%s"]), "doctor: fix");
    let head = ok(&work, &["rev-parse", "HEAD"]);
    assert!(
        remote_tip(&work, "refs/heads/feature/x").starts_with(&head),
        "the pinned-lease push landed the replayed branch"
    );
}

#[test]
fn doctor_conflict_recipe_repairs_the_stacked_base_and_leaves_parent_untouched() {
    let tools = Tools::new();
    tools.pr_base("feature/issue-10");
    let (_tmp, _origin, work, claim) = merge_only_fixture(&tools);
    let common = ok(&work, &["merge-base", "HEAD", "origin/main"]);
    ok(&work, &["checkout", "-qb", "feature/issue-10", &common]);
    std::fs::write(work.join("f.txt"), "parent's version\n").expect("parent edit");
    ok(&work, &["add", "f.txt"]);
    ok(&work, &["commit", "-qm", "parent edit"]);
    ok(&work, &["push", "-q", "origin", "feature/issue-10"]);
    let parent = ok(&work, &["rev-parse", "HEAD"]);
    ok(&work, &["checkout", "-q", "feature/x"]);

    let conflict_recipe = prompt_block("### PR Has Merge Conflicts");
    let (repair_and_push, _) = conflict_recipe
        .split_once("\nloom-daemon forge wait-checks")
        .expect("the recipe asks for forge CI after pushing");
    let script = format!("set -e\nN=1\nCLAIM_HEAD_SHA={claim}\n{repair_and_push}");
    let first = bash(&tools, &work, &script);
    assert!(!first.status.success(), "the parent conflicts with the follower");
    assert_eq!(ok(&work, &["rev-parse", "MERGE_HEAD"]), parent);
    assert!(ok(&work, &["ls-remote", "origin", "refs/heads/feature/x"]).starts_with(&claim));

    std::fs::write(work.join("f.txt"), "resolved\n").expect("resolve");
    ok(&work, &["add", "f.txt"]);
    ok(&work, &["commit", "-q", "--no-edit"]);
    let second = bash(&tools, &work, &script);
    assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stderr));
    let repaired = ok(&work, &["rev-parse", "HEAD"]);
    assert!(git(&work, &["merge-base", "--is-ancestor", &parent, &repaired])
        .status
        .success());
    assert!(!git(&work, &["merge-base", "--is-ancestor", "origin/main", &repaired])
        .status
        .success());
    assert!(ok(&work, &["ls-remote", "origin", "refs/heads/feature/x"]).starts_with(&repaired));
    assert!(ok(&work, &["ls-remote", "origin", "refs/heads/feature/issue-10"]).starts_with(&parent));
}

/// Run the shipped push blocks with origin still pointing at the base. Both repositories
/// have the same branch at the same commit, so even a push to the wrong one would succeed.
///
/// Two fork checkout shapes: a named `fork` remote with tracking, and the one
/// `gh pr checkout` leaves for a fork (branch remote and pushRemote set to the
/// fork's URL, no remote-tracking ref, no `origin/feature/x`). In the second
/// shape the discard guard has no `@{push}` and no `origin/<branch>` to fall
/// back on, so it answers only because the push block names the head it
/// replaces with `--old`.
#[test]
fn doctor_repairs_only_the_fork_head_and_stops_if_its_repository_is_unavailable() {
    for (heading, mode, url_valued) in [
        ("### Pin the lease", "merge", false),
        ("### PR Has Merge Conflicts", "rebase", false),
        ("### Pin the lease", "merge", true),
        ("### PR Has Merge Conflicts", "rebase", true),
    ] {
        let tools = Tools::new();
        let (tmp, origin, work, claim) = merge_only_fixture(&tools);
        advance_main_without_conflict(&tmp);
        let fork = tmp.path().join("fork.git");
        ok(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--bare",
                origin.to_str().unwrap(),
                fork.to_str().unwrap(),
            ],
        );
        let fork_url = fork.to_str().unwrap();
        if url_valued {
            for (key, value) in [
                ("branch.feature/x.remote", fork_url),
                ("branch.feature/x.pushRemote", fork_url),
                ("branch.feature/x.merge", "refs/heads/feature/x"),
            ] {
                ok(&work, &["config", key, value]);
            }
            ok(&work, &["update-ref", "-d", "refs/remotes/origin/feature/x"]);
            for probe in ["@{push}", "refs/remotes/origin/feature/x"] {
                assert!(
                    !git(&work, &["rev-parse", "--verify", "-q", probe])
                        .status
                        .success(),
                    "the fork shape leaves the guard no {probe} to fall back on"
                );
            }
        } else {
            ok(&work, &["remote", "add", "fork", fork_url]);
            ok(&work, &["fetch", "-q", "fork"]);
            ok(&work, &["branch", "--set-upstream-to=fork/feature/x"]);
        }
        ok(&work, &["commit", "-q", "--allow-empty", "-m", "repair"]);

        let block = prompt_block(heading);
        let push = block
            .split("\nloom-daemon forge wait-checks")
            .next()
            .unwrap();
        let script = format!(
            "set -e\nN=1\nCLAIM_HEAD_SHA={claim}\n{}\n{push}",
            prompt_block("### Verify the pin")
        );
        let repair = ok(&work, &["rev-parse", "HEAD"]);
        let hook = fork.join("hooks/pre-receive");
        for (identity, writable) in [
            ("fixture.test/unknown/repo", true),
            ("fixture.test/fork/repo", false),
            ("fixture.test/fork/repo", true),
        ] {
            // Each attempt starts from the same verified checkout, even in rebase mode.
            ok(&work, &["reset", "--hard", &repair]);
            write_executable(
                &hook,
                if writable {
                    "#!/bin/sh\nexit 0\n"
                } else {
                    "#!/bin/sh\nexit 1\n"
                },
            );
            let should_push = identity == "fixture.test/fork/repo" && writable;
            let out = bash_in(
                &tools,
                &work,
                &script,
                &[
                    ("LOOM_BRANCH_UPDATE_STRATEGY", mode),
                    ("FIXTURE_PR_REMOTE", fork_url),
                    ("FIXTURE_FORK_URL", fork_url),
                    ("FIXTURE_PR_REPO", identity),
                ],
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                out.status.success(),
                should_push,
                "{mode} url_valued={url_valued} {identity}: {stderr}"
            );
            if should_push {
                assert!(
                    !stderr.contains("rebase-guard gave no answer"),
                    "{mode} url_valued={url_valued}: the guard must answer for a fork: {stderr}"
                );
            }
            let expected = if should_push {
                ok(&work, &["rev-parse", "HEAD"])
            } else {
                claim.clone()
            };
            assert_eq!(ok(&fork, &["rev-parse", "refs/heads/feature/x"]), expected);
            assert_eq!(ok(&origin, &["rev-parse", "refs/heads/feature/x"]), claim);
            if should_push {
                assert_ne!(expected, claim);
            }
        }
    }
}

#[test]
fn doctor_update_recipes_stop_before_merging_when_pr_snapshot_is_unreadable() {
    let tools = Tools::new();
    tools.pr_base("");
    let (_tmp, _origin, work, claim) = merge_only_fixture(&tools);
    for script in [
        doctor_push_script(":"),
        format!(
            "set -e\nN=1\nCLAIM_HEAD_SHA={claim}\n{}",
            prompt_block("### PR Has Merge Conflicts")
        ),
    ] {
        let result = bash(&tools, &work, &script);
        assert!(!result.status.success(), "an unreadable snapshot cannot update the branch");
        assert_eq!(ok(&work, &["rev-parse", "HEAD"]), claim);
        assert!(ok(&work, &["status", "--porcelain"]).is_empty());
        assert!(ok(&work, &["ls-remote", "origin", "refs/heads/feature/x"]).starts_with(&claim));
    }
}

#[test]
fn a_sibling_push_after_claim_is_detected_and_survives() {
    let tools = Tools::new();
    let (tmp, origin, work, _their_merge) = merge_only_fixture(&tools);
    // Make main non-conflicting for this case: the block's merge succeeds.
    let agent = tmp.path().join("agent");
    ok(&agent, &["checkout", "-q", "main"]);
    ok(&agent, &["revert", "--no-edit", "HEAD"]);
    ok(&agent, &["push", "-q", "origin", "main"]);
    // A sibling pushes to the PR after the Doctor's claim.
    let sib = tmp.path().join("sibling");
    ok(
        tmp.path(),
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            sib.to_str().unwrap(),
        ],
    );
    ok(&sib, &["checkout", "-q", "feature/x"]);
    std::fs::write(sib.join("s.txt"), "sibling\n").expect("write");
    ok(&sib, &["add", "s.txt"]);
    ok(&sib, &["commit", "-q", "-m", "sibling"]);
    let sibling = ok(&sib, &["rev-parse", "HEAD"]);

    let fix = format!(
        "echo fix > g.txt && git add g.txt && git commit -q -m 'doctor: fix' && \
         git -C '{}' push -q origin feature/x",
        sib.display()
    );
    let out = bash(&tools, &work, &doctor_push_script(&fix));
    assert!(!out.status.success(), "a moved claim head refuses the update");
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("PR identity, head or base unavailable or changed"));
    let live = ok(&work, &["ls-remote", "origin", "refs/heads/feature/x"]);
    assert!(live.starts_with(&sibling), "the sibling's commit survives: {live}");
}

/// main moves without a push to the PR, with a change that does not conflict,
/// so the block's merge succeeds; the live tip is then the revert commit.
fn advance_main_without_conflict(tmp: &tempfile::TempDir) {
    let agent = tmp.path().join("agent");
    ok(&agent, &["checkout", "-q", "main"]);
    ok(&agent, &["revert", "--no-edit", "HEAD"]);
    ok(&agent, &["push", "-q", "origin", "main"]);
}

/// GitHub leaves `baseRefOid` at the commit the PR last synchronized with, so
/// on a mergeable PR it lags the live base tip (#15878). The Doctor's update
/// must verify the fetched tip by ancestry and merge that tip: neither refuse
/// the PR nor merge the stale recorded base.
#[test]
fn doctor_update_merges_the_live_base_tip_when_the_recorded_base_lags() {
    let tools = Tools::new();
    let (tmp, _origin, work, _their_merge) = merge_only_fixture(&tools);
    let recorded = ok(&work, &["merge-base", "HEAD", "origin/main"]);
    advance_main_without_conflict(&tmp);
    let live = ok(&work, &["ls-remote", "origin", "refs/heads/main"]);
    let tip = live.split('\t').next().unwrap().to_string();
    assert_ne!(recorded, tip, "the recorded base lags the live tip");
    tools.pr_base_sha(Some(&recorded));

    let fix = "echo fix > g.txt && git add g.txt && git commit -q -m 'doctor: fix'";
    let out = bash(&tools, &work, &doctor_push_script(fix));
    assert!(
        out.status.success(),
        "a lagging baseRefOid must not refuse a mergeable PR: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        ok(&work, &["rev-parse", "HEAD^2"]),
        tip,
        "the merge took the live base tip, not the recorded base"
    );
    let head = ok(&work, &["rev-parse", "HEAD"]);
    assert!(ok(&work, &["ls-remote", "origin", "refs/heads/feature/x"]).starts_with(&head));
}

/// A recorded base that is not an ancestor of the fetched tip — a force-pushed
/// base, or a commit the checkout never fetched — still stops the update with
/// the existing message, before any merge or push (#15878 keeps this fail
/// closed).
#[test]
fn doctor_update_stops_when_the_recorded_base_is_not_an_ancestor_of_the_tip() {
    let tools = Tools::new();
    let (tmp, _origin, work, claim) = merge_only_fixture(&tools);
    advance_main_without_conflict(&tmp);
    // A commit the checkout has, but on a side line of the base.
    ok(&work, &["checkout", "-q", "-b", "side"]);
    std::fs::write(work.join("side.txt"), "side\n").expect("write");
    ok(&work, &["add", "side.txt"]);
    ok(&work, &["commit", "-q", "-m", "side"]);
    let side = ok(&work, &["rev-parse", "HEAD"]);
    ok(&work, &["checkout", "-q", "feature/x"]);

    for recorded in [side.as_str(), "0123456789012345678901234567890123456789"] {
        tools.pr_base_sha(Some(recorded));
        let out = bash(&tools, &work, &doctor_push_script(":"));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{recorded} must stop the update");
        assert!(
            err.contains("PR base moved during fetch. Stop and recheck."),
            "{recorded}: {err}"
        );
        assert_eq!(ok(&work, &["rev-parse", "HEAD"]), claim);
        assert!(ok(&work, &["status", "--porcelain"]).is_empty());
        assert!(ok(&work, &["ls-remote", "origin", "refs/heads/feature/x"]).starts_with(&claim));
    }
}

// ---------------------------------------------------------------------------
// branch-update apply — the real verb, against a fixture origin.
// ---------------------------------------------------------------------------

/// One `branch-update apply` run: its exit code and what it printed.
struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Run the real `loom-daemon branch-update apply` with `repo` as its cwd.
fn apply(tools: &Tools, repo: &Path, args: &[&str]) -> Ran {
    let mut cmd = Command::new(BIN);
    cmd.args(["branch-update", "apply"])
        .args(args)
        .current_dir(repo);
    tools.apply(&mut cmd);
    cmd.env("PR_REPO", "fixture.test/base/repo")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t");
    let out = cmd.output().expect("runs");
    Ran {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn remote_tip(work: &Path, r#ref: &str) -> String {
    ok(work, &["ls-remote", "origin", r#ref])
        .split('\t')
        .next()
        .unwrap()
        .to_string()
}

/// The merge-commit-only fixture after `main` moved past the PR's recorded
/// base without conflicting. Returns (tmp, the Doctor's checkout, the recorded
/// base — it lags the live tip, as `baseRefOid` does on a mergeable PR — and
/// that live tip).
fn lagging_base_fixture(tools: &Tools) -> (tempfile::TempDir, PathBuf, String, String) {
    let (tmp, _origin, work, _their_merge) = merge_only_fixture(tools);
    let recorded = ok(&work, &["merge-base", "HEAD", "origin/main"]);
    advance_main_without_conflict(&tmp);
    let tip = remote_tip(&work, "refs/heads/main");
    assert_ne!(recorded, tip, "the recorded base lags the live tip");
    (tmp, work, recorded, tip)
}

const UPDATE_BEFORE_PUSH: &str = "Merge origin/main into feature/x (Doctor: update before push)";

fn merge_args(recorded: &str) -> Vec<String> {
    vec![
        "--base".into(),
        "main".into(),
        "--base-sha".into(),
        recorded.into(),
        "--mode".into(),
        "merge".into(),
        "--message".into(),
        UPDATE_BEFORE_PUSH.into(),
    ]
}

fn as_strs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

#[test]
fn apply_merges_the_live_tip_hands_it_back_and_then_leaves_the_branch_alone() {
    let tools = Tools::new();
    let (_tmp, work, recorded, tip) = lagging_base_fixture(&tools);
    let claim = ok(&work, &["rev-parse", "HEAD"]);

    let ran = apply(&tools, &work, &as_strs(&merge_args(&recorded)));
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(ran.stdout, format!("{tip}\n"), "stdout is the tip, and only the tip");
    // git's own fetch and merge output is relayed, then the verb's report.
    assert!(
        ran.stderr
            .contains("branch-update: refs/heads/main fetched at ")
            && ran
                .stderr
                .contains(&format!("recorded base {recorded} is an ancestor"))
            && ran
                .stderr
                .contains(&format!("branch-update: BASE_TIP={tip}")),
        "{}",
        ran.stderr
    );
    assert_eq!(ok(&work, &["rev-parse", "HEAD^2"]), tip, "the live tip, not the recorded base");
    assert_eq!(ok(&work, &["rev-parse", "HEAD^1"]), claim, "the PR's own history is kept");
    assert_eq!(ok(&work, &["log", "-1", "--format=%s"]), UPDATE_BEFORE_PUSH);
    assert_eq!(ok(&work, &["branch", "--show-current"]), "feature/x");
    assert_eq!(ok(&work, &["status", "--porcelain"]), "", "nothing left to conclude");

    // The block re-runs from its top on a resume: a current branch is a no-op.
    let head = ok(&work, &["rev-parse", "HEAD"]);
    let again = apply(&tools, &work, &as_strs(&merge_args(&recorded)));
    assert_eq!(again.code, 0, "{}", again.stderr);
    assert_eq!(again.stdout, format!("{tip}\n"), "the tip is still printed for the lines after");
    assert!(again.stderr.contains("already contains it"), "{}", again.stderr);
    assert_eq!(ok(&work, &["rev-parse", "HEAD"]), head, "no second merge commit");
}

#[test]
fn apply_rebases_the_branch_onto_the_live_tip_in_rebase_mode() {
    let tools = Tools::new();
    let (_tmp, work, recorded, tip) = lagging_base_fixture(&tools);

    let ran = apply(
        &tools,
        &work,
        &[
            "--base",
            "main",
            "--base-sha",
            &recorded,
            "--mode",
            "rebase",
        ],
    );
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(ran.stdout, format!("{tip}\n"));
    assert!(
        git(&work, &["merge-base", "--is-ancestor", &tip, "HEAD"])
            .status
            .success(),
        "the branch now contains the tip"
    );
    assert_eq!(
        ok(&work, &["rev-list", "--parents", "-n", "1", "HEAD"])
            .split_whitespace()
            .count(),
        2,
        "rebase mode creates no merge commit"
    );
    assert_eq!(ok(&work, &["rev-parse", "HEAD~1"]), tip, "the PR's commit sits on the tip");
    assert_eq!(std::fs::read_to_string(work.join("f.txt")).expect("read"), "the PR's version\n");
}

/// The guard, fail closed: a recorded base the fetched tip does not descend
/// from — a commit on a side line, or one the checkout does not hold at all —
/// is refused with nothing touched (#15878, #15885).
#[test]
fn apply_refuses_a_diverged_or_unknown_recorded_base_before_touching_anything() {
    let tools = Tools::new();
    let (_tmp, work, recorded, _tip) = lagging_base_fixture(&tools);
    let claim = ok(&work, &["rev-parse", "HEAD"]);
    ok(&work, &["checkout", "-q", "-b", "side", &recorded]);
    std::fs::write(work.join("side.txt"), "side\n").expect("write");
    ok(&work, &["add", "side.txt"]);
    ok(&work, &["commit", "-q", "-m", "side"]);
    let side = ok(&work, &["rev-parse", "HEAD"]);
    ok(&work, &["checkout", "-q", "feature/x"]);

    for not_an_ancestor in [side.as_str(), "0123456789012345678901234567890123456789"] {
        let args = merge_args(not_an_ancestor);
        let ran = apply(&tools, &work, &as_strs(&args));
        assert_eq!(ran.code, 3, "{not_an_ancestor}: {}", ran.stderr);
        assert_eq!(ran.stdout, "", "{not_an_ancestor}: a refusal prints no tip");
        assert!(
            ran.stderr
                .contains("PR base moved during fetch. Stop and recheck."),
            "{not_an_ancestor}: {}",
            ran.stderr
        );
        assert_eq!(ok(&work, &["rev-parse", "HEAD"]), claim, "{not_an_ancestor}: HEAD unchanged");
        assert_eq!(ok(&work, &["status", "--porcelain"]), "", "the tree is untouched");
        assert!(!work.join(".git").join("MERGE_HEAD").exists(), "no merge was started");
        assert!(
            remote_tip(&work, "refs/heads/feature/x").starts_with(&claim),
            "nothing was pushed"
        );
    }
}

/// A force-pushed base that no longer contains the PR's recorded base.
#[test]
fn apply_refuses_a_rewound_base() {
    let tools = Tools::new();
    let (_tmp, origin, work, _their_merge) = merge_only_fixture(&tools);
    let recorded = ok(&work, &["merge-base", "HEAD", "origin/main"]);
    let claim = ok(&work, &["rev-parse", "HEAD"]);
    let root = ok(&work, &["rev-list", "--max-parents=0", "origin/main"]);
    ok(&origin, &["config", "receive.denyNonFastForwards", "false"]);
    ok(
        &work,
        &[
            "push",
            "-q",
            "--force",
            "origin",
            &format!("{root}:refs/heads/main"),
        ],
    );
    assert_eq!(remote_tip(&work, "refs/heads/main"), root, "main was rewound");

    let ran = apply(&tools, &work, &as_strs(&merge_args(&recorded)));
    assert_eq!(ran.code, 3, "{}", ran.stderr);
    assert_eq!(ran.stdout, "");
    assert!(
        ran.stderr
            .contains("PR base moved during fetch. Stop and recheck."),
        "{}",
        ran.stderr
    );
    assert!(
        ran.stderr.contains(&root),
        "the refusal names the tip it fetched: {}",
        ran.stderr
    );
    assert_eq!(ok(&work, &["rev-parse", "HEAD"]), claim);
    assert_eq!(ok(&work, &["status", "--porcelain"]), "");
}

#[test]
fn apply_leaves_a_conflicting_merge_mid_merge_with_the_tip_and_resumes_cleanly() {
    let tools = Tools::new();
    let (_tmp, _origin, work, _their_merge) = merge_only_fixture(&tools);
    let claim = ok(&work, &["rev-parse", "HEAD"]);
    let tip = remote_tip(&work, "refs/heads/main");
    let recorded = ok(&work, &["merge-base", "HEAD", "origin/main"]);

    let ran = apply(&tools, &work, &as_strs(&merge_args(&recorded)));
    assert_eq!(ran.code, 1, "{}", ran.stderr);
    assert_eq!(ran.stdout, format!("{tip}\n"), "a conflict still hands back the tip");
    assert!(
        ran.stderr.contains("mid-merge") && ran.stderr.contains("`git commit --no-edit`"),
        "{}",
        ran.stderr
    );
    assert_eq!(
        ok(&work, &["rev-parse", "MERGE_HEAD"]),
        tip,
        "git's own mid-merge state is kept"
    );
    assert_eq!(ok(&work, &["rev-parse", "HEAD"]), claim, "a conflicted merge moves no ref");
    assert!(std::fs::read_to_string(work.join("f.txt"))
        .expect("read")
        .contains("<<<<<<<"));
    assert!(
        remote_tip(&work, "refs/heads/feature/x").starts_with(&claim),
        "nothing was pushed"
    );

    // The Doctor resolves, concludes the merge, and the block re-runs from its
    // top: the verb finds the branch current and carries on to the push.
    std::fs::write(work.join("f.txt"), "resolved\n").expect("resolve");
    ok(&work, &["add", "f.txt"]);
    ok(&work, &["commit", "-q", "--no-edit"]);
    let again = apply(&tools, &work, &as_strs(&merge_args(&recorded)));
    assert_eq!(again.code, 0, "{}", again.stderr);
    assert_eq!(again.stdout, format!("{tip}\n"));
    assert_eq!(ok(&work, &["rev-parse", "HEAD^2"]), tip);
    assert_eq!(ok(&work, &["log", "-1", "--format=%s"]), UPDATE_BEFORE_PUSH);
}

#[test]
fn apply_leaves_a_conflicting_rebase_mid_rebase_with_the_tip() {
    let tools = Tools::new();
    let (_tmp, _origin, work, _their_merge) = merge_only_fixture(&tools);
    let claim = ok(&work, &["rev-parse", "HEAD"]);
    let tip = remote_tip(&work, "refs/heads/main");
    let recorded = ok(&work, &["merge-base", "HEAD", "origin/main"]);

    let ran = apply(
        &tools,
        &work,
        &[
            "--base",
            "main",
            "--base-sha",
            &recorded,
            "--mode",
            "rebase",
        ],
    );
    assert_eq!(ran.code, 1, "{}", ran.stderr);
    assert_eq!(ran.stdout, format!("{tip}\n"));
    assert!(
        ran.stderr.contains("mid-rebase") && ran.stderr.contains("`git rebase --continue`"),
        "{}",
        ran.stderr
    );
    // The replayed commit adds f.txt onto a tip that already has it: git
    // reports the conflict as both added, and leaves its own state behind.
    assert!(
        ok(&work, &["status", "--porcelain"]).contains("AA f.txt"),
        "git's own mid-rebase state is kept"
    );
    let state = ok(&work, &["rev-parse", "--git-path", "rebase-merge"]);
    let state = Path::new(&state);
    assert!(
        if state.is_absolute() {
            state.exists()
        } else {
            work.join(state).exists()
        },
        "a rebase is in progress"
    );
    assert!(
        remote_tip(&work, "refs/heads/feature/x").starts_with(&claim),
        "nothing was pushed"
    );
    // A block re-run while the rebase still stands is told to continue it.
    let stale = apply(
        &tools,
        &work,
        &[
            "--base",
            "main",
            "--base-sha",
            &recorded,
            "--mode",
            "rebase",
        ],
    );
    assert_eq!(stale.code, 1, "{}", stale.stderr);
    assert_eq!(stale.stdout, format!("{tip}\n"));
    assert!(stale.stderr.contains("`git rebase --continue`"), "{}", stale.stderr);

    // The Doctor resolves and continues the rebase; the block re-runs from its
    // top and the verb finds the branch current.
    std::fs::write(work.join("f.txt"), "resolved\n").expect("resolve");
    ok(&work, &["add", "f.txt"]);
    let mut continued = Command::new("git");
    continued
        .arg("-C")
        .arg(&work)
        .args(["rebase", "--continue"])
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .env("GIT_EDITOR", "true");
    let continued = continued.output().expect("git runs");
    assert!(continued.status.success(), "{}", String::from_utf8_lossy(&continued.stderr));
    let again = apply(
        &tools,
        &work,
        &[
            "--base",
            "main",
            "--base-sha",
            &recorded,
            "--mode",
            "rebase",
        ],
    );
    assert_eq!(again.code, 0, "{}", again.stderr);
    assert_eq!(again.stdout, format!("{tip}\n"));
    assert_eq!(
        ok(&work, &["rev-parse", "HEAD~1"]),
        tip,
        "the PR's commit replayed onto the tip"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("f.txt")).expect("read"),
        "resolved\n",
        "the resolution survived"
    );
}

#[test]
fn apply_fails_closed_on_a_bad_base_a_bad_sha_or_a_failed_fetch() {
    let tools = Tools::new();
    let (_tmp, work, recorded, _tip) = lagging_base_fixture(&tools);
    let claim = ok(&work, &["rev-parse", "HEAD"]);

    let bad_name =
        apply(&tools, &work, &["--base", "a:b", "--base-sha", &recorded, "--mode", "merge"]);
    assert_eq!(bad_name.code, 4, "{}", bad_name.stderr);
    assert!(bad_name.stderr.contains("not a valid branch name"), "{}", bad_name.stderr);
    let empty_sha = apply(&tools, &work, &["--base", "main", "--base-sha", "", "--mode", "merge"]);
    assert_eq!(empty_sha.code, 4, "{}", empty_sha.stderr);
    assert!(empty_sha.stderr.contains("not a full object id"), "{}", empty_sha.stderr);
    let short_sha = apply(
        &tools,
        &work,
        &[
            "--base",
            "main",
            "--base-sha",
            &recorded[..12],
            "--mode",
            "merge",
        ],
    );
    assert_eq!(short_sha.code, 4, "{}", short_sha.stderr);
    assert!(short_sha.stderr.contains("not a full object id"), "{}", short_sha.stderr);
    let no_such_branch = apply(
        &tools,
        &work,
        &[
            "--base",
            "no-such-branch",
            "--base-sha",
            &recorded,
            "--mode",
            "merge",
        ],
    );
    assert_eq!(no_such_branch.code, 4, "{}", no_such_branch.stderr);
    assert!(no_such_branch.stderr.contains("did not succeed"), "{}", no_such_branch.stderr);

    for ran in [bad_name, empty_sha, short_sha, no_such_branch] {
        assert_eq!(ran.stdout, "", "a failure prints no tip");
        assert_eq!(ok(&work, &["rev-parse", "HEAD"]), claim, "HEAD unchanged");
        assert_eq!(ok(&work, &["status", "--porcelain"]), "", "the tree is untouched");
        assert!(!work.join(".git").join("MERGE_HEAD").exists());
    }
    assert!(remote_tip(&work, "refs/heads/feature/x").starts_with(&claim));
}

#[test]
fn apply_updates_the_checkout_that_repo_dir_names() {
    let tools = Tools::new();
    let (_tmp, work, recorded, tip) = lagging_base_fixture(&tools);
    let elsewhere = tempfile::tempdir().expect("tempdir");
    let args = merge_args(&recorded);
    let mut args = as_strs(&args);
    args.splice(0..0, ["--repo-dir", work.to_str().unwrap()]);

    let ran = apply(&tools, elsewhere.path(), &args);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(ran.stdout, format!("{tip}\n"));
    assert_eq!(ok(&work, &["rev-parse", "HEAD^2"]), tip);
}

// ---------------------------------------------------------------------------
// Prompt scan
// ---------------------------------------------------------------------------

/// Every role prompt: inside fenced blocks, rebasing onto origin or a pinned
/// PR base — directly, or through `branch-update apply --mode rebase` — must
/// be guarded by the strategy answer in that block, and no push may be a bare
/// `--force-with-lease` or a `--force`/`-f` (#10771, #10069). Rebase mode keeps
/// working; an unconditional rebase cannot return.
#[test]
fn role_prompts_never_rebase_or_force_unconditionally() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../defaults/.claude/commands/loom");
    let mut problems = Vec::new();
    let mut guarded = 0;
    for entry in std::fs::read_dir(&dir).expect("prompts") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read");
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        for block in text.split("```").skip(1).step_by(2) {
            for line in block.lines() {
                let code = line.trim_start().trim_start_matches('>').trim_start();
                if code.starts_with('#') {
                    continue;
                }
                // `branch-update apply` may rebase: the verb's mode line is a
                // rebase site even though no `git rebase` is spelled on it.
                let rebase = code.contains("git rebase origin/")
                    || code.contains("git rebase \"$BASE_TIP\"")
                    || code.contains("--mode rebase")
                    || code.contains("branch-update apply");
                if rebase {
                    if code.contains("\"$BRANCH_UPDATE\" = rebase")
                        && block.contains("branch-update strategy")
                    {
                        guarded += 1;
                    } else {
                        problems.push(format!("{name}: unguarded rebase: {line}"));
                    }
                }
                if code.contains("git push") {
                    let bare_lease = code.split_whitespace().any(|w| w == "--force-with-lease");
                    let force = code.split_whitespace().any(|w| w == "--force" || w == "-f");
                    if bare_lease || force {
                        problems.push(format!("{name}: unpinned force push: {line}"));
                    }
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    assert!(guarded >= 5, "expected the Doctor/Judge/Builder update sites, found {guarded}");
}

// Fail this test binary on any spawn of the real `gh` (#10225, extends #10138).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;
