//! The revert itself: what it undoes, how it is named, and the git that
//! builds it (#16710).
//!
//! # What a revert is here
//!
//! The reverse of **the PR's own contribution to the landed tree**, applied
//! on top of the current default branch — never a reset, never a
//! `git revert -m 1` of the landed commit. Two reasons:
//!
//! - *Later unrelated commits are preserved.* The revert is a new commit on
//!   the branch tip, so everything merged since stays exactly as it was.
//! - *Only this PR is undone.* A landed commit is not always one PR's
//!   change: a merge-queue group commit carries every PR in its group, and
//!   `git revert -m 1` would take the whole group off.
//!
//! The contribution is what the PR changed **on the destination as it stood
//! when it landed**: the three-way merge of the PR head into the landed
//! commit's first parent (merge base: the fork point of the two), diffed
//! against that parent. Content the destination already had — a file both
//! sides added identically — is not part of it, so the revert never deletes
//! it; nor is anything another member of the same group brought. The fork
//! point is the merge base of the PR head and the first parent, so a PR that
//! had merged the default branch into itself still reverts only what it
//! added after that. A PR whose contribution cannot be separated cleanly
//! from the destination is [`ConstructError::ContributionUnclear`].
//!
//! # Fail direction
//!
//! A later commit that touched the same lines makes the reverse patch
//! conflict; that is a [`ConstructError::Conflict`] and nothing is published
//! — the watch surfaces it rather than guessing a resolution. A diff that is
//! no longer on the branch (someone already undid it) is
//! [`ConstructError::NothingToRevert`]. Every scratch worktree is removed on
//! every path out of [`construct`].

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::cmd_out::{run_command, CmdOutcome};

/// The branch namespace for revert branches (Loom-managed, like
/// `loom/consolidated`).
pub const BRANCH_NAMESPACE: &str = "loom/revert";

/// The opening text of the trusted marker a revert PR's body and commit
/// message carry ([`marker`] renders the whole comment).
pub const MARKER_OPEN: &str = "<!-- loom:main-ci-revert ";

/// Network steps (`fetch`).
const NET_TIMEOUT: Duration = Duration::from_secs(600);
/// Local steps (`rev-parse`, `worktree`, `apply`, `commit`).
const LOCAL_TIMEOUT: Duration = Duration::from_secs(300);

/// Whether `s` is a full lowercase commit SHA, as GitHub reports one.
#[must_use]
pub fn is_sha40(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The revert branch for a landed commit: a pure function of public data, so
/// two attempts at the same revert converge on one branch.
#[must_use]
pub fn branch_name(pr: u64, landed: &str) -> String {
    format!("{BRANCH_NAMESPACE}/pr-{pr}-{}", landed.get(..12).unwrap_or(landed))
}

/// The scratch worktree a revert is built in, under the workspace root.
#[must_use]
pub fn scratch_path(root: &Path, pr: u64) -> PathBuf {
    root.join(format!(".loom/worktrees/revert-pr-{pr}"))
}

/// The machine marker tying a revert to the merge it undoes.
#[must_use]
pub fn marker(pr: u64, landed: &str, head: &str) -> String {
    format!("{MARKER_OPEN}pr={pr} landed={landed} head={head} -->")
}

/// Whether `body` carries the marker of exactly this revert. An existing PR
/// is adopted only when it does: a same-named branch needs write access to
/// push, but the PR on it may be anyone's.
#[must_use]
pub fn carries_marker(body: &str, pr: u64, landed: &str, head: &str) -> bool {
    body.contains(&marker(pr, landed, head))
}

/// What one revert undoes.
#[derive(Debug, Clone, Copy)]
pub struct Plan<'a> {
    /// The default branch, whose current tip the revert is built on.
    pub base: &'a str,
    /// The commit the PR landed as.
    pub landed: &'a str,
    /// The PR whose merge is being reverted.
    pub pr: u64,
    /// The PR's admitted head — whose diff is undone.
    pub head: &'a str,
    /// The revert branch ([`branch_name`]).
    pub branch: &'a str,
}

/// The revert commit's message. It names the merge it undoes and carries the
/// marker; it deliberately closes nothing (no closing keyword precedes a
/// reference), so merging the revert cannot close the original PR's issue.
#[must_use]
pub fn commit_message(plan: &Plan<'_>, failed: &[String]) -> String {
    format!(
        "Revert PR #{pr}: required main CI failed\n\n\
         Undoes PR #{pr}'s own changes, which landed as {landed}: {failed} failed on that \
         commit. Later commits on {base} are preserved.\n\n\
         {marker}\n\
         Automated by the loom-daemon main-CI watch (#16710).",
        pr = plan.pr,
        landed = plan.landed,
        failed = failed.join(", "),
        base = plan.base,
        marker = marker(plan.pr, plan.landed, plan.head),
    )
}

