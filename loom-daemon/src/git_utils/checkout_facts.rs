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
//! three. Two limits: a conditional include that is not active is not listed,
//! so one that activates on a branch move is seen at [`TTL`]; and the answer
//! depends on the process environment (`GIT_DIR`, `GIT_CONFIG_*`), which no
//! stamp sees and which is constant for a running daemon.
//!
//! Lookups are keyed by the checkout as given, so two spellings of one
//! checkout hold two entries (a few `stat`s each, never a wrong answer), and
//! linked worktrees sharing a common directory keep distinct URLs.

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

const LAYOUT_ARGS: &[&str] = &[
    "rev-parse",
    "--path-format=absolute",
    "--git-common-dir",
    "--git-dir",
];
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

#[derive(Default)]
struct Cache {
    layouts: HashMap<PathBuf, Arc<Layout>>,
    origins: HashMap<PathBuf, Arc<Origin>>,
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

/// The key: `dir` as given, or anchored at the current directory when
/// relative, so a later `chdir` is a different key rather than a stale answer.
fn key(dir: &Path) -> PathBuf {
    if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| dir.to_path_buf(), |cwd| cwd.join(dir))
    }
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
    layout_as(program, dir, timeout).map(|l| l.common_dir.clone())
}

fn layout_as(program: &str, dir: &Path, timeout: Option<Duration>) -> Option<Arc<Layout>> {
    let key = key(dir);
    if let Some(hit) = live(with_cache(|c| c.layouts.get(&key).cloned())) {
        return Some(hit);
    }
    let started = Instant::now();
    // Stamped before git runs, so a change made during the lookup shows up
    // as a mismatch on the next call rather than being hidden.
    let dot_git = Watched::new(key.join(".git"));
    let out = spawn(program, dir, LAYOUT_ARGS, timeout, started)?;
    let (common_dir, git_dir) = two_paths(&out.stdout)?;
    let mut watched = vec![dot_git];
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
        c.layouts.insert(key, Arc::clone(&entry));
    });
    Some(entry)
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
    origin_as(program, dir, timeout).and_then(|o| o.url.clone())
}

fn origin_as(program: &str, dir: &Path, timeout: Option<Duration>) -> Option<Arc<Origin>> {
    let key = key(dir);
    if let Some(hit) = live(with_cache(|c| c.origins.get(&key).cloned())) {
        return Some(hit);
    }
    let started = Instant::now();
    let layout = layout_as(program, dir, timeout)?;
    let mut watched = layout.watched.clone();
    // Stamped before the URL is asked for, so an edit made while git runs is
    // a mismatch on the next call rather than being hidden.
    let listed = spawn(program, dir, CONFIG_ARGS, timeout, started)?;
    if !listed.status.success() {
        return None;
    }
    let mut files = BTreeSet::from([
        layout.common_dir.join("config"),
        layout.git_dir.join("config.worktree"),
    ]);
    let root = worktree_root(&layout, &key);
    for (file, k, value) in config_entries(&listed.stdout, &root) {
        let is_include =
            k == "include.path" || (k.starts_with("includeif.") && k.ends_with(".path"));
        if is_include {
            if let Some(target) = include_target(&file, &value) {
                files.insert(target);
            }
        }
        files.insert(file);
    }
    watched.extend(files.into_iter().map(Watched::new));
    let out = spawn(program, dir, ORIGIN_ARGS, timeout, started)?;
    let url = out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|u| !u.is_empty());
    let entry = Arc::new(Origin {
        url,
        watched,
        at: Instant::now(),
    });
    with_cache(|c| {
        remember(c);
        c.origins.insert(key, Arc::clone(&entry));
    });
    Some(entry)
}

