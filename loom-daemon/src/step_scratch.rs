//! A per-step `TMPDIR` for host-native agent steps (issue #18035).
//!
//! [`crate::run_target_dir`] already gives a host-native run its own
//! `CARGO_TARGET_DIR` and removes it when the step ends. This is the same for
//! temp files, which otherwise land in the host temp base and stay until a
//! name-pattern reaper happens to match them.
//!
//! # Layout
//!
//! ```text
//! <repo parent>/.loom-step-tmp/<repo name>/<pid>-<unix secs>/   step dir (owner marker)
//! <repo parent>/.loom-step-tmp/<repo name>/<pid>-<unix secs>/t  where the files are
//! /tmp/loom-st/<16 hex>                                         the step's TMPDIR: a link to `t`
//! ```
//!
//! `TMPDIR` is the short link, never the long path: yosys's `abc` pass
//! deadlocks under a `TMPDIR` of 36 bytes or more (#13935), and Unix sockets
//! have a similar ceiling. Every guarded launch already pins a short one for
//! that reason, and this replaces it with another just as short. A temp path
//! therefore resolves through a symlink, as on macOS.
//!
//! The root sits BESIDE the checkout, not inside it, for three reasons: it is
//! on the workspace volume; a `mktemp -d` there is not inside the repository
//! (so `git`, `cargo` and `.loom` discovery from a scratch directory do not
//! find the checkout); and the worktree-isolation guards, which deny writes
//! into the main checkout, do not apply to it.
//!
//! The owner marker is the run dir's ([`OWNER_FILE`] plus the start identity),
//! kept one level above `TMPDIR` so a step emptying its temp dir keeps it.
//!
//! # Lifetime
//!
//! `worker_spawn` calls [`apply`] just before `exec()`, which keeps the pid,
//! so the marker names the harness. The step dir is removed by the sweep-end
//! pass ([`crate::run_target_dir::sweep_end`]) under the run dir's gates
//! (process group drained, owner gone, nothing held open), and by
//! [`crate::target_orphan_reclaim`] when no daemon saw the end.
//!
//! When the root cannot be used the step keeps the host's `TMPDIR`; a launch
//! never fails over its scratch directory.
//!
//! # A caller's `TMPDIR` is replaced
//!
//! Unlike `CARGO_TARGET_DIR`, which an operator's value wins, a `TMPDIR` the
//! launcher already has is replaced. `TMPDIR` is routinely set by the system
//! (macOS gives every user one), so a set value does not show that anybody
//! chose it, and honouring it would leave those hosts with no per-step scratch.
//! The caller's value stays the base for what outlives the step (below).
//!
//! # What must not resolve under it
//!
//! [`HOST_TMPDIR_ENV`] carries the host's own `TMPDIR` to the step, and
//! [`effective_tmpdir`] makes [`crate::forge_etag_store::host_tmp_base`]
//! answer with it, so host-wide state (the listing cache, the `gh` shim, the
//! call sinks) does not move under a directory that is about to be removed.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::run_target_dir::{owner, OWNER_FILE};

pub mod worktree_target;

/// Names the step's `TMPDIR`, so a consumer can tell it from a `TMPDIR` a
/// command inside the step chose for itself.
pub const DIR_ENV: &str = "LOOM_STEP_SCRATCH_DIR";
/// The `TMPDIR` the launcher itself had, for host-wide state.
pub const HOST_TMPDIR_ENV: &str = "LOOM_HOST_TMPDIR";
/// The directory beside the checkout that holds every repo's scratch root.
pub const ROOT_NAME: &str = ".loom-step-tmp";
/// The leaf of a step dir that is the step's `TMPDIR`.
pub const TMP_LEAF: &str = "t";
/// The private directory holding every step's short `TMPDIR` link.
pub const LINK_BASE: &str = "/tmp/loom-st";
/// Env override for step-end removal (`0`/`false` keeps step output).
pub const REMOVAL_ENV: &str = "LOOM_STEP_END_REMOVAL";
/// Workspace or fleet config key for step-end removal. Default `true`.
pub const REMOVAL_KEY: &str = "stepScratch.removeAtStepEnd";

