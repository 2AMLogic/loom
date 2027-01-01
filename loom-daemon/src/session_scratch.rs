//! Session-owned scratch directories: the one out-of-repo location a session
//! may both create and remove (the #8460 carve-out, create side #16718).
//!
//! The rm-scope check in `defaults/hooks/guard-destructive-generic.sh`
//! (`rm_scope_session_scratch_admits`) decides who may REMOVE: the session
//! named by the `session_id` on the hook's stdin, proven against an ownership
//! marker in `<scratch-root>/<session-id>`. Nothing wrote that marker, so
//! agents named a path outside the repo instead, skipped the hand recipe,
//! built several GB into it, and were refused the cleanup — about 8 GB left
//! for the operator to delete by hand on 2026-12-03.
//!
//! This module is the shared half of the fix, in one place so every consumer
//! names the same `<root>/<session-id>` the hook admits:
//!
//! * [`resolve_root`] — env → config → default, then the hook's root sanity
//!   screen (`/`, `$HOME`, `/<one-segment>`, the repo root or an ancestor of
//!   it, anything relative: refused, never broadened).
//! * [`owned_session_dir`] — admission conditions (4) and (5) of the hook's
//!   rule: a real, non-symlink directory carrying a regular marker whose
//!   `session=` line names the claiming session.
//! * [`create`] — `loom-daemon scratch dir <name>`, the one-command form of
//!   the hand recipe.
//!
//! # Session cleanup
//!
//! A session can request removal through the guard using the identity on the
//! hook's stdin. The caller controls the environment of [`create`], so its
//! session id authorizes allocation only. Independently, the host daemon's
//! scheduled scratch reaper discovers abandoned marked directories. It checks
//! daemon and roll state, tree-wide idleness, mount boundaries and host process
//! references before removal. `scratchReclaim.dryRun` defaults to preview.

use std::ffi::OsStr;
use std::fmt;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::config_resolver;

/// The ownership marker's file name. [`create`] writes it; the hook's
/// carve-out and [`marker_session`] only ever read it.
pub const MARKER: &str = ".loom-session-scratch";
/// Env var for the scratch root. The hook reads it from its own process
/// environment (Claude Code's), the helper from the caller's.
pub const ROOT_ENV: &str = "LOOM_GUARD_SCRATCH_ROOT";
/// Config key for the scratch root, read through the shared tier resolver.
pub const ROOT_CONFIG_KEY: &str = "guards.scratchRoot";
/// Env var carrying the session identity [`create`] names a directory for.
/// Claude Code exports it to every Bash tool command.
pub const SESSION_ENV: &str = "CLAUDE_CODE_SESSION_ID";
/// Env var carrying the session id from the hook's stdin to
/// `loom-daemon cargo-target-dir guard` (#16718). Set by
/// `guard-loom-workflow.sh`, which the model cannot write; see
/// [`crate::cargo_target_guard`].
pub const HOOK_SESSION_ENV: &str = "LOOM_GUARD_SESSION_ID";

/// The first bytes of the marker the hook reads (`head -c 8192`).
const MARKER_READ_LIMIT: usize = 8192;

/// The session id shape the hook admits: `^[A-Za-z0-9][A-Za-z0-9._-]{7,127}$`.
/// The hook's own words for why: an empty, `.`, `..`, slash-bearing or very
/// short id would make `<root>/<id>` name something other than one session's
/// private directory.
#[must_use]
pub fn plausible_session_id(id: &str) -> bool {
    shaped_like_segment(id.as_bytes(), 8)
}

/// A scratch dir name [`create`] accepts: `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`.
/// One path segment — so no `/`, no `..`, nothing that needs quoting — and
/// never dot-first, so a child can never take the marker's own name.
#[must_use]
pub fn valid_name(name: &str) -> bool {
    shaped_like_segment(name.as_bytes(), 1)
}

fn shaped_like_segment(bytes: &[u8], min_len: usize) -> bool {
    (min_len..=128).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(b))
}

/// Lexically normalize an ABSOLUTE path exactly like the hook's
/// `normalize_abs_path`: collapse `//`, drop `.`, pop on `..`, keep `..` at or
/// above the root at the root, strip a trailing slash. No filesystem access,
/// so symlinks stay where they are and the result compares byte-for-byte
/// against the hook's.
#[must_use]
pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// The default scratch root: `$HOME/.cache/loom/session-scratch`.
#[must_use]
pub fn default_root(home: &Path) -> PathBuf {
    home.join(".cache").join("loom").join("session-scratch")
}

/// Why a scratch root cannot be used for a session-owned directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootRejection {
    /// The helper cannot return a usable path in its single-line UTF-8 output.
    Unprintable,
    /// Not an absolute path. Dropped, never joined to the current directory.
    Relative,
    /// `/`.
    FilesystemRoot,
    /// `$HOME`, whose subdirectories are not scratch.
    Home,
    /// A bare single-segment directory such as `/tmp` or `/opt`.
    SingleSegment,
    /// The repo root or one of its ancestors, which would make the repo's own
    /// siblings candidates.
    ContainsRepo,
    /// No `$HOME` to form the default from, and no other root set.
    NoHome,
}