/// The revert PR's title.
#[must_use]
pub fn pr_title(pr: u64) -> String {
    format!("Revert PR #{pr}: required main CI failed")
}

/// The revert PR's body: the marker first (machine state), then what a
/// reader needs to know. Like the commit message it closes nothing.
#[must_use]
pub fn pr_body(plan: &Plan<'_>, failed: &[String]) -> String {
    format!(
        "{marker}\n\n\
         **Automatic revert of PR #{pr}**, merged through Loom's protected-merge path.\n\n\
         PR #{pr} landed on `{base}` as `{landed}` (its admitted head was `{head}`), and the \
         required main-branch check(s) {failed} concluded failing on that commit. This PR undoes \
         PR #{pr}'s own changes on top of the current `{base}`; every later commit is preserved.\n\n\
         If this revert conflicts with later work, or its own required checks fail, Loom leaves \
         it for a human and says so on PR #{pr}.\n\n\
         *Automated by the loom-daemon main-CI watch (#16710).*",
        marker = marker(plan.pr, plan.landed, plan.head),
        pr = plan.pr,
        base = plan.base,
        landed = plan.landed,
        head = plan.head,
        failed = failed.join(", "),
    )
}

/// An owned copy of a [`Plan`], so a scripted forge can record what it was
/// asked to build and a test can compare it.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedPlan {
    pub base: String,
    pub landed: String,
    pub pr: u64,
    pub head: String,
    pub branch: String,
}

#[cfg(test)]
impl OwnedPlan {
    #[must_use]
    pub fn from(plan: &Plan<'_>) -> Self {
        Self::of(plan.base, plan.landed, plan.pr, plan.head, plan.branch)
    }

    #[must_use]
    pub fn of(base: &str, landed: &str, pr: u64, head: &str, branch: &str) -> Self {
        Self {
            base: base.to_string(),
            landed: landed.to_string(),
            pr,
            head: head.to_string(),
            branch: branch.to_string(),
        }
    }
}

/// Why a revert could not be built. Nothing is published in any case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConstructError {
    /// The reverse of the PR's diff does not apply on the current branch:
    /// these paths conflict with later changes.
    Conflict(Vec<String>),
    /// The PR's diff is no longer on the branch: there is nothing to undo.
    NothingToRevert,
    /// The landed commit is not on the default branch (it is not an ancestor
    /// of the branch tip), so the watch is not about this branch's state.
    NotOnBase,
    /// The PR's change does not separate cleanly from the destination it
    /// landed on: these paths differ on both sides of the fork point, so
    /// what the PR contributed is not established.
    ContributionUnclear(Vec<String>),
    /// A git step failed (a fetch, the scratch worktree, a missing commit
    /// identity). Worth retrying; the caller bounds the retries.
    Failed(String),
}

impl std::fmt::Display for ConstructError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConstructError::Conflict(paths) => {
                write!(f, "the reverse of the PR's diff conflicts with later changes in: ")?;
                let names: Vec<String> = paths.iter().map(|p| format!("`{p}`")).collect();
                write!(f, "{}", names.join(", "))
            }
            ConstructError::NothingToRevert => {
                write!(f, "the PR's diff is no longer on the branch; there is nothing to undo")
            }
            ConstructError::NotOnBase => {
                write!(f, "the landed commit is not on the default branch")
            }
            ConstructError::ContributionUnclear(paths) => {
                write!(
                    f,
                    "the PR's contribution cannot be separated from the destination it landed on \
                     in: "
                )?;
                let names: Vec<String> = paths.iter().map(|p| format!("`{p}`")).collect();
                write!(f, "{}", names.join(", "))
            }
            ConstructError::Failed(why) => write!(f, "{why}"),
        }
    }
}

