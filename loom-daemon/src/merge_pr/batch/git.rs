//! Git objects for a merge batch, read and written so that no host setting can
//! change the result (ADR-0029 §5).
//!
//! `git merge-tree` in the checkout honours `merge.<driver>.driver` (this
//! repository's own `merge=ours`), `.git/info/attributes`,
//! `core.attributesFile`, `merge.default` and friends. So every command here
//! runs in an empty bare repository made for the occasion, with a cleared
//! environment, and borrows only the checkout's **object directory**: no
//! config, no attributes, no replace refs, no `rerere`. The result is the plain
//! three-way merge of the two commits.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use super::Identity;
use crate::cmd_out::{run_command, CmdOutcome};

/// Bound on one git command.
const TIMEOUT: Duration = Duration::from_secs(120);

/// The mechanical merge of two commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Merge {
    Clean(String),
    /// A confirmed content or tree conflict.
    Conflict,
    /// Nothing can be concluded: never a conflict and never a merge.
    Unavailable(String),
}

/// One commit object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Commit {
    pub tree: String,
    pub parents: Vec<String>,
    /// The committer timestamp, seconds since the epoch; `None` when the
    /// header could not be read.
    pub committed_at: Option<i64>,
    /// Everything after the header's blank line.
    pub message: String,
}

/// A 40-digit lower-case object name. Anything else never reaches git.
pub(super) fn is_oid(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) struct Isolated {
    git_bin: String,
    objects: PathBuf,
    /// Holds the empty repository, and doubles as `HOME`.
    scratch: tempfile::TempDir,
}

fn output(cmd: Command) -> Result<Output, String> {
    match run_command(cmd, TIMEOUT) {
        CmdOutcome::Ran(out) => Ok(out),
        CmdOutcome::Unavailable(u) => Err(format!("git did not run: {u}")),
    }
}