impl fmt::Display for RootRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let why = match self {
            Self::Unprintable => "the path must be a single line of UTF-8 without a NUL byte",
            Self::Relative => "it is not an absolute path (a relative value is dropped, never joined to the current directory)",
            Self::FilesystemRoot => "it is '/'",
            Self::Home => "it is $HOME, so <root>/<session-id> would be a home subdirectory",
            Self::SingleSegment => "it is a bare single-segment directory such as /tmp or /opt",
            Self::ContainsRepo => "it is the repo root or one of its ancestors, so it could name the repo's own siblings",
            Self::NoHome => "no $HOME is set to form the default from, and no other root is",
        };
        f.write_str(why)
    }
}

/// Check the CLI's single-line output contract before normalizing the supplied
/// path, then apply the hook's root sanity screen to the normalized path.
///
/// `repo_root` is the repo the hook reads `guards.scratchRoot` from (`git
/// rev-parse --show-toplevel` of its cwd); `None` when there is none.
pub fn screen_root(
    root: &Path,
    home: Option<&Path>,
    repo_root: Option<&Path>,
) -> Result<PathBuf, RootRejection> {
    if !root.is_absolute() {
        return Err(RootRejection::Relative);
    }
    if root
        .to_str()
        .is_none_or(|s| s.contains(['\0', '\r', '\n', '\u{85}', '\u{2028}', '\u{2029}']))
    {
        return Err(RootRejection::Unprintable);
    }
    let root = lexical_normalize(root);
    if root == Path::new("/") {
        return Err(RootRejection::FilesystemRoot);
    }
    if let Some(home) = usable_home(home) {
        if root == home {
            return Err(RootRejection::Home);
        }
    }
    if root.parent() == Some(Path::new("/")) {
        return Err(RootRejection::SingleSegment);
    }
    if let Some(repo) = repo_root {
        if root == repo || repo.starts_with(&root) {
            return Err(RootRejection::ContainsRepo);
        }
    }
    Ok(root)
}

fn usable_home(home: Option<&Path>) -> Option<&Path> {
    home.filter(|h| !h.as_os_str().is_empty())
}

/// Which tier supplied the scratch root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RootSource {
    Env,
    Config,
    Default,
}

/// A scratch root as the tiers supplied it, and what the screen made of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRoot {
    pub source: RootSource,
    /// The tier file that supplied a `Config` value.
    pub origin: Option<PathBuf>,
    /// The supplied value, when it was a non-empty string.
    pub value: Option<PathBuf>,
    /// The screened, lexically normalized root, or why the screen refused it.
    pub root: Result<PathBuf, RootRejection>,
}

/// Resolve the scratch root the way the hook does: `env_value` (non-empty)
/// beats `guards.scratchRoot` (a non-empty string) beats the default under
/// `home`; then [`screen_root`]. `repo_root` is where the config tiers are
/// read from and what the screen checks against. Outside Git the hook skips
/// the config tiers, including machine defaults.
#[must_use]
pub fn resolve_root(
    repo_root: Option<&Path>,
    home: Option<&Path>,
    env_value: Option<&OsStr>,
) -> ResolvedRoot {
    let home = usable_home(home);
    if let Some(v) = env_value.filter(|v| !v.is_empty()) {
        return screened(PathBuf::from(v), RootSource::Env, None, home, repo_root);
    }
    let Some(repo) = repo_root else {
        return default_root_or_no_home(home, None);
    };
    match config_resolver::resolve_key_with_source(repo, ROOT_CONFIG_KEY) {
        Some((Value::String(s), origin)) if !s.is_empty() => {
            screened(PathBuf::from(s), RootSource::Config, Some(origin), home, repo_root)
        }
        // An empty string is "unset" for the hook's getter, so the default
        // applies beneath it.
        Some((Value::String(_) | Value::Null, _)) | None => {
            default_root_or_no_home(home, repo_root)
        }
        // Any other value is what the hook's `jq -r` hands its `== /*` test as
        // a bare word: not a root, so the carve-out goes inert.
        Some((_, origin)) => ResolvedRoot {
            source: RootSource::Config,
            origin: Some(origin),
            value: None,
            root: Err(RootRejection::Relative),
        },
    }
}

fn default_root_or_no_home(home: Option<&Path>, repo_root: Option<&Path>) -> ResolvedRoot {
    match home {
        Some(h) => screened(default_root(h), RootSource::Default, None, home, repo_root),
        None => ResolvedRoot {
            source: RootSource::Default,
            origin: None,
            value: None,
            root: Err(RootRejection::NoHome),
        },
    }
}

fn screened(
    value: PathBuf,
    source: RootSource,
    origin: Option<PathBuf>,
    home: Option<&Path>,
    repo_root: Option<&Path>,
) -> ResolvedRoot {
    let root = screen_root(&value, home, repo_root);
    ResolvedRoot {
        source,
        origin,
        value: Some(value),
        root,
    }
}

/// The `session=` id recorded in `dir`'s ownership marker, read the way the
/// hook reads it: a regular, non-symlink file, its first 8192 bytes, the first
/// line that starts with `session=`. `None` when there is no such line, or the
/// marker is absent, unreadable, or not a regular file.
#[must_use]
pub fn marker_session(dir: &Path) -> Option<String> {
    let marker = dir.join(MARKER);
    if !std::fs::symlink_metadata(&marker)
        .ok()?
        .file_type()
        .is_file()
    {
        return None;
    }
    read_marker_session(std::fs::File::open(marker).ok()?)
}

/// Read an already opened regular marker with the same bounds as the hook.
pub(crate) fn read_marker_session(mut marker: impl Read) -> Option<String> {
    let mut buf = vec![0u8; MARKER_READ_LIMIT];
    let n = marker.read(&mut buf).ok()?;
    String::from_utf8_lossy(&buf[..n])
        .split('\n')
        .find_map(|line| line.strip_prefix("session=").map(str::to_string))
}