/// Build the revert of `plan` in a scratch worktree on the current
/// `origin/<base>` and return the new commit's SHA. Nothing is published:
/// pushing is the caller's ([`super::tick`]).
///
/// # Errors
///
/// [`ConstructError::NotOnBase`] when the landed commit is not on the
/// branch; [`ConstructError::Conflict`] when the reverse patch does not
/// apply; [`ConstructError::NothingToRevert`] when nothing remains to undo;
/// [`ConstructError::Failed`] for any git step that did not answer.
pub fn construct(
    git_bin: &str,
    repo: &Path,
    scratch: impl AsRef<Path>,
    plan: &Plan<'_>,
    message: &str,
) -> Result<String, ConstructError> {
    let Plan {
        base,
        landed,
        pr,
        head,
        branch: _,
    } = *plan;
    if !is_sha40(landed) || !is_sha40(head) {
        return Err(ConstructError::Failed(
            "the landed commit and the PR head must be full commit SHAs".to_string(),
        ));
    }
    // The branch tip the revert is built on.
    let fetch = git(git_bin, repo, &["fetch", "--quiet", "origin", "--", base], NET_TIMEOUT);
    if !fetch.succeeded() {
        return Err(ConstructError::Failed(format!(
            "could not fetch `origin/{base}`: {}",
            fetch.failure_reason("git fetch")
        )));
    }
    let tip = rev_parse(git_bin, repo, &format!("origin/{base}"))?;
    match is_ancestor(git_bin, repo, landed, &tip)? {
        true => {}
        false => return Err(ConstructError::NotOnBase),
    }
    // The PR head: on the remote as `refs/pull/<N>/head`, which outlives the
    // branch's deletion after the merge.
    if !has_commit(git_bin, repo, head) {
        let pr_ref = format!("refs/pull/{pr}/head");
        let _ = git(git_bin, repo, &["fetch", "--quiet", "origin", "--", &pr_ref], NET_TIMEOUT);
        if !has_commit(git_bin, repo, head) {
            return Err(ConstructError::Failed(format!(
                "the PR head {head} is not readable in this checkout"
            )));
        }
    }
    let parent = rev_parse(git_bin, repo, &format!("{landed}^1"))?;
    let fork = merge_base(git_bin, repo, head, &parent)?;
    let contributed = contributed_tree(git_bin, repo, &fork, &parent, head)?;
    let patch = git(git_bin, repo, &["diff", "--binary", &parent, &contributed], LOCAL_TIMEOUT);
    let patch = match &patch {
        CmdOutcome::Ran(o) if o.status.success() => o.stdout.clone(),
        other => return Err(ConstructError::Failed(other.failure_reason("git diff"))),
    };
    if patch.iter().all(u8::is_ascii_whitespace) {
        return Err(ConstructError::NothingToRevert);
    }
    let patch_file = tempfile::Builder::new()
        .prefix("loom-revert-")
        .suffix(".patch")
        .tempfile()
        .map_err(|e| ConstructError::Failed(format!("could not stage the reverse patch: {e}")))?;
    std::fs::write(patch_file.path(), &patch)
        .map_err(|e| ConstructError::Failed(format!("could not stage the reverse patch: {e}")))?;
    let message_file = tempfile::Builder::new()
        .prefix("loom-revert-")
        .suffix(".txt")
        .tempfile()
        .map_err(|e| ConstructError::Failed(format!("could not stage the commit message: {e}")))?;
    std::fs::write(message_file.path(), message)
        .map_err(|e| ConstructError::Failed(format!("could not stage the commit message: {e}")))?;

    let wt = Scratch::create(git_bin, repo, scratch.as_ref(), &tip)?;
    let patch_path = patch_file.path().to_str().unwrap_or_default();
    // Does the reverse apply as-is? `--check` touches nothing. If it does
    // not and the PR's diff applies FORWARD on the branch, the diff is no
    // longer there to undo — someone already took it off.
    let check =
        git(git_bin, &wt.path, &["apply", "--reverse", "--check", patch_path], LOCAL_TIMEOUT);
    if !check.succeeded()
        && git(git_bin, &wt.path, &["apply", "--check", patch_path], LOCAL_TIMEOUT).succeeded()
    {
        return Err(ConstructError::NothingToRevert);
    }
    // Apply it as a three-way merge. Later work near the same lines fails a
    // plain context check but merges cleanly; that clean result is the
    // revert. Only paths Git actually leaves in conflict are a conflict, and
    // nothing is published then.
    let applied = git(
        git_bin,
        &wt.path,
        &["apply", "--reverse", "--index", "--3way", patch_path],
        LOCAL_TIMEOUT,
    );
    if !applied.succeeded() || !unmerged(git_bin, &wt.path).is_empty() {
        return Err(reverse_failure(git_bin, &wt.path, &applied));
    }
    let committed = git(
        git_bin,
        &wt.path,
        &[
            "commit",
            "-q",
            "-F",
            message_file.path().to_str().unwrap_or_default(),
        ],
        LOCAL_TIMEOUT,
    );
    if !committed.succeeded() {
        let why = committed.failure_reason("git commit");
        return Err(if why.contains("nothing to commit") {
            ConstructError::NothingToRevert
        } else {
            ConstructError::Failed(why)
        });
    }
    let head = rev_parse(git_bin, &wt.path, "HEAD")?;
    drop(wt);
    Ok(head)
}

