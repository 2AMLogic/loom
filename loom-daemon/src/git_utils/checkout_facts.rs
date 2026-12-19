//! Per-checkout facts read from git, kept on file stamps (#16638).
//!
//! Two questions the daemon asks of a checkout over and over — where its
//! common git directory is, and what `origin`'s effective URL is — answered
//! from one process-wide cache keyed by checkout. An entry is reused while
//! every file its answer was derived from still `stat`s as it did, so a warm
//! lookup costs a few `stat` calls and no subprocess; the daemon was forking
//! `git remote get-url origin` about 25 times a second.
//!
//! What each answer is watched against:
//!
//! - **Layout** ([`common_dir_as`]): the checkout's `.git` (a directory's
//!   identity, the whole file for a linked worktree) and its `commondir`.
//! - **Origin URL** ([`origin_url_as`]): the layout, the common dir's
//!   `config`, the checkout's own `config.worktree`, and every config file
//!   git reported reading (`git config --list --show-origin`: system, global
//!   and includes, each included file watched whether present or not). Git
//!   applies `url.*.insteadOf` itself, so the URL is whatever `git remote
//!   get-url origin` prints, and a linked worktree answers differently from
//!   its main checkout through its own `config.worktree`.
//!
//! Git rewrites config through a lock file and a rename, so an edit moves the
//! inode even when length and mtime do not change; the stamp carries all
//! three. The layout also watches every ancestor's `.git`, so a nearer
//! checkout appearing above the lookup directory is seen; the origin watches
//! the git dir's `HEAD` (an `includeIf "onbranch:"` can activate on a branch
//! switch) and the user and system config paths whether or not they exist yet.
//! Git's output is read as raw bytes (non-UTF-8 and newline-bearing paths), a
//! failed `git` is never cached (only exit 2 from `remote get-url` means "no
//! origin"), and a bounded lookup runs on a worker so a stalled filesystem
//! costs its caller at most the budget. Limit: the answer depends on the
//! process environment (`GIT_DIR`, `GIT_CONFIG_*`), which is constant for a
//! running daemon, and other conditional includes (`gitdir:`, `hasconfig:`)
//! change only with the files already watched.
//!
//! Each lookup resolves its directory before consulting the cache. A retargeted
//! symlink follows the new checkout, and linked worktrees keep distinct URLs.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// Longest an entry is trusted regardless of its files. Every input inside
/// the tree is stamped, so this only bounds what the stamps cannot see, and
/// drops the roots of finished worktrees. A short one re-forks every root
/// that often, which is the cost this cache exists to remove: the config
/// cache's 30 s would put hundreds of `git` children back in each 10 s.
const TTL: Duration = Duration::from_secs(3600);

/// Entries at which an insert first drops the expired ones. A daemon resolves
/// on the order of a hundred workspaces plus their live worktrees.
const SWEEP_AT: usize = 256;

/// Hard ceiling: at this many roots in either map, both are emptied.
const MAX_ROOTS: usize = 4096;

const COMMON_DIR_ARGS: &[&str] = &["rev-parse", "--path-format=absolute", "--git-common-dir"];
const GIT_DIR_ARGS: &[&str] = &["rev-parse", "--path-format=absolute", "--git-dir"];
const CONFIG_ARGS: &[&str] = &["config", "--list", "--show-origin", "-z"];
const ORIGIN_ARGS: &[&str] = &["remote", "get-url", "origin"];

/// `(dev, inode, length, mtime in ns)` of one file — enough to see a
/// rewrite: git writes config through a lock file and a rename, so even a
/// same-length edit moves the inode and the mtime. A directory is reduced to
/// its identity (`dev`, `ino`, `0`, `0`): its own mtime moves on every index
/// write, which changes no answer here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_ns: i128,
}

/// The stamp of what is at `path`; `None` when nothing is.
pub(crate) fn stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    let dir = meta.is_dir();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            len: if dir { 0 } else { meta.len() },
            mtime_ns: if dir {
                0
            } else {
                i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec())
            },
        })
    }
    #[cfg(not(unix))]
    {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as i128);
        Some(FileStamp {
            dev: 0,
            ino: 0,
            len: if dir { 0 } else { meta.len() },
            mtime_ns: if dir { 0 } else { mtime_ns },
        })
    }
}

/// A path an answer depends on, and what it looked like: `None` = absent.
#[derive(Clone, PartialEq, Eq)]
struct Watched {
    path: PathBuf,
    at: Option<FileStamp>,
}

impl Watched {
    fn new(path: PathBuf) -> Self {
        let at = stamp(&path);
        Watched { path, at }
    }

    /// One `stat`: does the path still look as it did when stamped?
    fn unchanged(&self) -> bool {
        stamp(&self.path) == self.at
    }
}

/// Inputs to a cached Git config query, captured before reading its answer.
pub(crate) struct ConfigWatch {
    key: CacheKey,
    files: Vec<Watched>,
}

impl ConfigWatch {
    pub(crate) fn capture(dir: &Path, timeout: Duration) -> Option<Self> {
        let dir = dir.to_owned();
        run_within(Some(timeout), move || {
            let started = Instant::now();
            let git = Git::Ambient("git");
            let key = key(git, &dir)?;
            let layout = layout_lookup(git, &key, Some(timeout))?;
            let mut files = config_watches(git, &key.dir, &layout, Some(timeout), started)?;
            files.extend_from_slice(&layout.watched);
            Some(Self { key, files })
        })
    }

    pub(crate) fn still_valid(&self, dir: &Path) -> bool {
        key(Git::Ambient("git"), dir).as_ref() == Some(&self.key)
            && self.files.iter().all(Watched::unchanged)
    }
}

/// A cached answer and the files it came from.
trait Entry {
    fn watched(&self) -> &[Watched];
    fn at(&self) -> Instant;

    /// Still inside [`TTL`], with every watched path unchanged.
    fn still_valid(&self) -> bool {
        self.at().elapsed() < TTL && self.watched().iter().all(Watched::unchanged)
    }
}

/// Where a checkout's git directories are, both absolute.
struct Layout {
    common_dir: PathBuf,
    git_dir: PathBuf,
    watched: Vec<Watched>,
    at: Instant,
}

impl Entry for Layout {
    fn watched(&self) -> &[Watched] {
        &self.watched
    }

    fn at(&self) -> Instant {
        self.at
    }
}

/// `origin`'s effective URL: `None` when the checkout has no such remote,
/// which is an answer (asked again once the config changes), not a failure.
struct Origin {
    url: Option<String>,
    watched: Vec<Watched>,
    at: Instant,
}