/// Admission conditions (4) and (5) of the hook's rule, for the session dir
/// `dir` claimed by `sid`: a real directory that is not a symlink, holding a
/// regular marker whose `session=` line names exactly `sid`. This is the
/// ownership proof; the path checks around it (3), (6), (7) are each caller's,
/// because each sees its target in a different spelling.
#[must_use]
pub fn owned_session_dir(dir: &Path, sid: &str) -> bool {
    plausible_session_id(sid)
        && std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
        && marker_session(dir).is_some_and(|recorded| recorded == sid)
}

/// Why [`create`] refused. Nothing is created or changed on any of these.
#[derive(Debug)]
pub enum CreateError {
    /// No `CLAUDE_CODE_SESSION_ID`, or not a plausible id.
    NoSessionIdentity,
    BadName(String),
    Root(RootRejection),
    /// The session dir carries a marker that does not name this session
    /// (`recorded` is `None` when it names no one legibly).
    MarkerConflict {
        dir: PathBuf,
        recorded: Option<String>,
    },
    /// The session dir or the child exists and is not a plain directory.
    NotADirectory(PathBuf),
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl fmt::Display for CreateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSessionIdentity => write!(
                f,
                "no session identity: ${SESSION_ENV} is unset or not a plausible session id, so the \
                 directory cannot be named for the session that must later remove it. Claude Code \
                 exports it to Bash tool commands. For a Cargo build, use the worktree's target/ \
                 directory. Manual scratch setup requires knowing the session id your hook receives"
            ),
            Self::BadName(name) => write!(
                f,
                "{name:?} is not a usable scratch dir name: one path segment of letters, digits, '.', \
                 '_' or '-' that starts with a letter or digit (no '/', '..', or leading '.')"
            ),
            Self::Root(rejection) => write!(
                f,
                "the session-scratch root is unusable ({rejection}). Set {ROOT_CONFIG_KEY} or ${ROOT_ENV} to an \
                 absolute directory at least two levels deep that is not $HOME and does not contain the repo"
            ),
            Self::MarkerConflict { dir, recorded } => match recorded {
                Some(other) => write!(
                    f,
                    "{} already carries an ownership marker naming session {other}; left untouched. \
                     Only the session it names may use or remove it",
                    dir.display()
                ),
                None => write!(
                    f,
                    "{} already carries an ownership marker this session cannot be named in; left \
                     untouched",
                    dir.display()
                ),
            },
            Self::NotADirectory(path) => write!(
                f,
                "{} exists and is not a plain directory (a file, or a symlink); left untouched",
                path.display()
            ),
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
        }
    }
}

/// `loom-daemon scratch dir <name>`: create (or reuse)
/// `<root>/<session-id>/<name>` under the session-scratch root, with the
/// session dir's ownership marker, and return the child's absolute path.
///
/// `session` is the caller's `CLAUDE_CODE_SESSION_ID`; `env_root` its
/// `LOOM_GUARD_SCRATCH_ROOT`. Refusals leave existing data untouched: a name
/// that is not one path segment, no plausible session id, an unusable root, a
/// session dir whose marker names another session, or a session dir or child
/// that exists as anything but a plain directory. A symlink is refused rather
/// than followed, because the hook refuses to admit a symlinked session dir
/// and anything built through one could never be removed.
pub fn create(
    repo_root: Option<&Path>,
    home: Option<&Path>,
    env_root: Option<&OsStr>,
    session: Option<&OsStr>,
    name: &str,
) -> Result<PathBuf, CreateError> {
    if !valid_name(name) {
        return Err(CreateError::BadName(name.to_string()));
    }
    let sid = session
        .and_then(OsStr::to_str)
        .filter(|s| plausible_session_id(s))
        .ok_or(CreateError::NoSessionIdentity)?;
    let root = resolve_root(repo_root, home, env_root)
        .root
        .map_err(CreateError::Root)?;
    let dir = root.join(sid);
    std::fs::create_dir_all(&root).map_err(|e| io_err(&root, e))?;
    let child = dir.join(name);
    let session_dir = lock_session_dir(&dir)?;
    let marked = has_marker(&dir, sid)?;
    let created = ensure_dir(&child)?;
    if marked && !created {
        // Reusing an existing child changes no directory entries. Record the
        // allocation before releasing the same lock the reaper takes at unlink.
        session_dir
            .set_modified(std::time::SystemTime::now())
            .map_err(|e| io_err(&dir, e))?;
    } else if !marked {
        if let Err(err) = write_marker(&dir, sid) {
            if created {
                std::fs::remove_dir(&child).map_err(|e| io_err(&child, e))?;
            }
            return Err(err);
        }
    }
    Ok(child)
}