/// The tree the PR made of the destination it landed on: the three-way merge
/// of `head` into `parent` over `fork`, written as a tree object without
/// touching any worktree or ref. A path changed differently on both sides
/// is [`ConstructError::ContributionUnclear`].
fn contributed_tree(
    git_bin: &str,
    repo: &Path,
    fork: &str,
    parent: &str,
    head: &str,
) -> Result<String, ConstructError> {
    let base = format!("--merge-base={fork}");
    let out = git(
        git_bin,
        repo,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            &base,
            parent,
            head,
        ],
        LOCAL_TIMEOUT,
    );
    let (clean, stdout) = match &out {
        CmdOutcome::Ran(o) if o.status.success() => (true, out.stdout_trimmed()),
        CmdOutcome::Ran(o) if o.status.code() == Some(1) => (false, out.stdout_trimmed()),
        _ => return Err(ConstructError::Failed(out.failure_reason("git merge-tree"))),
    };
    let mut lines = stdout.lines().map(str::trim).filter(|l| !l.is_empty());
    let tree = lines.next().unwrap_or_default().to_string();
    if !is_sha40(&tree) {
        return Err(ConstructError::Failed(format!(
            "git merge-tree did not name a tree (got `{tree}`)"
        )));
    }
    if clean {
        return Ok(tree);
    }
    let mut paths: Vec<String> = lines.map(str::to_string).collect();
    paths.dedup();
    if paths.is_empty() {
        return Err(ConstructError::Failed(
            "git merge-tree reported a conflict without naming a path".to_string(),
        ));
    }
    Err(ConstructError::ContributionUnclear(paths))
}

/// Classify a failed reverse apply: the paths it conflicted on, or — when
/// it named none — why it failed outright.
fn reverse_failure(git_bin: &str, worktree: &Path, attempted: &CmdOutcome) -> ConstructError {
    let mut paths = unmerged(git_bin, worktree);
    if paths.is_empty() {
        paths = patch_failed_paths(&attempted.stderr_trimmed());
    }
    if paths.is_empty() {
        ConstructError::Failed(attempted.failure_reason("git apply --reverse"))
    } else {
        ConstructError::Conflict(paths)
    }
}

/// The paths in `git apply`'s `error: patch failed: <path>:<line>` lines —
/// a direct application that fails leaves no unmerged index entries to read.
fn patch_failed_paths(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .filter_map(|l| l.trim().strip_prefix("error: patch failed: "))
        .filter_map(|rest| rest.rsplit_once(':').map(|(path, _)| path.to_string()))
        .filter(|p| !p.is_empty())
        .collect()
}

fn git(git_bin: &str, dir: &Path, args: &[&str], timeout: Duration) -> CmdOutcome {
    let mut cmd = Command::new(git_bin);
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    run_command(cmd, timeout)
}

fn rev_parse(git_bin: &str, dir: &Path, rev: &str) -> Result<String, ConstructError> {
    let out = git(git_bin, dir, &["rev-parse", "--verify", "--quiet", rev], LOCAL_TIMEOUT);
    let Some(sha) = out.ok_stdout_trimmed() else {
        return Err(ConstructError::Failed(format!(
            "could not resolve `{rev}`: {}",
            out.failure_reason("git rev-parse")
        )));
    };
    if !is_sha40(&sha) {
        return Err(ConstructError::Failed(format!(
            "`{rev}` resolved to `{sha}`, which is not a commit SHA"
        )));
    }
    Ok(sha)
}

fn has_commit(git_bin: &str, repo: &Path, sha: &str) -> bool {
    git(git_bin, repo, &["cat-file", "-e", &format!("{sha}^{{commit}}")], LOCAL_TIMEOUT).succeeded()
}

fn is_ancestor(
    git_bin: &str,
    repo: &Path,
    ancestor: &str,
    descendant: &str,
) -> Result<bool, ConstructError> {
    let out = git(
        git_bin,
        repo,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        LOCAL_TIMEOUT,
    );
    match &out {
        CmdOutcome::Ran(o) if o.status.success() => Ok(true),
        CmdOutcome::Ran(o) if o.status.code() == Some(1) => Ok(false),
        _ => Err(ConstructError::Failed(out.failure_reason("git merge-base --is-ancestor"))),
    }
}

fn merge_base(
    git_bin: &str,
    repo: &Path,
    head: &str,
    parent: &str,
) -> Result<String, ConstructError> {
    let out = git(git_bin, repo, &["merge-base", head, parent], LOCAL_TIMEOUT);
    match &out {
        CmdOutcome::Ran(o) if o.status.success() => {}
        CmdOutcome::Ran(o) if o.status.code() == Some(1) => {
            return Err(ConstructError::Failed(format!(
                "the PR head {head} and the landed commit's first parent share no ancestor"
            )));
        }
        _ => return Err(ConstructError::Failed(out.failure_reason("git merge-base"))),
    }
    let sha = out.stdout_trimmed();
    if !is_sha40(&sha) {
        return Err(ConstructError::Failed(format!(
            "the merge base of the PR head and `{parent}` is not a commit SHA"
        )));
    }
    Ok(sha)
}