/// [`removal_enabled`] as a pure function: env > config > `true`.
#[must_use]
pub fn removal_enabled_from(env: Option<&str>, config: &Value) -> bool {
    if let Some(value) = env.filter(|v| !v.trim().is_empty()) {
        return !crate::env_flag::parse_falsy(value);
    }
    crate::config_resolver::get_path(config, REMOVAL_KEY)
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// Whether what a step leaves behind is removed when the step ends.
#[must_use]
pub fn removal_enabled(repo_root: &Path) -> bool {
    removal_enabled_from(
        std::env::var(REMOVAL_ENV).ok().as_deref(),
        &crate::config_resolver::resolve_effective_config(repo_root),
    )
}

/// The main checkout for `repo_root`: a path inside `<main>/.loom/worktrees/`
/// belongs to `<main>`.
fn main_checkout(repo_root: &Path) -> PathBuf {
    repo_root
        .ancestors()
        .find(|a| {
            a.file_name().is_some_and(|n| n == "worktrees")
                && a.parent()
                    .is_some_and(|p| p.file_name().is_some_and(|n| n == ".loom"))
        })
        .and_then(|worktrees| worktrees.parent()?.parent())
        .unwrap_or(repo_root)
        .to_path_buf()
}

/// Whether `dir` is a temp directory: world-writable itself, or the host's temp
/// base or anywhere inside it. A root there would be shared between users, or
/// left by a throwaway checkout that no pass returns to.
fn is_temp_dir(dir: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(dir).is_ok_and(|m| m.permissions().mode() & 0o002 != 0)
        || crate::forge_etag_store::host_tmp_base()
            .canonicalize()
            .is_ok_and(|base| dir.starts_with(base))
}

/// `<repo parent>/.loom-step-tmp/<repo name>`. `None` for a checkout that is,
/// or sits directly under, the filesystem root, or in a temp dir ([`is_temp_dir`]
/// of its parent).
#[must_use]
pub fn root_for(repo_root: &Path) -> Option<PathBuf> {
    let main = main_checkout(repo_root);
    // The launcher, the registry and the reclaim passes may spell a symlinked
    // checkout differently; they must all arrive at one root.
    let main = main.canonicalize().unwrap_or(main);
    let name = main.file_name()?;
    let parent = main
        .parent()
        .filter(|p| p.parent().is_some() && !is_temp_dir(p))?;
    Some(parent.join(ROOT_NAME).join(name))
}

/// Whether `name` is a step dir's: `<digits>-<digits>`.
#[must_use]
pub fn is_step_dir_name(name: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    name.split_once('-')
        .is_some_and(|(pid, stamp)| digits(pid) && digits(stamp))
}

/// Whether `dir` is a real directory (not a symlink) owned by this user.
fn own_real_dir(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(dir).is_ok_and(|m| {
        m.is_dir() && crate::target_orphan_reclaim::owned_by_us(m.uid(), current_euid())
    })
}

fn current_euid() -> u32 {
    crate::target_orphan_reclaim::current_euid()
}

/// Whether `root` (a [`root_for`] path) may be scanned: it and the
/// `.loom-step-tmp` above it are real directories of ours.
///
/// # Errors
///
/// Why it may not.
pub fn vet_root(root: &Path) -> Result<(), String> {
    for dir in [root.parent(), Some(root)].into_iter().flatten() {
        if !own_real_dir(dir) {
            return Err(format!("{} is not a real directory owned by this user", dir.display()));
        }
    }
    Ok(())
}

/// The short link that names `dir`'s temp directory.
#[must_use]
pub fn link_for(dir: &Path) -> PathBuf {
    Path::new(LINK_BASE).join(crate::short_hash::short_sha16(&dir.display().to_string()))
}

/// Remove `dir`'s link, only while it still points into `dir`. Safe to call
/// after the dir is gone, and on a dir that never had one.
pub fn unlink(dir: &Path) {
    let link = link_for(dir);
    if std::fs::read_link(&link).is_ok_and(|target| target == dir.join(TMP_LEAF)) {
        let _ = std::fs::remove_file(link);
    }
}

/// Remove the links that name nothing: their step dir went some other way. A
/// link is made after its target, so a live one never dangles.
pub fn prune_dangling_links() {
    prune_dangling_links_in(Path::new(LINK_BASE));
}

/// [`prune_dangling_links`] of `base`, only when it is what [`provision`] makes:
/// a real directory of this user's that nobody else can enter.
fn prune_dangling_links_in(base: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let private = own_real_dir(base)
        && std::fs::symlink_metadata(base).is_ok_and(|m| m.permissions().mode() & 0o077 == 0);
    if !private {
        return;
    }
    for entry in std::fs::read_dir(base).into_iter().flatten().flatten() {
        let link = entry.path();
        let dangles = std::fs::read_link(&link).is_ok()
            && std::fs::metadata(&link).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        if dangles {
            let _ = std::fs::remove_file(&link);
        }
    }
}

/// A directory of ours, created `0700` if absent.
fn private_dir(dir: &Path) -> Result<(), String> {
    crate::native_tools::provision::private_directory_with(
        dir,
        crate::native_tools::provision::OnLoose::Tighten,
    )
    .map_err(|e| format!("{}: {e}", dir.display()))
}

/// Create the step dir for the harness `owner_pid` and return its `TMPDIR`.
///
/// # Errors
///
/// Why no scratch directory could be made; the step then keeps the host's.
pub fn provision(repo_root: &Path, owner_pid: u32, stamp: i64) -> Result<PathBuf, String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    // Only a Loom workspace has a reclaim pass that would come back for it.
    if !main_checkout(repo_root).join(".loom").is_dir() {
        return Err("not a Loom workspace (no .loom directory)".to_string());
    }
    let root = root_for(repo_root).ok_or("no directory beside the checkout to use")?;
    let dir = root.join(format!("{owner_pid}-{stamp}"));
    let tmp = dir.join(TMP_LEAF);
    let link = link_for(&dir);
    for part in [root.parent(), Some(root.as_path()), link.parent()]
        .into_iter()
        .flatten()
    {
        private_dir(part)?;
    }
    let volume = |p: &Path| {
        std::fs::metadata(p)
            .map(|m| m.dev())
            .map_err(|e| e.to_string())
    };
    if volume(&root)? != volume(&main_checkout(repo_root))? {
        return Err(format!("{} is not on the workspace volume", root.display()));
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(&dir) {
        Ok(()) => {}
        // A re-entry of the same launch in the same second.
        Err(e)
            if e.kind() == std::io::ErrorKind::AlreadyExists
                && own_real_dir(&dir)
                && crate::run_target_dir::owner_pid(&dir) == Some(owner_pid) => {}
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    }
    owner::record_start_token(&dir, owner_pid);
    std::fs::write(dir.join(OWNER_FILE), format!("{owner_pid}\n"))
        .map_err(|e| format!("cannot mark {}: {e}", dir.display()))?;
    match builder.create(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && own_real_dir(&tmp) => {}
        Err(e) => return Err(format!("{}: {e}", tmp.display())),
    }
    match std::os::unix::fs::symlink(&tmp, &link) {
        Ok(()) => Ok(link),
        Err(e)
            if e.kind() == std::io::ErrorKind::AlreadyExists
                && std::fs::read_link(&link).is_ok_and(|target| target == tmp) =>
        {
            Ok(link)
        }
        Err(e) => Err(format!("{}: {e}", link.display())),
    }
}

/// The host's `TMPDIR` as seen by a process whose `TMPDIR` is `tmpdir`: the
/// launcher's (`host`) when `tmpdir` is the step's scratch, else `tmpdir`.
#[must_use]
pub fn effective_tmpdir<'a>(
    tmpdir: Option<&'a str>,
    step_dir: Option<&str>,
    host: Option<&'a str>,
) -> Option<&'a str> {
    match (tmpdir, step_dir) {
        (Some(current), Some(step)) if current == step => host,
        _ => tmpdir,
    }
}