/// Serialize adoption and reuse with reclamation. If cleanup won while we
/// waited, allocate again in the newly named directory.
fn lock_session_dir(dir: &Path) -> Result<std::fs::File, CreateError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_DIRECTORY,
    );
    loop {
        // Held from the quarantine lookup until the directory is open, so the
        // reaper cannot move the issued tree away and have it replaced here.
        #[cfg(unix)]
        let names = lock_names(dir)?;
        if let Some(busy) = try_restore_quarantined(dir).map_err(|err| io_err(dir, err))? {
            // A removal is in progress. Wait without stalling other sessions.
            #[cfg(unix)]
            drop(names);
            busy.lock().map_err(|err| io_err(dir, err))?;
            continue;
        }
        ensure_dir(dir)?;
        let file = match options.open(dir) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(io_err(dir, err)),
        };
        #[cfg(unix)]
        drop(names);
        file.lock().map_err(|err| io_err(dir, err))?;
        // The reaper may have unlinked or quarantined it while we waited.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let held = file.metadata().map_err(|e| io_err(dir, e))?;
            match std::fs::symlink_metadata(dir) {
                Ok(named) if (named.dev(), named.ino()) == (held.dev(), held.ino()) => {}
                Ok(_) => continue,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(io_err(dir, err)),
            }
        }
        return Ok(file);
    }
}

/// Lock the root that `dir` is named in. The reaper takes the same lock,
/// without waiting, around its quarantine rename.
#[cfg(unix)]
fn lock_names(dir: &Path) -> Result<std::fs::File, CreateError> {
    let root = dir.parent().unwrap_or(dir);
    let file = std::fs::File::open(root).map_err(|err| io_err(root, err))?;
    file.lock().map_err(|err| io_err(root, err))?;
    Ok(file)
}

/// The name the reaper moves `<root>/<id>` to while it decides on removal. A
/// leading dot keeps it outside [`plausible_session_id`].
pub(crate) const QUARANTINE_PREFIX: &str = ".reaping-";

/// Give a quarantined session dir its own name back: for the returning
/// session, or after an interrupted or abandoned reap. Never waits: during a
/// removal it returns the locked directory for the caller to wait on or skip.
/// Never replaces an existing `dir`. Only a directory whose marker names that
/// session is moved; any other entry under the quarantine name is left alone.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn try_restore_quarantined(dir: &Path) -> std::io::Result<Option<std::fs::File>> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    use std::io::ErrorKind::{AlreadyExists, NotFound};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let (Some(root), Some(id)) = (dir.parent(), dir.file_name().and_then(OsStr::to_str)) else {
        return Ok(None);
    };
    let held = root.join(format!("{QUARANTINE_PREFIX}{id}"));
    let mut options = std::fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY);
    let file = match options.open(&held) {
        Ok(file) => file,
        Err(err) if err.kind() == NotFound => return Ok(None),
        // A file or symlink: nothing the reaper put there.
        Err(err) if matches!(err.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP)) => {
            return Ok(None)
        }
        Err(err) => return Err(err),
    };
    if !owned_session_dir(&held, id) {
        return Ok(None);
    }
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(Some(file)),
        Err(std::fs::TryLockError::Error(err)) => return Err(err),
    }
    // Judged under the lock, about the directory the lock is held on.
    let owned = owned_session_dir(&held, id);
    let locked = file.metadata()?;
    match std::fs::symlink_metadata(&held) {
        Ok(named) if owned && (named.dev(), named.ino()) == (locked.dev(), locked.ino()) => {}
        Ok(_) => return Ok(None),
        Err(err) if err.kind() == NotFound => return Ok(None),
        Err(err) => return Err(err),
    }
    match renameat_with(CWD, &held, CWD, dir, RenameFlags::NOREPLACE).map_err(std::io::Error::from)
    {
        Err(err) if !matches!(err.kind(), NotFound | AlreadyExists) => Err(err),
        _ => Ok(None),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn try_restore_quarantined(_: &Path) -> std::io::Result<Option<std::fs::File>> {
    Ok(None)
}

fn io_err(path: &Path, source: std::io::Error) -> CreateError {
    CreateError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// A plain directory at `path`: an existing one is reused, a missing one is
/// created, and anything else (a file, a symlink) is refused. Returns true
/// only to the caller that actually created the directory.
fn ensure_dir(path: &Path) -> Result<bool, CreateError> {
    match std::fs::create_dir(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if std::fs::symlink_metadata(path)
                .map_err(|e| io_err(path, e))?
                .is_dir()
            {
                Ok(false)
            } else {
                Err(CreateError::NotADirectory(path.to_path_buf()))
            }
        }
        Err(source) => Err(io_err(path, source)),
    }
}

fn has_marker(dir: &Path, sid: &str) -> Result<bool, CreateError> {
    let marker = dir.join(MARKER);
    match std::fs::symlink_metadata(&marker) {
        Ok(_) => verify_marker(dir, sid).map(|()| true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io_err(&marker, e)),
    }
}

fn verify_marker(dir: &Path, sid: &str) -> Result<(), CreateError> {
    let recorded = marker_session(dir);
    if recorded.as_deref() == Some(sid) {
        Ok(())
    } else {
        Err(CreateError::MarkerConflict {
            dir: dir.to_path_buf(),
            recorded,
        })
    }
}

/// Publish the complete marker without replacing an entry from a manual setup.
fn write_marker(dir: &Path, sid: &str) -> Result<(), CreateError> {
    let marker = dir.join(MARKER);
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| io_err(dir, e))?;
    writeln!(tmp, "session={sid}").map_err(|e| io_err(tmp.path(), e))?;
    match tmp.persist_noclobber(&marker) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => verify_marker(dir, sid),
        Err(e) => Err(io_err(&marker, e.error)),
    }
}