impl Entry for Origin {
    fn watched(&self) -> &[Watched] {
        &self.watched
    }

    fn at(&self) -> Instant {
        self.at
    }
}

/// Ordinary callers honor repository overrides. Fleet telemetry always asks about
/// the given checkout, using its existing environment and spawn attribution.
#[derive(Clone, Copy)]
enum Git<'a> {
    Ambient(&'a str),
    Checkout { site: &'static str },
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct CacheKey {
    dir: PathBuf,
    repository_overrides: [Option<OsString>; 3],
}

#[derive(Default)]
struct Cache {
    layouts: HashMap<CacheKey, Arc<Layout>>,
    origins: HashMap<CacheKey, Arc<Origin>>,
}

static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();

/// Run `f` on the cache. Callers take references out under the lock and
/// `stat` outside it, so worker threads never serialise on either.
fn with_cache<R>(f: impl FnOnce(&mut Cache) -> R) -> R {
    let mut guard = CACHE
        .get_or_init(|| Mutex::new(Cache::default()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    f(&mut guard)
}

/// The entry, when it can still be served.
fn live<E: Entry>(entry: Option<Arc<E>>) -> Option<Arc<E>> {
    entry.filter(|e| e.still_valid())
}

/// Make room before an insert: drop what has outlived [`TTL`] once either map
/// reaches [`SWEEP_AT`], and empty both at [`MAX_ROOTS`].
fn remember(cache: &mut Cache) {
    if cache.layouts.len() >= SWEEP_AT || cache.origins.len() >= SWEEP_AT {
        cache.layouts.retain(|_, e| e.at.elapsed() < TTL);
        cache.origins.retain(|_, e| e.at.elapsed() < TTL);
    }
    if cache.layouts.len() >= MAX_ROOTS || cache.origins.len() >= MAX_ROOTS {
        cache.layouts.clear();
        cache.origins.clear();
    }
}

/// Resolve the directory on every lookup: Git cannot discover a checkout from
/// a missing directory, and follows a symlink through its physical ancestors.
fn key(git: Git<'_>, dir: &Path) -> Option<CacheKey> {
    // Git treats an empty `-C` as the current directory.
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let dir = dir.canonicalize().ok()?;
    // Both policies can use the same entry unless the ambient repository differs.
    let repository_overrides = match git {
        Git::Ambient(_) => ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"].map(git_env),
        Git::Checkout { .. } => Default::default(),
    };
    Some(CacheKey {
        dir,
        repository_overrides,
    })
}

/// The common git directory of the checkout at `dir`, as an absolute path,
/// cached. `None` when `git` cannot be run, exits non-zero (`dir` is not
/// inside a repository), outlives `timeout`, or answers with other than
/// exactly two paths. Only answers are cached: a directory that is not a
/// checkout is asked again every time, so a later `git init` is seen.
pub(crate) fn common_dir_as(
    program: &str,
    dir: &Path,
    timeout: Option<Duration>,
) -> Option<PathBuf> {
    let (program, dir) = (program.to_string(), dir.to_path_buf());
    run_within(timeout, move || {
        let git = Git::Ambient(&program);
        layout_lookup(git, &key(git, &dir)?, timeout)
    })
    .map(|l| l.common_dir.clone())
}

fn layout_lookup(git: Git<'_>, key: &CacheKey, timeout: Option<Duration>) -> Option<Arc<Layout>> {
    let dir = &key.dir;
    if let Some(hit) = live(with_cache(|c| c.layouts.get(key).cloned())) {
        return Some(hit);
    }
    let started = Instant::now();
    // Stamped before git runs, so a change made during the lookup shows up
    // as a mismatch on the next call rather than being hidden. Every ancestor's
    // `.git` is watched, not only the lookup directory's own: a nearer
    // checkout initialised between `dir` and the one found changes the answer.
    let mut watched: Vec<Watched> = key
        .dir
        .ancestors()
        .map(|a| Watched::new(a.join(".git")))
        .collect();
    watched.push(Watched::new(key.dir.clone()));
    // One path per child: with two on one stdout a newline inside a path is
    // indistinguishable from the separator (`rev-parse -z` is newer than the
    // git this runs on).
    let common_dir = one_path(git, dir, COMMON_DIR_ARGS, timeout, started)?;
    let git_dir = one_path(git, dir, GIT_DIR_ARGS, timeout, started)?;
    if git_dir != common_dir {
        watched.push(Watched::new(git_dir.join("commondir")));
    }
    let entry = Arc::new(Layout {
        common_dir,
        git_dir,
        watched,
        at: Instant::now(),
    });
    with_cache(|c| {
        remember(c);
        c.layouts.insert(key.clone(), Arc::clone(&entry));
    });
    Some(entry)
}

/// One absolute path from a successful `git rev-parse` child: only the single
/// trailing line terminator is stripped, the bytes are kept raw. `None` on a
/// failed or timed-out child, or an empty answer.
fn one_path(
    git: Git<'_>,
    dir: &Path,
    args: &[&str],
    timeout: Option<Duration>,
    started: Instant,
) -> Option<PathBuf> {
    let out = spawn(git, dir, args, timeout, started)?;
    if !out.status.success() {
        return None;
    }
    let mut bytes = out.stdout.as_slice();
    bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    (!bytes.is_empty()).then(|| path_from_raw_bytes(bytes.to_vec()))
}

/// `git remote get-url origin` in `dir`: `origin`'s effective URL, with
/// Git's `url.*.insteadOf` rewrites applied, cached per checkout (#16638).
///
/// A warm lookup runs no subprocess. The URL is asked again once any config
/// file it was read from changes (the common dir's `config`, the checkout's
/// own `config.worktree`, a system, global or included file), so a `git
/// remote set-url origin` is returned by the next call. `None` when `dir` is
/// not a checkout, `git` cannot be run, or the checkout has no `origin`.
/// Unbounded — a caller with an explicit hang ceiling uses
/// [`origin_url_bounded`].
#[must_use]
pub fn origin_url(dir: &Path) -> Option<String> {
    origin_url_as("git", dir, None)
}

/// [`origin_url`], bounded by `timeout`: `None` also when a `git` child
/// outlives it, so a caller with an explicit hang ceiling keeps that exact
/// budget across the whole lookup.
#[must_use]
pub fn origin_url_bounded(dir: &Path, timeout: Duration) -> Option<String> {
    origin_url_bounded_as("git", dir, timeout)
}

/// [`origin_url_bounded`] with the program injectable, so the timeout path is
/// testable with a stub that sleeps past a short budget.
pub(crate) fn origin_url_bounded_as(
    program: &str,
    dir: &Path,
    timeout: Duration,
) -> Option<String> {
    origin_url_as(program, dir, Some(timeout))
}

fn origin_url_as(program: &str, dir: &Path, timeout: Option<Duration>) -> Option<String> {
    let (program, dir) = (program.to_string(), dir.to_path_buf());
    run_within(timeout, move || origin_lookup(Git::Ambient(&program), &dir, timeout))
}

/// Effective origin of the given checkout, ignoring inherited repository overrides.
/// On a miss the fleet runner attributes the Git reads to the requesting site.
pub(crate) fn checkout_origin_url(
    site: &'static str,
    dir: &Path,
    timeout: Duration,
) -> Option<String> {
    let dir = dir.to_path_buf();
    run_within(Some(timeout), move || {
        origin_lookup(Git::Checkout { site }, &dir, Some(timeout))
    })
}

/// Run `f` and return its answer. With a budget, bounded callers must not be
/// held by a stalled filesystem (the `stat`s and file reads, not only the
/// `git` children), so `f` runs on a worker and the caller waits at most
/// `budget` for it: `None` when it is late. A late worker finishes, and caches,
/// on its own.
fn run_within<T: Send + 'static>(
    budget: Option<Duration>,
    f: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    let Some(budget) = budget else {
        return f();
    };
    // A worker stuck in a filesystem call cannot be cancelled. Its permit
    // stays with it after a timeout, limiting all three bounded entry points
    // together without growing a queue of retries.
    static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);
    bounded_worker(&WORKERS, budget, f)
}

fn bounded_worker<T: Send + 'static>(
    workers: &'static tokio::sync::Semaphore,
    budget: Duration,
    f: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    let started = Instant::now();
    let permit = workers.try_acquire().ok()?;
    let (tx, rx) = std::sync::mpsc::channel();
    #[cfg(test)]
    let env = GIT_ENV.with(|g| g.borrow().clone());
    std::thread::Builder::new()
        .name("checkout-facts".into())
        .spawn(move || {
            #[cfg(test)]
            GIT_ENV.with(|g| *g.borrow_mut() = env);
            let found = f();
            drop(permit);
            #[cfg(test)]
            let forks = git_spawns();
            #[cfg(not(test))]
            let forks = 0usize;
            let _ = tx.send((found, forks));
        })
        .ok()?;
    let (found, forks) = rx
        .recv_timeout(budget.saturating_sub(started.elapsed()))
        .ok()?;
    #[cfg(test)]
    SPAWNS.with(|c| c.set(c.get() + forks));
    #[cfg(not(test))]
    let _ = forks;
    found
}

fn origin_lookup(git: Git<'_>, dir: &Path, timeout: Option<Duration>) -> Option<String> {
    let started = Instant::now();
    let key = key(git, dir)?;
    if let Some(hit) = live(with_cache(|c| c.origins.get(&key).cloned())) {
        return hit.url.clone();
    }
    let dir = &key.dir;
    let layout = layout_lookup(git, &key, timeout)?;
    let watched = config_watches(git, dir, &layout, timeout, started);
    let out = spawn(git, dir, ORIGIN_ARGS, timeout, started)?;
    // Only exit 2 establishes absence. A transient fatal error is retried.
    let url = if out.status.code() == Some(2) {
        None
    } else {
        Some(url_from_output(&out)?)
    };
    if let Some(mut watched) = watched {
        watched.extend_from_slice(&layout.watched);
        let entry = Arc::new(Origin {
            url: url.clone(),
            watched,
            at: Instant::now(),
        });
        with_cache(|c| {
            remember(c);
            c.origins.insert(key, entry);
        });
    }
    url
}

/// A process about to exec cannot reuse cache discovery. Ask the same Git
/// command for its effective URL once, within the caller's deadline.
pub(crate) fn origin_url_once(program: &str, dir: &Path, budget: Duration) -> Option<String> {
    let out = spawn(Git::Ambient(program), dir, ORIGIN_ARGS, Some(budget), Instant::now())?;
    url_from_output(&out)
}

fn url_from_output(out: &Output) -> Option<String> {
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let url = text.trim();
    (!url.is_empty()).then(|| url.to_owned())
}

/// Only trust a list collected while every file that could change its
/// contents was watched. A first encounter with an include needs another
/// pass: it may have gained its own include just after Git read it.
fn config_watches(
    git: Git<'_>,
    dir: &Path,
    layout: &Layout,
    timeout: Option<Duration>,
    started: Instant,
) -> Option<Vec<Watched>> {
    let mut files = BTreeSet::from([
        layout.common_dir.join("config"),
        layout.git_dir.join("config.worktree"),
        layout.git_dir.join("HEAD"),
    ]);
    let ambient = ambient_config_files();
    files.extend(ambient.iter().filter(|p| p.is_absolute()).cloned());
    // On sustained churn return the fresh get-url answer without caching it.
    for _ in 0..3 {
        let watched: Vec<_> = files.iter().cloned().map(Watched::new).collect();
        // Git's prefix is relative to the directory it actually switched to.
        // It is empty for a bare repo or when Git stayed in the invocation
        // directory. This also handles separate git dirs and repository overrides.
        let prefix = spawn(git, dir, &["rev-parse", "--show-prefix"], timeout, started)?;
        if !prefix.status.success() {
            return None;
        }
        let bytes = prefix.stdout.strip_suffix(b"\n")?;
        let prefix = path_from_raw_bytes(bytes.to_vec());
        let root = dir.ancestors().nth(prefix.components().count())?;
        files.extend(ambient.iter().map(|p| root.join(p)));
        let listed = spawn(git, dir, CONFIG_ARGS, timeout, started)?;
        if !listed.status.success() {
            return None;
        }
        for (file, k, value) in config_entries(&listed.stdout, root) {
            if k == "include.path" || (k.starts_with("includeif.") && k.ends_with(".path")) {
                if let Some(target) = include_target(&file, &value) {
                    files.insert(target);
                }
            }
            files.insert(file);
        }
        if files.len() == watched.len() && watched.iter().all(Watched::unchanged) {
            return Some(watched);
        }
    }
    None
}

fn git_env(name: &str) -> Option<OsString> {
    #[cfg(test)]
    if let Some(v) = GIT_ENV.with(|g| {
        g.borrow()
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| OsString::from(v))
    }) {
        return Some(v);
    }
    std::env::var_os(name)
}