/// Decode the two paths of one `--git-common-dir --git-dir` answer: `None`
/// unless it holds exactly two. Only the line terminators are stripped; the
/// bytes are kept raw on Unix, so a non-UTF-8 path survives intact.
fn two_paths(stdout: &[u8]) -> Option<(PathBuf, PathBuf)> {
    let mut lines = stdout
        .split(|&b| b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
        .filter(|l| !l.is_empty());
    let common = path_from_raw_bytes(lines.next()?.to_vec());
    let own = path_from_raw_bytes(lines.next()?.to_vec());
    lines.next().is_none().then_some((common, own))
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

/// Where git anchors the relative paths it prints for config files: the
/// root of the working tree it `chdir`s to before reading them. Read from
/// the layout, without another fork: a linked worktree's `gitdir` names its
/// `.git` file, a main checkout's git dir is its root's `.git`, and a bare
/// repository has no root beyond `dir`.
fn worktree_root(layout: &Layout, dir: &Path) -> PathBuf {
    if let Ok(text) = std::fs::read_to_string(layout.git_dir.join("gitdir")) {
        if let Some(root) = Path::new(text.trim()).parent() {
            return root.to_path_buf();
        }
    }
    match layout.git_dir.file_name() {
        Some(name) if name == ".git" => layout.git_dir.parent().unwrap_or(dir).to_path_buf(),
        _ => dir.to_path_buf(),
    }
}

/// The file an `include.path` / `includeIf.*.path` value names: `~/` is the
/// home directory, a relative path is relative to the including file.
fn include_target(including: &Path, value: &str) -> Option<PathBuf> {
    if let Some(rest) = value.strip_prefix("~/") {
        return std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rest));
    }
    let p = Path::new(value);
    if p.is_absolute() {
        Some(p.to_path_buf())
    } else {
        including.parent().map(|d| d.join(p))
    }
}

/// Every entry of a `git config --list --show-origin -z` answer as the file
/// it came from (absolute), its key and its value. The answer is a run of
/// `origin\0key\nvalue\0` triples, and a `file:` origin is the path git
/// opened — absolute, except from a main checkout, where git prints its own
/// files relative to the working tree root `root`. Entries from anywhere
/// else (`command line:`) are skipped: there is nothing on disk to watch.
fn config_entries(listed: &[u8], root: &Path) -> Vec<(PathBuf, String, String)> {
    let text = String::from_utf8_lossy(listed);
    let mut tokens = text.split('\0');
    let mut out = Vec::new();
    while let (Some(origin), Some(kv)) = (tokens.next(), tokens.next()) {
        let Some(path) = origin.strip_prefix("file:") else {
            continue;
        };
        let file = Path::new(path);
        let file = if file.is_absolute() {
            file.to_path_buf()
        } else {
            root.join(file)
        };
        let (key, value) = kv.split_once('\n').unwrap_or((kv, ""));
        out.push((file, key.to_string(), value.to_string()));
    }
    out
}

/// One `git -C dir …` child. `None` when it could not be run or outlived its
/// budget — the two outcomes that are not an answer, and so cache nothing.
/// A child that outlives its budget says so on stderr before it is dropped
/// (#9715).
fn spawn(
    program: &str,
    dir: &Path,
    args: &[&str],
    timeout: Option<Duration>,
    started: Instant,
) -> Option<Output> {
    #[cfg(test)]
    SPAWNS.with(|c| c.set(c.get() + 1));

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
        assert_eq!(forks, 3, "one rev-parse, one config list, one get-url");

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
        assert_eq!(forks, 2, "the config list and get-url again; the layout is still warm");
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
        let mut cache = Cache::default();
        for i in 0..SWEEP_AT {
            cache
                .layouts
                .insert(PathBuf::from(format!("/old/{i}")), layout_at(TTL * 2));
        }
        cache
            .layouts
            .insert(PathBuf::from("/live"), layout_at(Duration::ZERO));
        cache
            .origins
            .insert(PathBuf::from("/live-origin"), origin_at(Duration::ZERO));
        remember(&mut cache);
        assert_eq!(cache.layouts.len(), 1, "the expired roots are dropped");
        assert!(cache.layouts.contains_key(Path::new("/live")));
        assert_eq!(cache.origins.len(), 1, "a live entry is kept");

        for i in 0..MAX_ROOTS {
            cache
                .origins
                .insert(PathBuf::from(format!("/o/{i}")), origin_at(Duration::ZERO));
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
                (PathBuf::from("/repo/.git/config"), "core.bare".to_string(), "false".to_string()),
                (
                    PathBuf::from("/home/u/.gitconfig"),
                    "include.path".to_string(),
                    "~/inc.gitconfig".to_string()
                ),
            ]
        );
        assert_eq!(
            two_paths(b"/a/.git\n/a/.git\n"),
            Some((PathBuf::from("/a/.git"), PathBuf::from("/a/.git")))
        );
        assert_eq!(
            two_paths(b"/a/.git\r\n/b\r\n"),
            Some((PathBuf::from("/a/.git"), PathBuf::from("/b")))
        );
        assert_eq!(two_paths(b"/a/.git\n"), None, "one path is not a layout");
        assert_eq!(two_paths(b"/a\n/b\n/c\n"), None, "nor three");
    }
}