/// The repo the hook reads `guards.scratchRoot` from and screens the root
/// against: `git rev-parse --show-toplevel` of `cwd`, the same call
/// `guard-destructive-generic.sh` makes, or `None` outside a Git worktree. For callers off
/// the hook's hot path; [`crate::cargo_target_guard`] uses its own
/// subprocess-free walk for the same directory.
#[must_use]
pub fn repo_root_for(cwd: &Path) -> Option<PathBuf> {
    std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|s| PathBuf::from(s.strip_suffix('\n').unwrap_or(&s)))
        .filter(|p| p.is_absolute())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const SID: &str = "aaaaaaaa-1111-2222-3333-444444444444";
    const PEER: &str = "bbbbbbbb-5555-6666-7777-888888888888";
    const NO_ROOT: Option<&OsStr> = None;
    const NO_SESSION: Option<&OsStr> = None;

    /// `create` with the default root under `home` and a repo root of its own.
    fn create_under(
        home: &Path,
        session: Option<&OsStr>,
        name: &str,
    ) -> Result<PathBuf, CreateError> {
        let repo = tempfile::tempdir().unwrap();
        create(Some(repo.path()), Some(home), NO_ROOT, session, name)
    }

    // ---- the two shape gates -----------------------------------------------

    #[test]
    fn session_id_gate_is_the_hooks_regex() {
        for ok in [SID, PEER, "abcdefgh", "a.b_c-dx", &"x".repeat(128)] {
            assert!(plausible_session_id(ok), "{ok}");
        }
        for bad in [
            "",
            "shorter",
            "abcdefg",
            ".abcdef",
            "-abcdef",
            "_abcdef",
            "a/bcdefgh",
            "a.b/cdef",
            "..",
            ".",
            "a bdefgh",
            "a\tbdefgh",
            &"x".repeat(129),
        ] {
            assert!(!plausible_session_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn name_gate_admits_one_bare_segment() {
        for ok in ["a", "cargo-target", "t.1", "x_y-z", &"n".repeat(128)] {
            assert!(valid_name(ok), "{ok}");
        }
        // Every spelling that could escape the session dir, shadow the marker,
        // or need quoting.
        for bad in [
            "",
            ".",
            "..",
            "/",
            "a/b",
            "../peer",
            "a/../b",
            ".loom-session-scratch",
            ".hidden",
            "-rf",
            "~",
            "$HOME/x",
            "a b",
            "a\tb",
            "a;b",
            "a*",
            "a\"b",
            &"n".repeat(129),
        ] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }

    // ---- lexical normalization mirrors normalize_abs_path --------------------

    #[test]
    fn lexical_normalize_mirrors_the_hook() {
        assert_eq!(lexical_normalize(Path::new("/tmp/")), Path::new("/tmp"));
        assert_eq!(lexical_normalize(Path::new("//etc//x")), Path::new("/etc/x"));
        assert_eq!(lexical_normalize(Path::new("/usr/./")), Path::new("/usr"));
        assert_eq!(lexical_normalize(Path::new("/tmp/../etc")), Path::new("/etc"));
        assert_eq!(lexical_normalize(Path::new("/a/../../../etc")), Path::new("/etc"));
        assert_eq!(lexical_normalize(Path::new("/")), Path::new("/"));
    }

    // ---- the root sanity screen ---------------------------------------------

    #[test]
    fn screen_rejects_each_unsafe_shape() {
        let home = Path::new("/home/agent");
        let repo = Path::new("/work/deep/repo");
        for (root, why) in [
            (PathBuf::new(), RootRejection::Relative),
            (PathBuf::from("relative/path"), RootRejection::Relative),
            (PathBuf::from("~/.cache/loom/session-scratch"), RootRejection::Relative),
            (PathBuf::from("/mnt/bad\0root"), RootRejection::Unprintable),
            (PathBuf::from("/mnt/bad\rroot"), RootRejection::Unprintable),
            (PathBuf::from("/mnt/bad\u{2028}root"), RootRejection::Unprintable),
            (PathBuf::from("/"), RootRejection::FilesystemRoot),
            (PathBuf::from("/home/agent"), RootRejection::Home),
            (PathBuf::from("/tmp"), RootRejection::SingleSegment),
            (PathBuf::from("/opt"), RootRejection::SingleSegment),
            // The hook's order: a one-segment ancestor is refused as a system
            // dir before the repo test is reached.
            (PathBuf::from("/work"), RootRejection::SingleSegment),
            (PathBuf::from("/work/deep/repo"), RootRejection::ContainsRepo),
            (PathBuf::from("/work/deep"), RootRejection::ContainsRepo),
        ] {
            assert_eq!(screen_root(&root, Some(home), Some(repo)), Err(why), "{root:?}");
        }
    }

    #[test]
    fn screen_admits_a_two_level_root_outside_home_and_repo() {
        let ok = Path::new("/mnt/fast-nvme/loom-scratch");
        assert_eq!(
            screen_root(ok, Some(Path::new("/home/agent")), Some(Path::new("/work/repo"))),
            Ok(ok.to_path_buf())
        );
        // A root INSIDE the repo is the repo's to judge, not the screen's.
        let inside = Path::new("/work/repo/.scratch");
        assert_eq!(
            screen_root(inside, None, Some(Path::new("/work/repo"))),
            Ok(inside.to_path_buf())
        );
    }

    // ---- root resolution: env beats config beats default ---------------------

    #[test]
    fn default_root_when_nothing_is_set() {
        let repo = tempfile::tempdir().unwrap();
        let home = Path::new("/home/agent");
        let r = resolve_root(Some(repo.path()), Some(home), None);
        assert_eq!(r.source, RootSource::Default);
        assert_eq!(r.origin, None);
        assert_eq!(r.root, Ok(default_root(home)));
    }

    #[test]
    fn config_tier_supplies_the_root_and_its_file() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".loom")).unwrap();
        let root = repo.path().join("elsewhere/scratch");
        std::fs::write(
            repo.path().join(".loom/config.json"),
            format!(r#"{{"guards":{{"scratchRoot":"{}"}}}}"#, root.display()),
        )
        .unwrap();
        let r = resolve_root(Some(repo.path()), Some(Path::new("/home/agent")), None);
        assert_eq!(r.source, RootSource::Config);
        assert_eq!(r.origin, Some(repo.path().join(".loom/config.json")));
        assert_eq!(r.root, Ok(root));
    }

    #[test]
    fn env_beats_config_and_an_empty_env_is_unset() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".loom")).unwrap();
        let cfg = PathBuf::from("/mnt/cfg/scratch");
        std::fs::write(
            repo.path().join(".loom/config.json"),
            format!(r#"{{"guards":{{"scratchRoot":"{}"}}}}"#, cfg.display()),
        )
        .unwrap();
        let env = PathBuf::from("/mnt/env/scratch");
        let r = resolve_root(Some(repo.path()), None, Some(env.as_os_str()));
        assert_eq!((r.source, r.root.clone()), (RootSource::Env, Ok(env)));

        let r = resolve_root(Some(repo.path()), None, Some(OsStr::new("")));
        assert_eq!((r.source, r.root), (RootSource::Config, Ok(cfg)));
    }

    #[test]
    fn config_values_the_hook_drops_are_dropped() {
        let repo = tempfile::tempdir().unwrap();
        let home = Path::new("/home/agent");
        std::fs::create_dir_all(repo.path().join(".loom")).unwrap();
        let put = |body: &str| {
            std::fs::write(repo.path().join(".loom/config.json"), body).unwrap();
            resolve_root(Some(repo.path()), Some(home), None)
        };
        // A non-empty string that is not absolute is used, then screened out:
        // the carve-out goes inert, exactly as in the hook.
        let r = put(r#"{"guards":{"scratchRoot":"relative/path"}}"#);
        assert_eq!(
            (r.source, r.value, r.root),
            (
                RootSource::Config,
                Some(PathBuf::from("relative/path")),
                Err(RootRejection::Relative)
            )
        );
        // A non-string is not a root at all.
        let r = put(r#"{"guards":{"scratchRoot":5}}"#);
        assert_eq!(
            (r.source, r.value, r.root),
            (RootSource::Config, None, Err(RootRejection::Relative))
        );
        // Empty and null are "unset": the default applies.
        for body in [
            r#"{"guards":{"scratchRoot":""}}"#,
            r#"{"guards":{"scratchRoot":null}}"#,
        ] {
            let r = put(body);
            assert_eq!(
                (r.source, r.root.clone()),
                (RootSource::Default, Ok(default_root(home))),
                "{body}"
            );
        }
    }

    #[test]
    fn a_configured_root_still_meets_the_screen() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".loom")).unwrap();
        std::fs::write(
            repo.path().join(".loom/config.json"),
            r#"{"guards":{"scratchRoot":"/tmp"}}"#,
        )
        .unwrap();
        let r = resolve_root(Some(repo.path()), Some(Path::new("/home/agent")), None);
        assert_eq!(r.source, RootSource::Config);
        assert_eq!(r.root, Err(RootRejection::SingleSegment));
    }

    #[test]
    fn no_home_and_no_root_is_refused_not_defaulted() {
        let repo = tempfile::tempdir().unwrap();
        let r = resolve_root(Some(repo.path()), None, None);
        assert_eq!(r.root, Err(RootRejection::NoHome));
        let r = resolve_root(Some(repo.path()), Some(Path::new("")), None);
        assert_eq!(r.root, Err(RootRejection::NoHome));
    }

    // ---- the ownership proof --------------------------------------------------

    #[test]
    fn marker_session_reads_the_hooks_line_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(marker_session(dir.path()), None);
        std::fs::write(dir.path().join(MARKER), "not a marker\n").unwrap();
        assert_eq!(marker_session(dir.path()), None);
        std::fs::write(
            dir.path().join(MARKER),
            "xsession=bbbbbbbb-5555\nsession=aaaaaaaa-1111\nsession=cccccccc\n",
        )
        .unwrap();
        assert_eq!(marker_session(dir.path()).as_deref(), Some("aaaaaaaa-1111"));
        // No trailing newline, and CRLF, both read the way `sed` reads them.
        std::fs::write(dir.path().join(MARKER), "session=aaaaaaaa-1111").unwrap();
        assert_eq!(marker_session(dir.path()).as_deref(), Some("aaaaaaaa-1111"));
        std::fs::write(dir.path().join(MARKER), "session=aaaaaaaa-1111\r\n").unwrap();
        assert_eq!(marker_session(dir.path()).as_deref(), Some("aaaaaaaa-1111\r"));
        // A symlinked or directory marker is not a marker.
        let target = dir.path().join("elsewhere");
        std::fs::write(&target, format!("session={SID}\n")).unwrap();
        std::fs::remove_file(dir.path().join(MARKER)).unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join(MARKER)).unwrap();
        assert_eq!(marker_session(dir.path()), None);
        std::fs::remove_file(dir.path().join(MARKER)).unwrap();
        std::fs::create_dir(dir.path().join(MARKER)).unwrap();
        assert_eq!(marker_session(dir.path()), None);
    }

    #[test]
    fn owned_session_dir_requires_dir_and_matching_marker() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join(SID);
        assert!(!owned_session_dir(&dir, SID));
        std::fs::create_dir_all(dir.join("child")).unwrap();
        assert!(!owned_session_dir(&dir, SID), "no marker");
        std::fs::write(dir.join(MARKER), format!("session={PEER}\n")).unwrap();
        assert!(!owned_session_dir(&dir, SID), "peer's marker");
        std::fs::write(dir.join(MARKER), format!("session={SID}\n")).unwrap();
        assert!(owned_session_dir(&dir, SID));
        assert!(!owned_session_dir(&dir, PEER), "a peer is still refused");
        assert!(!owned_session_dir(&dir, ".."), "an implausible id");
        // A symlinked session dir is refused outright, not followed.
        let link = base.path().join(PEER);
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(!owned_session_dir(&link, PEER));
    }

    // ---- create ----------------------------------------------------------------

    #[test]
    fn create_makes_the_markered_session_dir_and_the_child() {
        let home = tempfile::tempdir().unwrap();
        let child = create_under(home.path(), Some(OsStr::new(SID)), "cargo-target").unwrap();
        let dir = default_root(home.path()).join(SID);
        assert_eq!(child, dir.join("cargo-target"));
        assert!(child.is_dir());
        assert_eq!(marker_session(&dir).as_deref(), Some(SID));
        assert!(owned_session_dir(&dir, SID));
        // The temp file never lingers beside the marker.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "marker + child only");
    }

    #[test]
    fn create_is_idempotent_and_keeps_siblings() {
        let home = tempfile::tempdir().unwrap();
        let sid = Some(OsStr::new(SID));
        let first = create_under(home.path(), sid, "cargo-target").unwrap();
        std::fs::write(first.join("built.bin"), "x").unwrap();
        let again = create_under(home.path(), sid, "cargo-target").unwrap();
        assert_eq!(first, again);
        assert!(first.join("built.bin").is_file(), "existing data untouched");
        let sibling = create_under(home.path(), sid, "sibling").unwrap();
        assert_eq!(sibling, first.parent().unwrap().join("sibling"));
        assert!(first.is_dir() && sibling.is_dir());
        // Another session gets a directory of its own, never this one's.
        let theirs = create_under(home.path(), Some(OsStr::new(PEER)), "cargo-target").unwrap();
        assert_eq!(theirs, default_root(home.path()).join(PEER).join("cargo-target"));
    }

    #[test]
    fn create_under_a_configured_root() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".loom")).unwrap();
        let root = repo.path().join("elsewhere/scratch");
        std::fs::write(
            repo.path().join(".loom/config.json"),
            format!(r#"{{"guards":{{"scratchRoot":"{}"}}}}"#, root.display()),
        )
        .unwrap();
        let sid = Some(OsStr::new(SID));
        let child =
            create(Some(repo.path()), Some(Path::new("/nonexistent-home")), NO_ROOT, sid, "t")
                .unwrap();
        assert_eq!(child, root.join(SID).join("t"));
        assert!(child.is_dir());
        // And env beats it.
        let env_base = tempfile::tempdir().unwrap();
        let env_root = env_base.path().join("env-scratch");
        let child = create(Some(repo.path()), None, Some(env_root.as_os_str()), sid, "t").unwrap();
        assert_eq!(child, env_root.join(SID).join("t"));
        assert!(child.is_dir());
    }

    #[test]
    fn create_refuses_without_a_plausible_session_identity() {
        let home = tempfile::tempdir().unwrap();
        for session in [
            NO_SESSION,
            Some(OsStr::new("")),
            Some(OsStr::new("..")),
            Some(OsStr::new("short")),
        ] {
            let err = create_under(home.path(), session, "t").unwrap_err();
            assert!(matches!(err, CreateError::NoSessionIdentity), "{err}");
        }
        assert!(!home.path().join(".cache").exists(), "nothing was created");
    }

    #[test]
    fn create_refuses_an_escaping_or_marker_shaped_name() {
        let home = tempfile::tempdir().unwrap();
        for name in [
            "../peer",
            "a/b",
            "..",
            ".",
            "",
            ".loom-session-scratch",
            "-rf",
        ] {
            let err = create_under(home.path(), Some(OsStr::new(SID)), name).unwrap_err();
            assert!(matches!(err, CreateError::BadName(_)), "{name:?}: {err}");
        }
        assert!(!home.path().join(".cache").exists(), "nothing was created");
    }

    #[test]
    fn create_refuses_a_conflicting_marker_and_leaves_it_alone() {
        let home = tempfile::tempdir().unwrap();
        let dir = default_root(home.path()).join(SID);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(MARKER), format!("session={PEER}\n")).unwrap();
        std::fs::write(dir.join("precious"), "keep").unwrap();
        let err = create_under(home.path(), Some(OsStr::new(SID)), "t").unwrap_err();
        assert!(
            matches!(err, CreateError::MarkerConflict { ref recorded, .. } if recorded.as_deref() == Some(PEER)),
            "{err}"
        );
        assert!(!dir.join("t").exists());
        assert_eq!(std::fs::read_to_string(dir.join(MARKER)).unwrap(), format!("session={PEER}\n"));

        // A malformed marker is not this call's to replace either.
        std::fs::write(dir.join(MARKER), "garbage").unwrap();
        let err = create_under(home.path(), Some(OsStr::new(SID)), "t").unwrap_err();
        assert!(matches!(err, CreateError::MarkerConflict { recorded: None, .. }), "{err}");
        assert_eq!(std::fs::read_to_string(dir.join(MARKER)).unwrap(), "garbage");
    }

    #[test]
    fn create_adopts_an_unmarked_session_dir_it_must_own() {
        // `<root>/<this session's id>` is this session's by construction; a
        // directory there without a marker (a hand-made `mkdir`) gets one.
        let home = tempfile::tempdir().unwrap();
        let dir = default_root(home.path()).join(SID);
        std::fs::create_dir_all(&dir).unwrap();
        let child = create_under(home.path(), Some(OsStr::new(SID)), "t").unwrap();
        assert_eq!(child, dir.join("t"));
        assert_eq!(marker_session(&dir).as_deref(), Some(SID));
    }

    #[test]
    fn concurrent_allocations_reuse_the_winning_marker_and_child() {
        const CALLERS: usize = 8;
        let repo = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let allocate = |name: &str| {
            create(
                Some(repo.path()),
                None,
                Some(root.path().as_os_str()),
                Some(OsStr::new(SID)),
                name,
            )
        };
        // Distinct children in an unmarked session, then contenders for one new
        // child in the now-marked session.
        for shared in [false, true] {
            let start = std::sync::Barrier::new(CALLERS);
            std::thread::scope(|scope| {
                for i in 0..CALLERS {
                    let name = if shared {
                        "shared".into()
                    } else {
                        format!("child-{i}")
                    };
                    let start = &start;
                    let allocate = &allocate;
                    scope.spawn(move || {
                        start.wait();
                        assert!(allocate(&name).unwrap().is_dir());
                    });
                }
            });
        }
        let dir = root.path().join(SID);
        assert_eq!(marker_session(&dir).as_deref(), Some(SID));
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), CALLERS + 2);
    }

    #[test]
    fn marker_publication_preserves_and_checks_an_existing_winner() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(MARKER);
        for winner in [SID, PEER] {
            let contents = format!("session={winner}\nkeep this line\n");
            std::fs::write(&marker, &contents).unwrap();
            let result = write_marker(dir.path(), SID);
            if winner == SID {
                result.unwrap();
            } else {
                assert!(matches!(result, Err(CreateError::MarkerConflict { .. })));
            }
            assert_eq!(std::fs::read_to_string(&marker).unwrap(), contents);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn create_refuses_a_symlinked_session_dir_or_child() {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let dir = default_root(home.path()).join(SID);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), dir.join("t")).unwrap();
        let err = create_under(home.path(), Some(OsStr::new(SID)), "t").unwrap_err();
        assert!(matches!(err, CreateError::NotADirectory(_)), "{err}");
        assert_eq!(
            std::fs::read_dir(elsewhere.path()).unwrap().count(),
            0,
            "nothing written through the link"
        );

        let link = default_root(home.path()).join(PEER);
        std::os::unix::fs::symlink(elsewhere.path(), &link).unwrap();
        let err = create_under(home.path(), Some(OsStr::new(PEER)), "t").unwrap_err();
        assert!(matches!(err, CreateError::NotADirectory(_)), "{err}");
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }

    #[test]
    fn create_refuses_a_child_that_is_a_file() {
        let home = tempfile::tempdir().unwrap();
        let sid = Some(OsStr::new(SID));
        let child = create_under(home.path(), sid, "t").unwrap();
        std::fs::remove_dir(&child).unwrap();
        std::fs::write(&child, "not a dir").unwrap();
        let err = create_under(home.path(), sid, "t").unwrap_err();
        assert!(matches!(err, CreateError::NotADirectory(_)), "{err}");
        assert_eq!(std::fs::read_to_string(&child).unwrap(), "not a dir");
    }

    #[test]
    fn create_refuses_an_unsafe_root_and_creates_nothing() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        for (root, why) in [
            ("/tmp", RootRejection::SingleSegment),
            ("/", RootRejection::FilesystemRoot),
            ("relative", RootRejection::Relative),
        ] {
            let err = create(
                Some(repo.path()),
                Some(home.path()),
                Some(OsStr::new(root)),
                Some(OsStr::new(SID)),
                "t",
            )
            .unwrap_err();
            assert!(matches!(err, CreateError::Root(r) if r == why), "{root}: {err}");
        }
        assert!(!home.path().join(".cache").exists());
    }

    #[test]
    fn every_refusal_names_its_cause_on_stderr_shape() {
        let show = |e: CreateError| e.to_string();
        assert!(show(CreateError::NoSessionIdentity).contains(SESSION_ENV));
        assert!(show(CreateError::BadName("../x".into())).contains("../x"));
        assert!(show(CreateError::Root(RootRejection::SingleSegment)).contains(ROOT_CONFIG_KEY));
        assert!(show(CreateError::MarkerConflict {
            dir: "/d".into(),
            recorded: Some(PEER.into())
        })
        .contains(PEER));
        assert!(show(CreateError::MarkerConflict {
            dir: "/d".into(),
            recorded: None
        })
        .contains("/d"));
        assert!(show(CreateError::NotADirectory("/d".into())).contains("/d"));
    }

    #[test]
    fn repo_root_for_is_the_git_toplevel_or_none() {
        let repo = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(repo.path())
            .status()
            .unwrap()
            .success());
        let nested = repo.path().join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(repo_root_for(&nested), Some(repo.path().canonicalize().unwrap()));
        let outside = tempfile::tempdir().unwrap();
        assert_eq!(repo_root_for(outside.path()), None);
    }
}