/// The user and system config files git may read, present or not: one that
/// does not exist yet is not listed by `config --list`, but creating it
/// changes the effective URL. Mirrors git's own lookup (`GIT_CONFIG_GLOBAL`,
/// `GIT_CONFIG_SYSTEM`, `~/.gitconfig`, `$XDG_CONFIG_HOME/git/config`).
fn ambient_config_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    match git_env("GIT_CONFIG_GLOBAL") {
        Some(g) => out.push(PathBuf::from(g)),
        None => {
            let home = git_env("HOME").map(PathBuf::from);
            if let Some(home) = &home {
                out.push(home.join(".gitconfig"));
            }
            let xdg = git_env("XDG_CONFIG_HOME")
                .filter(|x| !x.is_empty())
                .map(PathBuf::from)
                .or_else(|| home.map(|h| h.join(".config")));
            if let Some(xdg) = xdg {
                out.push(xdg.join("git/config"));
            }
        }
    }
    out.push(
        git_env("GIT_CONFIG_SYSTEM").map_or_else(|| PathBuf::from("/etc/gitconfig"), PathBuf::from),
    );
    out
}

#[cfg(unix)]
fn path_from_raw_bytes(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt as _;
    PathBuf::from(OsString::from_vec(bytes))
}

#[cfg(not(unix))]
fn path_from_raw_bytes(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(&bytes).to_string())
}