/// Give the worker `command` its own `TMPDIR`. The calling process's pid is
/// the owner: the caller is about to `exec()` `command`. One marker line goes
/// to `log` either way.
pub fn apply(command: &mut Command, repo_root: &Path, log: &mut dyn Write) {
    match provision(repo_root, std::process::id(), chrono::Utc::now().timestamp()) {
        Ok(tmp) => {
            let var = |name: &str| std::env::var(name).ok();
            // A launch from inside a step passes the host's base on, not its
            // own step's.
            let (current, step, host) = (var("TMPDIR"), var(DIR_ENV), var(HOST_TMPDIR_ENV));
            let host = effective_tmpdir(current.as_deref(), step.as_deref(), host.as_deref());
            command.env(HOST_TMPDIR_ENV, crate::forge_etag_store::host_tmp_base_from(host));
            command.env("TMPDIR", &tmp);
            command.env(DIR_ENV, &tmp);
            let _ = writeln!(log, "# LOOM_STEP_TMPDIR {} (#18035)", tmp.display());
        }
        Err(why) => {
            let _ = writeln!(log, "# LOOM_STEP_TMPDIR unset: {why} (#18035)");
        }
    }
}

/// The step dirs under this repo's root whose owner marker names `pid`.
#[must_use]
pub fn dirs_owned_by(repo_root: &Path, pid: u32) -> Vec<PathBuf> {
    let Some(root) = root_for(repo_root).filter(|r| pid != 0 && vet_root(r).is_ok()) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(is_step_dir_name))
        .map(|entry| entry.path())
        .filter(|path| own_real_dir(path))
        .filter(|path| std::fs::symlink_metadata(path.join(OWNER_FILE)).is_ok_and(|m| m.is_file()))
        .filter(|path| crate::run_target_dir::owner_pid(path) == Some(pid))
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