fn stdout(out: &Output, what: &str) -> Result<String, String> {
    if !out.status.success() {
        return Err(format!(
            "git {what} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

impl Isolated {
    /// Borrow the objects of the checkout at `root`.
    pub(super) fn open(git_bin: &str, root: &Path) -> Result<Self, String> {
        let mut find = Command::new(git_bin);
        find.current_dir(root)
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "objects",
            ])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .stdin(Stdio::null());
        let objects = PathBuf::from(stdout(&output(find)?, "rev-parse")?.trim_end());
        let scratch = tempfile::tempdir().map_err(|e| format!("scratch directory: {e}"))?;
        let repo = Self {
            git_bin: git_bin.to_string(),
            objects,
            scratch,
        };
        let mut init = repo.bare_command();
        init.args(["init", "--quiet", "--bare", "--template=", "repo.git"]);
        stdout(&output(init)?, "init")?;
        Ok(repo)
    }

    /// A git command that inherits nothing from the host but `PATH`.
    fn bare_command(&self) -> Command {
        let mut cmd = Command::new(&self.git_bin);
        cmd.env_clear()
            .current_dir(self.scratch.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.scratch.path())
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null());
        cmd
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = self.bare_command();
        cmd.env("GIT_DIR", self.scratch.path().join("repo.git"))
            .env("GIT_OBJECT_DIRECTORY", &self.objects)
            .args([
                "-c",
                "core.attributesFile=/dev/null",
                "-c",
                "core.commitGraph=false",
            ])
            .args(args);
        cmd
    }

    fn read(&self, args: &[&str]) -> Result<String, String> {
        stdout(&output(self.command(args))?, args[0])
    }

    /// `Ok` only when `sha` names a commit object that is present.
    pub(super) fn require_commit(&self, sha: &str) -> Result<(), String> {
        if !is_oid(sha) {
            return Err(format!("`{sha}` is not a full object name"));
        }
        match self.read(&["cat-file", "-t", sha])?.trim_end() {
            "commit" => Ok(()),
            other => Err(format!("{sha} is a {other}, not a commit")),
        }
    }

    pub(super) fn is_ancestor(&self, ancestor: &str, of: &str) -> Result<bool, String> {
        let out = output(self.command(&["merge-base", "--is-ancestor", ancestor, of]))?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(format!(
                "ancestry of {ancestor} in {of} could not be computed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
        }
    }

    /// Merge `theirs` into `ours`, writing the tree. Exit 0 is clean and exit 1
    /// with conflicted paths is a conflict; everything else is unavailable.
    pub(super) fn merge(&self, ours: &str, theirs: &str) -> Merge {
        let args = [
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            ours,
            theirs,
        ];
        let out = match output(self.command(&args)) {
            Ok(out) => out,
            Err(e) => return Merge::Unavailable(e),
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let mut lines = text.lines();
        let tree = lines.next().filter(|l| is_oid(l));
        let paths = lines.filter(|l| !l.is_empty()).count();
        match (out.status.code(), tree) {
            (Some(0), Some(tree)) if paths == 0 => Merge::Clean(tree.to_string()),
            (Some(1), Some(_)) if paths > 0 => Merge::Conflict,
            _ => Merge::Unavailable(format!(
                "git merge-tree of {ours} and {theirs} was indeterminate ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )),
        }
    }

    pub(super) fn commit_tree(
        &self,
        tree: &str,
        parents: [&str; 2],
        message: &str,
        identity: &Identity,
    ) -> Result<String, String> {
        let [first, second] = parents;
        let mut cmd = self.command(&[
            "commit-tree",
            tree,
            "-p",
            first,
            "-p",
            second,
            "-m",
            message,
        ]);
        cmd.env("GIT_AUTHOR_NAME", &identity.name)
            .env("GIT_AUTHOR_EMAIL", &identity.email)
            .env("GIT_COMMITTER_NAME", &identity.name)
            .env("GIT_COMMITTER_EMAIL", &identity.email);
        let sha = stdout(&output(cmd)?, "commit-tree")?.trim_end().to_string();
        if !is_oid(&sha) {
            return Err(format!("git commit-tree answered `{sha}`"));
        }
        Ok(sha)
    }

    pub(super) fn read_commit(&self, sha: &str) -> Result<Commit, String> {
        self.require_commit(sha)?;
        let raw = self.read(&["cat-file", "commit", sha])?;
        let (mut tree, mut parents, mut committed_at) = (None, Vec::new(), None);
        for line in raw.lines().take_while(|l| !l.is_empty()) {
            if let Some(t) = line.strip_prefix("tree ") {
                tree = Some(t.to_string());
            } else if let Some(p) = line.strip_prefix("parent ") {
                parents.push(p.to_string());
            } else if let Some(c) = line.strip_prefix("committer ") {
                // `<name> <email> <seconds> <zone>`: the time is second to last.
                committed_at = c.rsplit(' ').nth(1).and_then(|t| t.parse::<i64>().ok());
            }
        }
        let message = raw
            .split_once("\n\n")
            .map(|(_, m)| m.to_string())
            .unwrap_or_default();
        Ok(Commit {
            tree: tree.ok_or_else(|| format!("commit {sha} names no tree"))?,
            parents,
            committed_at,
            message,
        })
    }

    /// Every path that differs between two tree-ishes; a rename lists both ends.
    pub(super) fn changed_paths(&self, from: &str, to: &str) -> Result<Vec<String>, String> {
        let out = self.read(&[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-only",
            from,
            to,
        ])?;
        Ok(out
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// Added plus deleted lines between two tree-ishes, renames detected. A
    /// binary file has no lines.
    pub(super) fn changed_lines(&self, from: &str, to: &str) -> Result<u64, String> {
        let out = self.read(&["diff-tree", "-r", "-M", "--numstat", from, to])?;
        let count = |field: Option<&str>| match field {
            Some("-") => Some(0),
            other => other.and_then(|n| n.parse::<u64>().ok()),
        };
        out.lines().try_fold(0u64, |total, line| {
            let mut fields = line.split('\t');
            let (added, deleted) = (count(fields.next()), count(fields.next()));
            added
                .zip(deleted)
                .map(|(a, d)| total.saturating_add(a).saturating_add(d))
                .ok_or_else(|| format!("unreadable numstat line `{line}`"))
        })
    }
}