/// The file an `include.path` / `includeIf.*.path` value names: `~/` is the
/// home directory, a relative path is relative to the including file.
fn include_target(including: &Path, value: &[u8]) -> Option<PathBuf> {
    if let Some(rest) = value.strip_prefix(b"~/") {
        return git_env("HOME").map(|h| PathBuf::from(h).join(path_from_raw_bytes(rest.to_vec())));
    }
    let p = path_from_raw_bytes(value.to_vec());
    if p.is_absolute() {
        Some(p)
    } else {
        including.parent().map(|d| d.join(p))
    }
}

/// Every entry of a `git config --list --show-origin -z` answer as the file
/// it came from (absolute), its key and its raw value bytes. The answer is a
/// run of `origin\0key\nvalue\0` triples, and a `file:` origin is the path git
/// opened — absolute, except from a main checkout, where git prints its own
/// files relative to the working tree root `root`. Entries from anywhere
/// else (`command line:`) are skipped: there is nothing on disk to watch.
/// Paths are kept as raw bytes, so a non-UTF-8 file name is watched under its
/// real name.
fn config_entries(listed: &[u8], root: &Path) -> Vec<(PathBuf, String, Vec<u8>)> {
    let mut tokens = listed.split(|&b| b == 0);
    let mut out = Vec::new();
    while let (Some(origin), Some(kv)) = (tokens.next(), tokens.next()) {
        let Some(path) = origin.strip_prefix(b"file:") else {
            continue;
        };
        let file = path_from_raw_bytes(path.to_vec());
        let file = if file.is_absolute() {
            file
        } else {
            root.join(file)
        };
        let (key, value) = match kv.iter().position(|&b| b == b'\n') {
            Some(i) => (&kv[..i], &kv[i + 1..]),
            None => (kv, &kv[..0]),
        };
        out.push((file, String::from_utf8_lossy(key).into_owned(), value.to_vec()));
    }
    out
}