/// The paths a failed `git apply` left in conflict, empty when it failed
/// before touching anything.
fn unmerged(git_bin: &str, dir: &Path) -> Vec<String> {
    git(git_bin, dir, &["diff", "--name-only", "--diff-filter=U"], LOCAL_TIMEOUT)
        .stdout_trimmed()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// A detached scratch worktree, removed when dropped — on every path out of
/// [`construct`], success or not.
struct Scratch {
    git_bin: String,
    repo: PathBuf,
    path: PathBuf,
}

impl Scratch {
    fn create(git_bin: &str, repo: &Path, path: &Path, at: &str) -> Result<Self, ConstructError> {
        // A leftover from a crashed run would make `worktree add` refuse.
        Self::remove(git_bin, repo, path);
        let path_str = path
            .to_str()
            .ok_or_else(|| ConstructError::Failed("the scratch path is not UTF-8".to_string()))?;
        let out = git(
            git_bin,
            repo,
            &["worktree", "add", "--detach", "--quiet", path_str, at],
            LOCAL_TIMEOUT,
        );
        if !out.succeeded() {
            return Err(ConstructError::Failed(out.failure_reason("git worktree add")));
        }
        Ok(Self {
            git_bin: git_bin.to_string(),
            repo: repo.to_path_buf(),
            path: path.to_path_buf(),
        })
    }

    fn remove(git_bin: &str, repo: &Path, path: &Path) {
        if let Some(p) = path.to_str() {
            let _ = git(git_bin, repo, &["worktree", "remove", "--force", p], LOCAL_TIMEOUT);
        }
        if path.exists() {
            let _ = std::fs::remove_dir_all(path);
        }
        let _ = git(git_bin, repo, &["worktree", "prune"], LOCAL_TIMEOUT);
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        Self::remove(&self.git_bin, &self.repo, &self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_git_helpers::{commit_file, configure, run};

    /// A bare `origin` with a `main` the PR landed on, and the clone a
    /// daemon pass runs in.
    struct Fixture {
        _tmp: tempfile::TempDir,
        origin: PathBuf,
        repo: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let origin = tmp.path().join("origin.git");
            let repo = tmp.path().join("repo");
            run(
                tmp.path(),
                &[
                    "init",
                    "-q",
                    "--bare",
                    "--initial-branch=main",
                    origin.to_str().unwrap(),
                ],
            );
            std::fs::create_dir_all(&repo).unwrap();
            run(&repo, &["init", "-q", "--initial-branch=main"]);
            configure(&repo);
            commit_file(&repo, "base.txt", "base\n", "base");
            run(&repo, &["remote", "add", "origin", origin.to_str().unwrap()]);
            run(&repo, &["push", "-q", "origin", "main"]);
            Self {
                _tmp: tmp,
                origin,
                repo,
            }
        }

        /// The PR: a branch off `main` adding `file`, pushed as
        /// `refs/pull/<n>/head`. Returns the head SHA.
        fn pr(&self, n: u64, file: &str, body: &str) -> String {
            run(&self.repo, &["checkout", "-q", "-B", "feature", "main"]);
            let sha = commit_file(&self.repo, file, body, &format!("pr {n}: {file}"));
            run(
                &self.repo,
                &[
                    "push",
                    "-q",
                    "-f",
                    "origin",
                    &format!("HEAD:refs/pull/{n}/head"),
                ],
            );
            sha
        }

        /// Land the current `feature` branch on `main` as a squash commit.
        fn land_squash(&self, message: &str) -> String {
            run(&self.repo, &["checkout", "-q", "main"]);
            run(&self.repo, &["merge", "-q", "--squash", "feature"]);
            run(&self.repo, &["commit", "-q", "-m", message]);
            let sha = run(&self.repo, &["rev-parse", "HEAD"]);
            run(&self.repo, &["push", "-q", "origin", "main"]);
            sha
        }

        /// Land `heads` on `main` as one merge commit — a direct merge
        /// commit's shape for one head, a merge-queue group commit's shape
        /// for several.
        fn land_group(&self, heads: &[&str]) -> String {
            run(&self.repo, &["checkout", "-q", "main"]);
            run(&self.repo, &["reset", "-q", "--hard", "origin/main"]);
            let mut args = vec!["merge", "-q", "--no-ff", "--no-edit", "-m", "group"];
            args.extend(heads.iter().copied());
            run(&self.repo, &args);
            let sha = run(&self.repo, &["rev-parse", "HEAD"]);
            run(&self.repo, &["push", "-q", "origin", "main"]);
            sha
        }

        fn later(&self, file: &str, body: &str) -> String {
            run(&self.repo, &["checkout", "-q", "main"]);
            let sha = commit_file(&self.repo, file, body, &format!("later: {file}"));
            run(&self.repo, &["push", "-q", "origin", "main"]);
            sha
        }

        fn show(&self, rev: &str, file: &str) -> Option<String> {
            show(&self.repo, rev, file)
        }
    }

    fn show(repo: &Path, rev: &str, file: &str) -> Option<String> {
        let out = crate::test_git_helpers::git_out(repo, &["show", &format!("{rev}:{file}")]);
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    #[allow(clippy::too_many_arguments)]
    fn plan<'a>(
        base: &'a str,
        landed: &'a str,
        pr: u64,
        head: &'a str,
        branch: &'a str,
    ) -> Plan<'a> {
        Plan {
            base,
            landed,
            pr,
            head,
            branch,
        }
    }

    #[test]
    fn a_squash_landing_is_undone_on_top_of_later_unrelated_commits() {
        let f = Fixture::new();
        let head = f.pr(1, "feature.txt", "from the protected PR\n");
        let landed = f.land_squash("PR #1 (#1)");
        let later = f.later("later.txt", "unrelated work\n");
        let scratch = scratch_path(&f.repo, 1);

        let new = construct(
            "git",
            &f.repo,
            &scratch,
            &plan("main", &landed, 1, &head, &branch_name(1, &landed)),
            "revert it",
        )
        .unwrap();

        assert_eq!(f.show(&new, "feature.txt"), None, "the PR's file is gone");
        assert_eq!(
            f.show(&new, "later.txt").as_deref(),
            Some("unrelated work\n"),
            "a later unrelated commit is preserved"
        );
        assert_eq!(f.show(&new, "base.txt").as_deref(), Some("base\n"));
        assert_eq!(
            run(&f.repo, &["rev-parse", &format!("{new}^")]),
            later,
            "built on the branch tip"
        );
        assert_eq!(run(&f.repo, &["rev-list", "--count", &format!("{later}..{new}")]), "1");
        assert!(!scratch.exists(), "the scratch worktree is removed");
        assert!(
            !run(&f.repo, &["worktree", "list"]).contains("revert-pr-1"),
            "no scratch worktree stays registered"
        );
    }

    #[test]
    fn a_merge_commit_landing_reverts_only_the_pr_branch_changes() {
        let f = Fixture::new();
        let head = f.pr(7, "feature.txt", "protected\n");
        let landed = f.land_group(&["feature"]);
        let new = construct(
            "git",
            &f.repo,
            scratch_path(&f.repo, 7),
            &plan("main", &landed, 7, &head, &branch_name(7, &landed)),
            "revert it",
        )
        .unwrap();
        assert_eq!(f.show(&new, "feature.txt"), None);
        assert_eq!(f.show(&new, "base.txt").as_deref(), Some("base\n"));
    }

    #[test]
    fn a_group_commit_reverts_only_this_pr_not_its_group() {
        // Two PRs in one landed commit: undoing one must keep the other.
        let f = Fixture::new();
        let a = f.pr(1, "a.txt", "from PR 1\n");
        let c = f.pr(2, "c.txt", "from PR 2\n");
        let landed = f.land_group(&[&a, &c]);
        assert_eq!(f.show(&landed, "c.txt").as_deref(), Some("from PR 2\n"));
        assert_eq!(
            run(&f.repo, &["rev-list", "--parents", "-n", "1", &landed])
                .split_whitespace()
                .count(),
            4,
            "one commit, three parents"
        );
        let new = construct(
            "git",
            &f.repo,
            scratch_path(&f.repo, 1),
            &plan("main", &landed, 1, &a, &branch_name(1, &landed)),
            "revert it",
        )
        .unwrap();
        assert_eq!(f.show(&new, "a.txt"), None, "PR 1's change is undone");
        assert_eq!(f.show(&new, "c.txt").as_deref(), Some("from PR 2\n"), "PR 2's change stays");
    }

    /// Ten numbered settings, `n` of them overridden.
    fn settings(over: &[(usize, &str)]) -> String {
        (1..=10)
            .map(|n| {
                let v = over
                    .iter()
                    .find(|(k, _)| *k == n)
                    .map_or_else(|| format!("{n}"), |(_, v)| (*v).to_string());
                format!("setting{n}={v}\n")
            })
            .collect()
    }

    #[test]
    fn content_the_destination_already_had_survives_the_revert() {
        // The feature and `main` each added the same `shared.txt`; the landing
        // itself changed only `settings`. Undoing the landing must restore
        // `settings` and keep `shared.txt`, which `main` had before the PR.
        let f = Fixture::new();
        f.later("settings", &settings(&[]));
        run(&f.repo, &["checkout", "-q", "-B", "feature", "main"]);
        commit_file(&f.repo, "shared.txt", "shared\n", "feature: shared");
        let head =
            commit_file(&f.repo, "settings", &settings(&[(5, "changed")]), "feature: settings");
        run(&f.repo, &["push", "-q", "-f", "origin", "HEAD:refs/pull/1/head"]);
        f.later("shared.txt", "shared\n");
        let landed = f.land_squash("PR #1 (#1)");
        assert_eq!(
            run(&f.repo, &["diff", "--name-only", &format!("{landed}^1"), &landed]),
            "settings",
            "the fixture's landing changed only `settings`"
        );

        let new = construct(
            "git",
            &f.repo,
            scratch_path(&f.repo, 1),
            &plan("main", &landed, 1, &head, &branch_name(1, &landed)),
            "revert it",
        )
        .unwrap();
        assert_eq!(f.show(&new, "settings").as_deref(), Some(settings(&[]).as_str()));
        assert_eq!(
            f.show(&new, "shared.txt").as_deref(),
            Some("shared\n"),
            "content already on the destination is preserved"
        );
        assert_eq!(run(&f.repo, &["diff", "--name-only", &landed, &new]), "settings");
    }

    #[test]
    fn a_clean_three_way_revert_is_committed_not_discarded() {
        // The PR changed setting 5; a later commit changed setting 7, inside
        // the patch's context, so a plain reverse apply fails its context
        // check while the three-way apply is clean.
        let f = Fixture::new();
        f.later("settings", &settings(&[]));
        run(&f.repo, &["checkout", "-q", "-B", "feature", "main"]);
        let head = commit_file(&f.repo, "settings", &settings(&[(5, "pr")]), "pr: setting 5");
        run(&f.repo, &["push", "-q", "-f", "origin", "HEAD:refs/pull/1/head"]);
        let landed = f.land_squash("PR #1 (#1)");
        f.later("settings", &settings(&[(5, "pr"), (7, "later")]));

        let new = construct(
            "git",
            &f.repo,
            scratch_path(&f.repo, 1),
            &plan("main", &landed, 1, &head, &branch_name(1, &landed)),
            "revert it",
        )
        .unwrap();
        assert_eq!(
            f.show(&new, "settings").as_deref(),
            Some(settings(&[(7, "later")]).as_str()),
            "setting 5 is restored and the later setting 7 is kept"
        );
        assert!(!scratch_path(&f.repo, 1).exists());
    }

    #[test]
    fn a_contribution_that_cannot_be_separated_is_surfaced_not_guessed() {
        // Both sides added `shared.txt` with different content: what the PR
        // contributed there is not established, so nothing is built.
        let f = Fixture::new();
        run(&f.repo, &["checkout", "-q", "-B", "feature", "main"]);
        let head = commit_file(&f.repo, "shared.txt", "from the PR\n", "feature: shared");
        run(&f.repo, &["push", "-q", "-f", "origin", "HEAD:refs/pull/1/head"]);
        let parent = f.later("shared.txt", "from main\n");
        f.later("shared.txt", "resolved\n");
        let landed = run(&f.repo, &["rev-parse", "HEAD"]);
        assert_ne!(parent, landed);
        let err = construct(
            "git",
            &f.repo,
            scratch_path(&f.repo, 1),
            &plan("main", &landed, 1, &head, &branch_name(1, &landed)),
            "revert it",
        )
        .unwrap_err();
        assert_eq!(err, ConstructError::ContributionUnclear(vec!["shared.txt".to_string()]));
    }

    #[test]
    fn a_landing_not_on_the_branch_is_refused() {
        let f = Fixture::new();
        let head = f.pr(1, "feature.txt", "protected\n");
        // Never landed: the branch head is still on the PR branch only.
        let err = construct(
            "git",
            &f.repo,
            scratch_path(&f.repo, 1),
            &plan("main", &head, 1, &head, &branch_name(1, &head)),
            "revert it",
        )
        .unwrap_err();
        assert_eq!(err, ConstructError::NotOnBase);
        assert!(!scratch_path(&f.repo, 1).exists());
    }

    #[test]
    fn a_later_change_to_the_same_lines_is_a_conflict_and_publishes_nothing() {
        let f = Fixture::new();
        let head = f.pr(1, "feature.txt", "from the protected PR\n");
        let landed = f.land_squash("PR #1 (#1)");
        f.later("feature.txt", "rewritten by later work\n");
        let scratch = scratch_path(&f.repo, 1);
        let err = construct(
            "git",
            &f.repo,
            &scratch,
            &plan("main", &landed, 1, &head, &branch_name(1, &landed)),
            "revert it",
        )
        .unwrap_err();
        assert_eq!(err, ConstructError::Conflict(vec!["feature.txt".to_string()]));
        assert!(!scratch.exists(), "a conflicted scratch worktree is removed too");
        assert_eq!(
            run(&f.origin, &["rev-parse", "main"]),
            run(&f.repo, &["rev-parse", "origin/main"]),
            "nothing was pushed"
        );
    }

    #[test]
    fn a_change_someone_already_undid_has_nothing_to_revert() {
        let f = Fixture::new();
        let head = f.pr(1, "feature.txt", "from the protected PR\n");
        let landed = f.land_squash("PR #1 (#1)");
        // A human reverted it by hand before the watch got there.
        run(&f.repo, &["revert", "--no-edit", &landed]);
        run(&f.repo, &["push", "-q", "origin", "main"]);
        let err = construct(
            "git",
            &f.repo,
            scratch_path(&f.repo, 1),
            &plan("main", &landed, 1, &head, &branch_name(1, &landed)),
            "revert it",
        )
        .unwrap_err();
        assert_eq!(err, ConstructError::NothingToRevert);
    }

    #[test]
    fn the_pr_head_is_fetched_through_refs_pull_when_the_branch_is_gone() {
        let f = Fixture::new();
        let head = f.pr(1, "feature.txt", "protected\n");
        let landed = f.land_squash("PR #1 (#1)");
        // The head commit is unreachable from any branch a fresh clone keeps.
        run(&f.repo, &["checkout", "-q", "main"]);
        run(&f.repo, &["branch", "-q", "-D", "feature"]);
        run(&f.repo, &["reflog", "expire", "--expire=now", "--all"]);
        run(&f.repo, &["gc", "-q", "--prune=now"]);
        let fresh = f._tmp.path().join("fresh");
        // `--no-local`: a local clone hard-links the object store instead of
        // fetching, which would hand the clone the PR head for free.
        run(
            f._tmp.path(),
            &[
                "clone",
                "-q",
                "--no-local",
                f.origin.to_str().unwrap(),
                fresh.to_str().unwrap(),
            ],
        );
        configure(&fresh);
        assert!(
            !has_commit("git", &fresh, &head),
            "the fixture must not already hold the PR head"
        );
        let new = construct(
            "git",
            &fresh,
            scratch_path(&fresh, 1),
            &plan("main", &landed, 1, &head, &branch_name(1, &landed)),
            "revert it",
        )
        .unwrap();
        assert_eq!(show(&fresh, &new, "feature.txt"), None);
        assert_eq!(show(&fresh, &new, "base.txt").as_deref(), Some("base\n"));
    }

    #[test]
    fn names_are_pure_functions_and_the_marker_ties_the_revert() {
        assert!(is_sha40(&"a".repeat(40)));
        assert!(!is_sha40(&"A".repeat(40)), "uppercase is not a SHA as GitHub reports one");
        assert!(!is_sha40("abc"));
        assert_eq!(branch_name(12, &"b".repeat(40)), "loom/revert/pr-12-bbbbbbbbbbbb");
        let m = marker(12, &"b".repeat(40), &"c".repeat(40));
        assert!(m.starts_with("<!-- loom:main-ci-revert pr=12 landed="));
        assert!(carries_marker(&format!("body\n{m}\n"), 12, &"b".repeat(40), &"c".repeat(40)));
        assert!(
            !carries_marker("body", 12, &"b".repeat(40), &"c".repeat(40)),
            "no marker, no adoption"
        );
        assert!(
            !carries_marker(&m, 13, &"b".repeat(40), &"c".repeat(40)),
            "another PR's marker is not this one's"
        );
    }

    #[test]
    fn the_messages_close_nothing() {
        let landed = "b".repeat(40);
        let head = "c".repeat(40);
        let branch = branch_name(12, &landed);
        let p = plan("main", &landed, 12, &head, &branch);
        let failed = vec!["CI Result".to_string()];
        for text in [commit_message(&p, &failed), pr_body(&p, &failed)] {
            assert!(
                crate::merge_pr::refs::closing_refs(&text).is_empty(),
                "a revert must never close the issue its PR merged for: {text}"
            );
        }
        assert!(pr_title(12).contains("12"));
    }
}
