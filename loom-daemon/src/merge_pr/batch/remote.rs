//! The candidate ref on the remote (#17954, ADR-0029 §8).
//!
//! `loom/batch/<default-branch>` is the one cross-host claim: whoever creates
//! it owns the repository's batch slot. So the ref is only ever **created if
//! absent** and **deleted if still at the SHA just observed**, both as one
//! atomic push the remote decides. Nothing here force-moves it.
//!
//! An answer can be lost after the remote acted. Each write therefore re-reads
//! the ref before it reports a failure, and reports what the ref says.

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use super::git::is_oid;
use crate::cmd_out::{run_command, CmdOutcome};

/// Bound on one network git command.
const TIMEOUT: Duration = Duration::from_secs(180);

/// What a create push established about who owns the slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// The remote reported the ref as new to this push: the slot is ours.
    Created,
    /// The ref already existed, at this commit or another: someone else's.
    Held,
    /// The push gave no usable answer and the ref is at this commit. Either
    /// this push or an identical one created it, so nobody may act as the
    /// owner yet; orphan recovery settles it.
    Unconfirmed,
}

/// Whether every URL the checkout's remote fetches from and pushes to is the
/// repository `nwo`. Evidence about one repository must never move another
/// repository's refs.
///
/// # Errors
///
/// A URL that names another repository, or none that can be read.
pub fn check_target(urls: &[String], host: &str, nwo: &str) -> Result<(), String> {
    if urls.is_empty() {
        return Err("the checkout's remote has no URL".to_string());
    }
    for url in urls {
        match crate::forge_cmd::parse_remote_url(url) {
            Some((remote, _)) if !remote.eq_ignore_ascii_case(host) => {
                return Err(
                    "the checkout's remote and the forge are on different hosts".to_string()
                );
            }
            Some((_, found)) if found.eq_ignore_ascii_case(nwo) => {}
            Some((_, found)) => {
                return Err(format!("the checkout's remote is `{found}`, not `{nwo}`"));
            }
            // The URL itself may carry a credential, so it is not printed.
            None => {
                return Err(format!(
                    "the checkout's remote does not name a repository, so it cannot be \
                     matched to `{nwo}`"
                ));
            }
        }
    }
    Ok(())
}

/// A remote of the checkout at `root`.
#[derive(Debug, Clone, Copy)]
pub struct Remote<'a> {
    pub git_bin: &'a str,
    pub root: &'a Path,
    /// The remote's name (`origin`) or URL.
    pub name: &'a str,
}

impl Remote<'_> {
    fn run(&self, args: &[&str]) -> Result<Output, String> {
        let mut cmd = Command::new(self.git_bin);
        cmd.current_dir(self.root)
            .args(args)
            // The checkout at `root` decides, not a hook's inherited repository.
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null());
        match run_command(cmd, TIMEOUT) {
            CmdOutcome::Ran(out) => Ok(out),
            CmdOutcome::Unavailable(u) => Err(format!("git did not run: {u}")),
        }
    }

    /// Every URL this remote fetches from and pushes to.
    ///
    /// # Errors
    ///
    /// The remote is not configured, or git did not answer.
    pub fn urls(&self) -> Result<Vec<String>, String> {
        let mut urls = Vec::new();
        for args in [
            &["remote", "get-url", "--all", self.name][..],
            &["remote", "get-url", "--push", "--all", self.name][..],
        ] {
            let out = self.run(args)?;
            if !out.status.success() {
                return Err(format!("the URLs of `{}` could not be read", self.name));
            }
            urls.extend(
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty()),
            );
        }
        Ok(urls)
    }

    /// The remote head of `branch`; `None` when the branch does not exist.
    ///
    /// # Errors
    ///
    /// The remote did not answer, or answered something unreadable.
    pub fn head(&self, branch: &str) -> Result<Option<String>, String> {
        let full = format!("refs/heads/{branch}");
        let out = self.run(&["ls-remote", "--refs", self.name, &full])?;
        if !out.status.success() {
            return Err(format!(
                "reading {full} on {} failed: {}",
                self.name,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut heads = text
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .filter(|(_, name)| *name == full)
            .map(|(sha, _)| sha);
        match (heads.next(), heads.next()) {
            (None, _) => Ok(None),
            (Some(sha), None) if is_oid(sha) => Ok(Some(sha.to_string())),
            _ => Err(format!("the remote's answer for {full} is unreadable")),
        }
    }

    /// Create `branch` at `sha` only if it does not exist. See [`Claim`]: a
    /// push that finds the ref already at `sha` also exits 0, and did not
    /// create it.
    ///
    /// # Errors
    ///
    /// The push failed and the branch still does not exist, or the remote
    /// could not be read back.
    pub fn create(&self, branch: &str, sha: &str) -> Result<Claim, String> {
        if !is_oid(sha) {
            return Err(format!("`{sha}` is not a full object name"));
        }
        let full = format!("refs/heads/{branch}");
        // An empty expected value: the ref must not exist yet.
        let lease = format!("--force-with-lease={full}:");
        let spec = format!("{sha}:{full}");
        let out = self.run(&[
            "push",
            "--porcelain",
            "--no-verify",
            &lease,
            self.name,
            &spec,
        ])?;
        if out.status.success() {
            // `--porcelain`: one `<flag>\t<from>:<to>\t<summary>` line per
            // ref, where `*` is a new ref and `=` one that was up to date.
            let created = String::from_utf8_lossy(&out.stdout)
                .lines()
                .any(|l| l.starts_with("*\t"));
            return Ok(if created { Claim::Created } else { Claim::Held });
        }
        match self.head(branch)? {
            Some(at) if at == sha => Ok(Claim::Unconfirmed),
            Some(_) => Ok(Claim::Held),
            None => Err(format!(
                "creating {full} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
        }
    }

    /// Delete `branch` only while it is at `observed`. `Ok(true)`: the branch
    /// is gone. `Ok(false)`: it moved, and was left alone.
    ///
    /// # Errors
    ///
    /// The push failed with the branch still at `observed`, or the remote
    /// could not be read back.
    pub fn delete(&self, branch: &str, observed: &str) -> Result<bool, String> {
        if !is_oid(observed) {
            return Err(format!("`{observed}` is not a full object name"));
        }
        let full = format!("refs/heads/{branch}");
        let lease = format!("--force-with-lease={full}:{observed}");
        let spec = format!(":{full}");
        let out = self.run(&[
            "push",
            "--porcelain",
            "--no-verify",
            &lease,
            self.name,
            &spec,
        ])?;
        if out.status.success() {
            return Ok(true);
        }
        match self.head(branch)? {
            None => Ok(true),
            Some(at) if at != observed => Ok(false),
            Some(_) => Err(format!(
                "deleting {full} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
        }
    }

    /// Fetch `refs` into the object store. Nothing local is updated but
    /// `FETCH_HEAD`.
    ///
    /// # Errors
    ///
    /// The fetch failed (a missing ref fails the whole fetch).
    pub fn fetch(&self, refs: &[String]) -> Result<(), String> {
        if refs.is_empty() {
            return Ok(());
        }
        // Every computed operand follows `--` (#9106 mitigation B, #9479).
        let mut args = vec!["fetch", "--quiet", "--no-tags", "--", self.name];
        args.extend(refs.iter().map(String::as_str));
        let out = self.run(&args)?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "fetching from {} failed: {}",
                self.name,
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
}