/// One `git -C dir …` child. `None` when it could not be run or outlived its
/// budget — the two outcomes that are not an answer, and so cache nothing.
/// A child that outlives its budget says so on stderr before it is dropped
/// (#9715).
fn spawn(
    git: Git<'_>,
    dir: &Path,
    args: &[&str],
    timeout: Option<Duration>,
    started: Instant,
) -> Option<Output> {
    #[cfg(test)]
    SPAWNS.with(|c| c.set(c.get() + 1));

    let program = match git {
        Git::Checkout { site } => {
            let remaining = timeout?.checked_sub(started.elapsed())?;
            return crate::fleet_sync::checkout_ff::git::read_output_as(site, dir, args, remaining)
                .ok();
        }
        Git::Ambient(program) => program,
    };
    let mut cmd = Command::new(program);
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .env("GIT_OPTIONAL_LOCKS", "0");
    #[cfg(test)]
    for (k, v) in GIT_ENV.with(|g| g.borrow().clone()) {
        cmd.env(k, v);
    }
    match timeout {
        None => cmd.output().ok(),
        Some(budget) => {
            let left = budget.checked_sub(started.elapsed())?;
            if left.is_zero() {
                return None;
            }
            match crate::cmd_out::run_command(cmd, left) {
                crate::cmd_out::CmdOutcome::Ran(out) => Some(out),
                crate::cmd_out::CmdOutcome::Unavailable(why) => {
                    if let crate::cmd_out::Unavailable::TimedOut { after, .. } = &why {
                        eprintln!(
                            "loom-daemon: `git {}` in {} timed out after {after:?}",
                            args.join(" "),
                            dir.display()
                        );
                    }
                    None
                }
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    /// `git` children this module spawned on the current thread.
    static SPAWNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Extra environment for this module's `git` children on the current
    /// thread (a test points `GIT_CONFIG_GLOBAL` away from the host's own).
    static GIT_ENV: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// `git` children this module has spawned on the current thread.
#[cfg(test)]
pub(crate) fn git_spawns() -> usize {
    SPAWNS.with(std::cell::Cell::get)
}

/// Environment for this module's `git` children on the current thread;
/// `&[]` restores the process environment.
#[cfg(test)]
pub(crate) fn set_test_git_env(vars: &[(&str, &str)]) {
    GIT_ENV.with(|g| {
        *g.borrow_mut() = vars
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_git_helpers::run as git;
    use serial_test::parallel;

    const URL: &str = "https://github.com/acme/app.git";

    /// This test's `git` children read no host config, like the fixture's
    /// own `git` does ([`crate::test_git_helpers`]).
    struct Isolated;

    impl Drop for Isolated {
        fn drop(&mut self) {
            set_test_git_env(&[]);
        }
    }

    fn isolated() -> Isolated {
        set_test_git_env(&[
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);
        Isolated
    }

    /// A scratch tree holding a main checkout with `origin` at [`URL`] (when
    /// `with_origin`), with one commit so it can take a linked worktree.
    fn checkout(with_origin: bool) -> tempfile::TempDir {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().join("main");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q", "--initial-branch=main"]);
        crate::test_git_helpers::configure(&root);
        git(&root, &["commit", "-q", "--allow-empty", "-m", "seed"]);
        if with_origin {
            git(&root, &["remote", "add", "origin", URL]);
        }
        tree
    }

    fn main_of(tree: &Path) -> PathBuf {
        tree.join("main")
    }

    fn linked_worktree(main: &Path) -> tempfile::TempDir {
        let wt = tempfile::tempdir().unwrap();
        git(
            main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "linked",
                wt.path().to_str().unwrap(),
            ],
        );
        wt
    }

    /// `f()` and how many `git` children it spawned on this thread.
    fn spawns_of<R>(f: impl FnOnce() -> R) -> (R, usize) {
        let before = git_spawns();
        let out = f();
        (out, git_spawns() - before)
    }

    /// A config file rewriting every `prefix` of origin's URL to `base`.
    fn instead_of(base: &str, prefix: &str) -> String {
        format!("[url \"{base}\"]\n\tinsteadOf = {prefix}\n")
    }

    /// The acceptance test of #16638: once a root's common-directory and
    /// origin lookups are warm, repeated calls spawn no `git`, bounded or not.
    #[test]
    #[parallel(loom_config_env)]
    fn a_warm_checkout_answers_the_common_dir_and_the_origin_url_without_spawning() {
        let _iso = isolated();
        let tree = checkout(true);
        let root = main_of(tree.path());
        let expected_common = root.canonicalize().unwrap().join(".git");

        let (warm, forks) = spawns_of(|| {
            (
                common_dir_as("git", &root, None),
                origin_url(&root),
                common_dir_as("git", &root, Some(Duration::from_secs(5))),
            )
        });
        assert_eq!(warm.0, Some(expected_common.clone()));
        assert_eq!(warm.1.as_deref(), Some(URL));
        assert_eq!(warm.2, Some(expected_common.clone()));
        assert_eq!(forks, 5, "two layout reads, one prefix, one config list, one get-url");

        let (again, forks) = spawns_of(|| {
            (0..5)
                .map(|_| (common_dir_as("git", &root, None), origin_url(&root)))
                .collect::<Vec<_>>()
        });
        assert_eq!(forks, 0, "a warm lookup is stat-only");
        for (common, url) in again {
            assert_eq!(common, Some(expected_common.clone()));
            assert_eq!(url.as_deref(), Some(URL));
        }
    }

    /// A `git remote set-url origin` is returned by the very next lookup.
    #[test]
    #[parallel(loom_config_env)]
    fn a_set_url_is_returned_by_the_next_lookup() {
        let _iso = isolated();
        let tree = checkout(true);
        let root = main_of(tree.path());
        assert_eq!(origin_url(&root).as_deref(), Some(URL));

        git(
            &root,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/newco/app.git",
            ],
        );

        let (url, forks) = spawns_of(|| origin_url(&root));
        assert_eq!(url.as_deref(), Some("https://github.com/newco/app.git"));
        assert_eq!(forks, 3, "the prefix, config list and get-url again; the layout is warm");
        assert_eq!(spawns_of(|| origin_url(&root)).1, 0);
    }

    /// A linked worktree shares its main checkout's answer until its own
    /// `config.worktree` says otherwise, and follows that file's edits.
    #[test]
    #[parallel(loom_config_env)]
    fn a_linked_worktree_has_its_own_url_and_follows_its_config_worktree() {
        let _iso = isolated();
        let tree = checkout(true);
        let main = main_of(tree.path());
        git(&main, &["config", "extensions.worktreeConfig", "true"]);
        let wt = linked_worktree(&main);
        let worktree = wt.path();
        let main_common = main.canonicalize().unwrap().join(".git");

        assert_eq!(common_dir_as("git", worktree, None), Some(main_common.clone()));
        assert_eq!(origin_url(worktree).as_deref(), Some(URL));
        assert_eq!(origin_url(&main).as_deref(), Some(URL));
        assert_eq!(spawns_of(|| origin_url(worktree)).1, 0);

        // The worktree's own `config.worktree` rewrites what it alone sees.
        git(
            worktree,
            &[
                "config",
                "--worktree",
                "url.git@github.com:other/.insteadOf",
                "https://github.com/acme/",
            ],
        );
        assert_eq!(origin_url(worktree).as_deref(), Some("git@github.com:other/app.git"));
        assert_eq!(origin_url(&main).as_deref(), Some(URL), "the main checkout keeps its answer");
        assert_eq!(spawns_of(|| origin_url(worktree)).1, 0);

        // A second edit to that file is seen the same way.
        git(
            worktree,
            &[
                "config",
                "--worktree",
                "--unset",
                "url.git@github.com:other/.insteadOf",
            ],
        );
        git(
            worktree,
            &[
                "config",
                "--worktree",
                "url.git@github.com:second/.insteadOf",
                "https://github.com/acme/",
            ],
        );
        assert_eq!(origin_url(worktree).as_deref(), Some("git@github.com:second/app.git"));

        // Removing the rule returns the worktree to the shared answer.
        git(
            worktree,
            &[
                "config",
                "--worktree",
                "--unset",
                "url.git@github.com:second/.insteadOf",
            ],
        );
        assert_eq!(origin_url(worktree).as_deref(), Some(URL));
    }

    /// An included file is watched whether it existed when the answer was
    /// taken or only appeared afterwards.
    #[test]
    #[parallel(loom_config_env)]
    fn an_included_config_file_is_watched_present_or_not() {
        let _iso = isolated();
        let tree = checkout(true);
        let root = main_of(tree.path());
        let inc = tree.path().join("inc.gitconfig");
        let later = tree.path().join("later.gitconfig");
        std::fs::write(&inc, "").unwrap();
        git(&root, &["config", "include.path", inc.to_str().unwrap()]);
        // `later.gitconfig` does not exist yet: git skips it and does not list it.
        git(&root, &["config", "--add", "include.path", later.to_str().unwrap()]);
        assert_eq!(origin_url(&root).as_deref(), Some(URL));

        // An edit to the empty included file moves the answer.
        std::fs::write(&inc, instead_of("git@github.com:inc/", "https://github.com/acme/"))
            .unwrap();
        assert_eq!(origin_url(&root).as_deref(), Some("git@github.com:inc/app.git"));

        // So does a file appearing where an include already pointed (its
        // longer prefix wins over `inc`'s).
        std::fs::write(&later, instead_of("git@github.com:later/", "https://github.com/acme/app"))
            .unwrap();
        assert_eq!(origin_url(&root).as_deref(), Some("git@github.com:later/.git"));
        assert_eq!(spawns_of(|| origin_url(&root)).1, 0);
    }

    /// Git prints a main checkout's own config files relative to its working
    /// tree root, so an include reached through a subdirectory lookup must be
    /// watched there, not under the subdirectory.
    #[test]
    #[parallel(loom_config_env)]
    fn a_relative_include_is_watched_through_a_subdirectory_lookup() {
        let _iso = isolated();
        let tree = checkout(true);
        let root = main_of(tree.path());
        // Relative to the including file, as git resolves it.
        std::fs::create_dir_all(root.join(".git/cfg")).unwrap();
        let inc = root.join(".git/cfg/x.gitconfig");
        std::fs::write(&inc, "").unwrap();
        git(&root, &["config", "include.path", "cfg/x.gitconfig"]);
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(origin_url(&sub).as_deref(), Some(URL));

        std::fs::write(&inc, instead_of("git@github.com:rel/", "https://github.com/acme/"))
            .unwrap();
        assert_eq!(
            origin_url(&sub).as_deref(),
            Some("git@github.com:rel/app.git"),
            "the include is watched where git reads it"
        );
    }

    /// No `origin` is an answer, asked once and again only when the config changes.
    #[test]
    #[parallel(loom_config_env)]
    fn a_checkout_without_origin_is_asked_once_until_a_remote_appears() {
        let _iso = isolated();
        let tree = checkout(false);
        let root = main_of(tree.path());
        assert_eq!(origin_url(&root), None);
        assert_eq!(spawns_of(|| origin_url(&root)).1, 0, "no origin is an answer, not a miss");

        git(&root, &["remote", "add", "origin", URL]);
        assert_eq!(origin_url(&root).as_deref(), Some(URL));
    }

    /// #9715: a `git` that hangs costs its budget and no more, and caches
    /// nothing — the next lookup with a `git` that answers spawns again.
    #[cfg(unix)]
    #[test]
    #[parallel(loom_config_env)]
    fn a_hung_git_costs_its_budget_and_no_more() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("git");
        std::fs::write(&stub, "#!/bin/sh\nexec sleep 600\n").unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = stub.to_str().unwrap();
        let budget = Duration::from_millis(300);

        let started = Instant::now();
        assert_eq!(origin_url_bounded_as(program, dir.path(), budget), None);
        assert_eq!(common_dir_as(program, dir.path(), Some(budget)), None);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the reads were not bounded: {:?}",
            started.elapsed()
        );
        let (_, forks) = spawns_of(|| origin_url(dir.path()));
        assert!(forks >= 1, "a timed-out lookup left an entry behind");
    }

    /// A directory that is not a checkout is never cached, so a later `git
    /// init` in it is seen.
    #[test]
    #[parallel(loom_config_env)]
    fn a_directory_that_is_not_a_checkout_is_asked_every_time() {
        let _iso = isolated();
        let dir = tempfile::tempdir().unwrap();
        // Hand-rolled on purpose: it must see the ambient environment the
        // helper inherits.
        let answered = Command::new("git")
            .current_dir(dir.path())
            .args(["rev-parse", "--git-common-dir"])
            .output()
            .expect("git runs");
        if answered.status.success() {
            return; // the temp dir lives inside a repository on this host; nothing to test
        }
        let (common, forks) = spawns_of(|| common_dir_as("git", dir.path(), None));
        assert_eq!(common, None);
        assert_eq!(forks, 1);
        assert_eq!(spawns_of(|| common_dir_as("git", dir.path(), None)).1, 1);
    }

    /// Nothing on disk and no fork: the bound on retained roots, on a cache
    /// of this test's own.
    #[test]
    fn the_sweep_drops_expired_roots_and_the_ceiling_empties_both_maps() {
        let layout_at = |ago: Duration| {
            Arc::new(Layout {
                common_dir: PathBuf::new(),
                git_dir: PathBuf::new(),
                watched: Vec::new(),
                at: Instant::now().checked_sub(ago).unwrap(),
            })
        };
        let origin_at = |ago: Duration| {
            Arc::new(Origin {
                url: None,
                watched: Vec::new(),
                at: Instant::now().checked_sub(ago).unwrap(),
            })
        };
        let key = |path: &str| CacheKey {
            dir: PathBuf::from(path),
            repository_overrides: Default::default(),
        };
        let mut cache = Cache::default();
        for i in 0..SWEEP_AT {
            cache
                .layouts
                .insert(key(&format!("/old/{i}")), layout_at(TTL * 2));
        }
        cache
            .layouts
            .insert(key("/live"), layout_at(Duration::ZERO));
        cache
            .origins
            .insert(key("/live-origin"), origin_at(Duration::ZERO));
        remember(&mut cache);
        assert_eq!(cache.layouts.len(), 1, "the expired roots are dropped");
        assert!(cache.layouts.contains_key(&key("/live")));
        assert_eq!(cache.origins.len(), 1, "a live entry is kept");

        for i in 0..MAX_ROOTS {
            cache
                .origins
                .insert(key(&format!("/o/{i}")), origin_at(Duration::ZERO));
        }
        remember(&mut cache);
        assert!(
            cache.layouts.is_empty() && cache.origins.is_empty(),
            "the ceiling empties both maps"
        );
    }

    #[test]
    fn config_entries_reads_every_file_and_skips_the_rest() {
        let listed = b"command line\0user.name=x\ny\0file:.git/config\0core.bare\nfalse\0file:/home/u/.gitconfig\0include.path\n~/inc.gitconfig\0";
        let entries = config_entries(listed, Path::new("/repo"));
        assert_eq!(
            entries,
            vec![
                (PathBuf::from("/repo/.git/config"), "core.bare".to_string(), b"false".to_vec()),
                (
                    PathBuf::from("/home/u/.gitconfig"),
                    "include.path".to_string(),
                    b"~/inc.gitconfig".to_vec()
                ),
            ]
        );
    }

    /// Finding 4: a config file whose name is not UTF-8 is watched under its
    /// real name, not a lossy one.
    #[cfg(unix)]
    #[test]
    fn config_entries_keeps_non_utf8_paths_raw() {
        use std::os::unix::ffi::OsStrExt as _;
        let listed = b"file:/r/\xff.cfg\0include.path\n/i/\xfe.cfg\0";
        let entries = config_entries(listed, Path::new("/repo"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0.as_os_str().as_bytes(), b"/r/\xff.cfg");
        assert_eq!(
            include_target(&entries[0].0, &entries[0].2)
                .unwrap()
                .as_os_str()
                .as_bytes(),
            b"/i/\xfe.cfg"
        );
    }

    /// Finding 1: a branch switch that activates an `includeIf onbranch:`
    /// include changes the answer.
    #[test]
    #[parallel(loom_config_env)]
    fn a_branch_switch_activating_an_onbranch_include_is_seen() {
        let _iso = isolated();
        let tree = checkout(true);
        let root = main_of(tree.path());
        let inc = tree.path().join("release.gitconfig");
        std::fs::write(&inc, instead_of("https://branch.invalid/", "https://github.com/acme/"))
            .unwrap();
        git(
            &root,
            &[
                "config",
                "includeIf.onbranch:release.path",
                inc.to_str().unwrap(),
            ],
        );
        assert_eq!(origin_url(&root).as_deref(), Some(URL));

        git(&root, &["switch", "-q", "-c", "release"]);
        assert_eq!(origin_url(&root).as_deref(), Some("https://branch.invalid/app.git"));
    }

    /// Finding 1: a global config that did not exist when the answer was
    /// taken is watched too.
    #[test]
    #[parallel(loom_config_env)]
    fn a_global_config_created_later_is_seen() {
        let _iso = Isolated;
        for relative in [false, true] {
            let tree = checkout(true);
            let root = main_of(tree.path());
            let sub = root.join("nested");
            std::fs::create_dir(&sub).unwrap();
            let filename = Path::new("absent.gitconfig");
            let global = root.join(filename);
            let setting = if relative { filename } else { &global };
            set_test_git_env(&[
                ("GIT_CONFIG_GLOBAL", setting.to_str().unwrap()),
                ("GIT_CONFIG_NOSYSTEM", "1"),
            ]);
            assert_eq!(origin_url(&sub).as_deref(), Some(URL));

            std::fs::write(&global, instead_of("git@github.com:g/", "https://github.com/acme/"))
                .unwrap();
            assert_eq!(origin_url(&sub).as_deref(), Some("git@github.com:g/app.git"));
        }
    }

    #[cfg(unix)]
    #[test]
    #[parallel(loom_config_env)]
    fn both_facts_follow_a_retargeted_lookup_symlink() {
        use std::os::unix::fs::symlink;
        let _iso = isolated();
        let a = checkout(true);
        let b = checkout(true);
        let link = a.path().join("lookup");
        for (tree, url) in [(&a, URL), (&b, "https://b.invalid/app")] {
            let root = main_of(tree.path());
            git(&root, &["remote", "set-url", "origin", url]);
            let sub = root.join("sub");
            std::fs::create_dir(&sub).unwrap();
            symlink(sub, &link).unwrap();
            assert_eq!(origin_url(&link).as_deref(), Some(url));
            assert_eq!(
                common_dir_as("git", &link, None),
                Some(root.canonicalize().unwrap().join(".git"))
            );
            std::fs::remove_file(&link).unwrap();
        }
    }

    #[test]
    #[parallel(loom_config_env)]
    fn neither_fact_survives_a_missing_lookup_directory() {
        let _iso = isolated();
        let tree = checkout(true);
        let root = main_of(tree.path());
        let sub = root.join("sub");
        std::fs::create_dir(&sub).unwrap();
        assert_eq!(origin_url(&sub).as_deref(), Some(URL));
        assert_eq!(
            common_dir_as("git", &sub, None),
            Some(root.canonicalize().unwrap().join(".git"))
        );
        std::fs::rename(&sub, root.join("moved")).unwrap();
        assert_eq!(origin_url(&sub), None);
        assert_eq!(common_dir_as("git", &sub, None), None);
    }

    #[test]
    #[parallel(loom_config_env)]
    fn a_separate_git_dir_tracks_relative_config_at_the_worktree_root() {
        let _iso = Isolated;
        let tree = tempfile::tempdir().unwrap();
        git(tree.path(), &["init", "-q", "--separate-git-dir", "metadata", "work"]);
        let root = tree.path().join("work");
        git(&root, &["remote", "add", "origin", URL]);
        let sub = root.join("nested");
        std::fs::create_dir(&sub).unwrap();
        set_test_git_env(&[
            ("GIT_CONFIG_GLOBAL", "relative.cfg"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);
        assert_eq!(origin_url(&sub).as_deref(), Some(URL));
        std::fs::write(
            root.join("relative.cfg"),
            instead_of("https://global.invalid/", "https://github.com/acme/"),
        )
        .unwrap();
        assert_eq!(origin_url(&sub).as_deref(), Some("https://global.invalid/app.git"));
    }

    #[cfg(unix)]
    #[test]
    #[parallel(loom_config_env)]
    fn an_include_added_during_discovery_is_tracked_on_the_next_edit() {
        use std::os::unix::fs::PermissionsExt;
        let _iso = isolated();
        let tree = checkout(true);
        let root = main_of(tree.path());
        // Change an already-included file just after Git lists it. Even a
        // pre-list stamp of the repository config alone cannot catch this.
        git(&root, &["config", "include.path", "../parent.cfg"]);
        std::fs::write(root.join("parent.cfg"), "").unwrap();
        let child = root.join("child.cfg");
        let rewrite = |base| instead_of(base, "https://github.com/acme/");
        std::fs::write(&child, rewrite("https://first.invalid/")).unwrap();
        let stub = tree.path().join("git-once");
        std::fs::write(
            &stub,
            r#"#!/bin/sh
if [ "$3" = config ] && [ "$4" = --list ] && [ ! -s "$2/parent.cfg" ]; then
    git "$@" || exit $?
    printf '[include]\n path = child.cfg\n' > "$2/parent.cfg"
else
    exec git "$@"
fi
"#,
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            origin_url_as(stub.to_str().unwrap(), &root, None).as_deref(),
            Some("https://first.invalid/app.git")
        );
        std::fs::write(&child, rewrite("https://second.invalid/")).unwrap();
        assert_eq!(origin_url(&root).as_deref(), Some("https://second.invalid/app.git"));
    }

    /// Finding 2: a nearer checkout appearing between the lookup directory
    /// and the one found takes over, for the common dir and the URL.
    #[test]
    #[parallel(loom_config_env)]
    fn a_nearer_checkout_appearing_above_the_lookup_directory_is_seen() {
        let _iso = isolated();
        let tree = checkout(true);
        let outer = main_of(tree.path());
        let inner = outer.join("inner");
        let sub = inner.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(
            common_dir_as("git", &sub, None),
            Some(outer.canonicalize().unwrap().join(".git"))
        );
        assert_eq!(origin_url(&sub).as_deref(), Some(URL));

        git(&inner, &["init", "-q"]);
        git(
            &inner,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/inner/app.git",
            ],
        );
        assert_eq!(
            common_dir_as("git", &sub, None),
            Some(inner.canonicalize().unwrap().join(".git"))
        );
        assert_eq!(origin_url(&sub).as_deref(), Some("https://github.com/inner/app.git"));
    }

    /// Finding 3: a failed `git` (exit 128) is not an answer, and nothing is
    /// cached for it; a missing origin (exit 2) still is.
    #[cfg(unix)]
    #[test]
    #[parallel(loom_config_env)]
    fn a_failed_git_read_is_retried_not_cached() {
        use std::os::unix::fs::PermissionsExt;
        let _iso = isolated();
        let tree = checkout(true);
        let root = main_of(tree.path());
        let dir = tempfile::tempdir().unwrap();
        let flag = dir.path().join("failed-once");
        let stub = dir.path().join("git");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\ncase \"$*\" in\n*'remote get-url'*) if [ ! -e '{f}' ]; then : > '{f}'; exit 128; fi;;\nesac\nexec git \"$@\"\n",
                f = flag.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = stub.to_str().unwrap();

        assert_eq!(origin_url_bounded_as(program, &root, Duration::from_secs(10)), None);
        assert_eq!(
            origin_url_bounded_as(program, &root, Duration::from_secs(10)).as_deref(),
            Some(URL),
            "the failure was cached"
        );

        let missing = checkout(false);
        assert_eq!(origin_url(&main_of(missing.path())), None);
        assert_eq!(spawns_of(|| origin_url(&main_of(missing.path()))).1, 0);
    }

    /// Finding 3: a failing layout command is not parsed.
    #[cfg(unix)]
    #[test]
    #[parallel(loom_config_env)]
    fn a_failing_layout_command_is_not_parsed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("git");
        std::fs::write(&stub, "#!/bin/sh\necho /bogus/.git\nexit 128\n").unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(common_dir_as(stub.to_str().unwrap(), dir.path(), None), None);
    }

    /// Finding 4: a checkout whose path holds a newline still resolves.
    #[cfg(unix)]
    #[test]
    #[parallel(loom_config_env)]
    fn a_checkout_path_with_a_newline_resolves() {
        let _iso = isolated();
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().join("a\nb");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["remote", "add", "origin", URL]);
        assert_eq!(
            common_dir_as("git", &root, None),
            Some(root.canonicalize().unwrap().join(".git"))
        );
        assert_eq!(origin_url(&root).as_deref(), Some(URL));
    }

    #[cfg(unix)]
    #[test]
    #[parallel(loom_config_env)]
    fn an_edit_to_a_non_utf8_include_changes_the_effective_origin() {
        use std::ffi::OsStr;
        use std::io::Write;
        use std::os::unix::ffi::OsStrExt;

        let _iso = isolated();
        let tree = checkout(true);
        let root = main_of(tree.path());
        let included = root.join(".git").join(OsStr::from_bytes(b"url-\xff.cfg"));
        let mut config = std::fs::OpenOptions::new()
            .append(true)
            .open(root.join(".git/config"))
            .unwrap();
        config
            .write_all(b"\n[include]\n\tpath = url-\xff.cfg\n")
            .unwrap();
        for base in ["https://first.invalid/", "https://second.invalid/"] {
            std::fs::write(&included, instead_of(base, "https://github.com/acme/")).unwrap();
            assert_eq!(origin_url(&root), Some(format!("{base}app.git")));
        }
    }

    #[test]
    #[parallel(loom_config_env)]
    fn telemetry_uses_the_requested_checkout_after_an_overridden_ambient_lookup() {
        let tree = checkout(false);
        let root = main_of(tree.path());
        let other = checkout(false);
        let other_root = main_of(other.path());
        let other_dir = other_root.join(".git");
        let expected = "https://checkout.invalid/app.git";
        let redirected = "https://other.invalid/app.git";
        git(&root, &["remote", "add", "origin", expected]);
        git(&other_root, &["remote", "add", "origin", redirected]);

        set_test_git_env(&[
            ("GIT_DIR", other_dir.to_str().unwrap()),
            ("GIT_WORK_TREE", other_root.to_str().unwrap()),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);
        let _iso = Isolated;

        assert_eq!(origin_url(&root).as_deref(), Some(redirected));
        let timeout = Duration::from_secs(5);
        assert_eq!(checkout_origin_url("prompt_tree", &root, timeout).as_deref(), Some(expected));
        let (again, forks) = spawns_of(|| checkout_origin_url("external_change", &root, timeout));
        assert_eq!(again.as_deref(), Some(expected));
        assert_eq!(forks, 0);
        assert_eq!(origin_url(&root).as_deref(), Some(redirected));
        git(&root, &["remote", "set-url", "origin", "https://new.invalid/app.git"]);
        assert_eq!(
            checkout_origin_url("prompt_tree", &root, timeout).as_deref(),
            Some("https://new.invalid/app.git")
        );
    }

    #[test]
    fn timed_out_workers_keep_their_slots_until_the_blocked_operation_finishes() {
        use std::sync::mpsc;
        static SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let (release, blocked) = mpsc::channel::<()>();
        let (finished, done) = mpsc::channel();
        let first = bounded_worker(&SLOT, Duration::from_millis(20), move || {
            blocked.recv().unwrap();
            finished.send(()).unwrap();
            Some(1)
        });
        assert_eq!(first, None);
        for _ in 0..8 {
            assert_eq!(bounded_worker(&SLOT, Duration::from_secs(1), || Some(2)), None);
        }
        release.send(()).unwrap();
        done.recv_timeout(Duration::from_secs(5)).unwrap();
        let start = Instant::now();
        while SLOT.available_permits() == 0 {
            assert!(start.elapsed() < Duration::from_secs(5), "worker retained its slot");
            std::thread::yield_now();
        }
        assert_eq!(bounded_worker(&SLOT, Duration::from_secs(1), || Some(3)), Some(3));
    }

    /// Keep a config read open on a FIFO until after the public bounded
    /// lookup has returned. Dropping the writer also releases a regressed reader.
    #[cfg(unix)]
    #[test]
    #[parallel(loom_config_env)]
    fn a_blocked_config_read_costs_the_caller_only_its_budget() {
        use std::fs::OpenOptions;
        use std::os::unix::fs::OpenOptionsExt;
        use std::sync::mpsc;
        let tree = checkout(true);
        let root = main_of(tree.path());
        let fifo = root.join("blocked-config");
        git(&root, &["config", "include.path", "../blocked-config"]);
        assert!(Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());

        let budget = Duration::from_secs(1);
        let (tx, rx) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let _iso = isolated();
                let started = Instant::now();
                let url = origin_url_bounded(&root, budget);
                tx.send((url, started.elapsed())).unwrap();
            });
            let started = Instant::now();
            let writer = loop {
                match OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo)
                {
                    Ok(writer) => break writer,
                    Err(e)
                        if e.raw_os_error() == Some(libc::ENXIO)
                            && started.elapsed() < Duration::from_secs(5) =>
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => panic!("config reader failed to arrive: {e}"),
                }
            };
            let result = rx.recv_timeout(Duration::from_secs(3));
            drop(writer);
            let (url, elapsed) = result.expect("the caller waited for the stalled filesystem");
            assert_eq!(url, None);
            assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        });
    }
}
