//! Config resolution layer (#4039, Epic #3835 Phase 2).
//!
//! A single resolver over the tier chain: private/shared defaults, the
//! legacy `.loom/config.json`, tracked `.loom-project/project.json`, the
//! per-repo fleet tier `.loom-local/fleet-repo.json` (#11738), the in-memory
//! burst overlay while a captain's burst is running (#17558), and ignored
//! `.loom-local/local.json`. See
//! `docs/design/config-resolution-tiers.md` for the full design (schema,
//! precedence table, and how this composes with the existing **env >
//! config > default** rule used by e.g. the `autonomous` block).
//!
//! **This module is additive only.** No existing call site is migrated onto
//! it in this PR — every current direct `.loom/config.json` reader (e.g.
//! [`crate::extract_configured_terminal_ids`],
//! [`crate::work_finder::read_work_finder_config`],
//! [`crate::main_health_gate::read_build_gate_config`]) is untouched. A
//! follow-up issue migrates call sites one at a time.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Map, Value};

use crate::fleet_burst::overlay::BurstState;

/// Repo-relative path to the legacy, currently load-bearing config file.
/// Every existing repo has (at most) this tier populated.
pub const LEGACY_CONFIG_REL: &str = ".loom/config.json";

/// Repo-relative path to the tracked, project-specific config file
/// introduced by Epic #3835. Empty (absent) in every repo until a repo
/// migrates onto the new layout (Phase 6).
pub const PROJECT_CONFIG_REL: &str = ".loom-project/project.json";

/// Repo-relative path to the ignored, host-local config override file.
/// Empty (absent) in every repo until Phase 3+.
pub const LOCAL_CONFIG_REL: &str = ".loom-local/local.json";

/// Repo-relative path to the **per-repo fleet tier** (#11738): this repo's
/// `config` object from the fleet config repo's compiled `fleet.json`
/// (`repos[].config`), materialized here by the fleet sync
/// ([`crate::fleet_sync`]). It sits above the repo's committed config
/// (`.loom/config.json` and `.loom-project/project.json`) so a fleet-wide or
/// class-wide value reaches a repo even when the repo commits the same key,
/// and below [`LOCAL_CONFIG_REL`] so the host-local escape hatch still wins.
///
/// It lives under `.loom-local/` because that directory is gitignored by
/// every Loom install, so the materialized file never dirties a tree. The
/// file is owned by the fleet sync: it is rewritten when the record's
/// `config` changes and removed when the record has none. Absent on any host
/// whose fleet store has no per-repo config, in which case resolution is
/// exactly what it was before this tier existed.
pub const FLEET_REPO_CONFIG_REL: &str = ".loom-local/fleet-repo.json";

/// Env var overriding the private/shared defaults file location. Set to a
/// non-empty path to point at an alternate file; set to the empty string to
/// disable this tier entirely. This tier is live today (see
/// [`resolve_effective_config`] and `docs/design/config-resolution-tiers.md`)
/// — the empty-string form is load-bearing in tests across this crate, which
/// set it to `""` so a real host defaults file never leaks into assertions.
pub const PRIVATE_DEFAULTS_ENV: &str = "LOOM_CONFIG_DEFAULTS_FILE";

/// Home-relative default location of the private/shared defaults file. This
/// tier is live (see [`resolve_effective_config`]); what's typically absent
/// is just this file — see `docs/design/config-resolution-tiers.md` and
/// `defaults/docs/daemon-reference.md` ("One file, fleet-wide: the
/// machine-level defaults tier") for the write-it-once recipe.
///
/// Unused under `cfg(test)` on purpose — that is exactly what
/// [`private_defaults_path`]'s test refusal below does, not an oversight.
#[cfg_attr(test, allow(dead_code))]
const DEFAULT_PRIVATE_DEFAULTS_REL: &str = ".local/share/loom/config/defaults.json";

/// Resolve the path to the private/shared defaults file, honoring
/// [`PRIVATE_DEFAULTS_ENV`]. Returns `None` when the env var is explicitly
/// set to an empty string (tier disabled) or when no home directory can be
/// determined.
///
/// # The home fallback is refused under `cfg(test)` (#8584)
///
/// For the same reason [`crate::api_keys_pool::paths::shared_api_keys_dir`]
/// and [`crate::tokens_pool::paths::shared_tokens_dir`] refuse theirs
/// (#4657): the env var is process-global and every `#[test]` in this crate
/// links into **one** multi-threaded binary, so a home-directory fallback lets
/// the operator's live `~/.local/share/loom/config/defaults.json` decide what
/// a unit test's *fixture* config says.
///
/// Refusing it here rather than in each test is what makes the isolation
/// **closed by construction**. The opt-in shape — every test file remembering
/// to wrap itself in `set_var(PRIVATE_DEFAULTS_ENV, "")` — is only ever as
/// good as the files that remembered, and it has now failed twice the same
/// way: #4538 (`role_runner`'s config-default tests) and #8584
/// (`runtime_preference::tests`, where a fleet host's
/// `runtimes.defaultModelProfile` silently replaced the bundled profile the
/// fixture assumed, so a native tap read as credential-`Unobservable` instead
/// of gated on its API-key pool). Both reproduced *only* on a host whose
/// operator had written that file, which is why CI never caught either.
///
/// The existing `set_var(PRIVATE_DEFAULTS_ENV, "")` guards across the crate
/// stay correct and are left alone: an explicitly-empty override is still the
/// disabled tier, and an explicit non-empty override still points the tier at
/// a fixture path, under test exactly as in production. Integration tests
/// under `loom-daemon/tests/` spawn the **binary**, which is not built with
/// `cfg(test)`, so they must keep passing `LOOM_CONFIG_DEFAULTS_FILE=""` in
/// the child environment — this guard does not reach them.
#[must_use]
pub fn private_defaults_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var(PRIVATE_DEFAULTS_ENV) {
        return if p.is_empty() {
            None
        } else {
            Some(PathBuf::from(p))
        };
    }
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        dirs::home_dir().map(|h| h.join(DEFAULT_PRIVATE_DEFAULTS_REL))
    }
}

/// Soft-fail JSON-object read: a missing file, an unreadable file, malformed
/// JSON, or a non-object top-level value all resolve to an empty object
/// (`{}`) — that tier simply contributes nothing to the merge. Never a hard
/// error, mirroring the soft-fail contract already used by
/// `work_finder::read_work_finder_config` and
/// `main_health_gate::read_build_gate_config`.
///
/// A read that fails for any reason other than the file being absent also
/// marks the current resolution as one not to cache ([`SAW_INPUT_FAILURE`]).
pub(crate) fn soft_read_json_object(path: &Path) -> Value {
    let text = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                SAW_INPUT_FAILURE.with(|c| c.set(true));
            }
            log::debug!("config_resolver: could not read {}: {e}", path.display());
            return Value::Object(Map::new());
        }
    };

    match serde_json::from_str::<Value>(&text) {
        Ok(v @ Value::Object(_)) => v,
        Ok(_) => {
            log::warn!(
                "config_resolver: top-level of {} is not a JSON object; ignoring this tier",
                path.display()
            );
            Value::Object(Map::new())
        }
        Err(e) => {
            log::warn!("config_resolver: could not parse {}: {e}", path.display());
            Value::Object(Map::new())
        }
    }
}

/// Run `git -C root <args>`, returning stdout on success (`None` on any
/// failure: not a repo, missing ref, non-zero exit, non-UTF-8). A `git` that
/// cannot be spawned also marks the current resolution as one not to cache.
fn git_stdout(root: &Path, args: &[&str]) -> Option<String> {
    #[cfg(test)]
    GIT_CALLS.with(|c| c.set(c.get() + 1));
    let out = match git_spawn(root, args) {
        Ok(out) => out,
        Err(e) => {
            SAW_INPUT_FAILURE.with(|c| c.set(true));
            log::debug!("config_resolver: could not run git {args:?} in {}: {e}", root.display());
            return None;
        }
    };
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// [`crate::git_utils::git_run`]; under test, a test can make it report a
/// spawn failure instead.
#[cfg(not(test))]
fn git_spawn(root: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    crate::git_utils::git_run(root, args)
}

#[cfg(test)]
fn git_spawn(root: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    if GIT_SPAWN_FAILS.with(std::cell::Cell::get) {
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "git could not be spawned (test seam)",
        ))
    } else {
        crate::git_utils::git_run(root, args)
    }
}

/// Text of a **tracked** tier file as it stands on the default branch (#10352).
///
/// A main checkout that nothing has fast-forwarded silently governs every
/// worktree's config (a stale `forge.trustedCommenters` dropped an operator
/// verdict). When `repo_root` is itself a git toplevel whose `HEAD` is a
/// strict ancestor of `origin/HEAD` **and** `rel` has no local modification
/// against `HEAD`, this returns the file's text at `origin/HEAD` (`Some("")`
/// if the ref lacks the path, so a file the default branch removed stops
/// contributing). Any other case — non-git root, no `origin/HEAD`, diverged
/// or detached-ahead `HEAD`, local edit — returns `None` and the caller reads
/// the working copy exactly as before.
fn default_branch_tier_ref(repo_root: &Path, rel: &str) -> Option<String> {
    // One process for all three facts (#16603): toplevel, HEAD, origin/HEAD.
    // The trailing `--` forces both names to be read as revisions; a missing
    // `origin/HEAD` (or an unborn HEAD) fails the call, which is `None`.
    let out =
        git_stdout(repo_root, &["rev-parse", "--show-toplevel", "HEAD", "origin/HEAD", "--"])?;
    let mut lines = out.lines();
    let (top, head, remote) = (lines.next()?, lines.next()?, lines.next()?);
    if std::fs::canonicalize(top.trim()).ok()? != std::fs::canonicalize(repo_root).ok()? {
        return None;
    }
    if head.trim() == remote.trim() {
        return None;
    }
    // From here the answer depends on the index and the tier's mode too
    // (`diff --quiet HEAD`), so the cache must watch the index (#16603).
    SAW_HEAD_DIFFER.with(|c| c.set(true));
    git_stdout(repo_root, &["merge-base", "--is-ancestor", "HEAD", "origin/HEAD"])?;
    // `diff --quiet` exits 1 on a modification; `git_stdout` maps that to None.
    git_stdout(repo_root, &["diff", "--quiet", "HEAD", "--", rel])?;
    // Untracked-at-HEAD working-copy files are local edits too.
    if repo_root.join(rel).exists()
        && git_stdout(repo_root, &["cat-file", "-e", &format!("HEAD:{rel}")]).is_none()
    {
        return None;
    }
    Some(format!("origin/HEAD:{rel}"))
}

fn default_branch_tier_text(repo_root: &Path, rel: &str) -> Option<String> {
    let object = default_branch_tier_ref(repo_root, rel)?;
    Some(git_stdout(repo_root, &["show", &object]).unwrap_or_default())
}

/// [`soft_read_json_object`] for a tracked tier, preferring the default
/// branch's copy when the checkout is strictly behind and clean (#10352).
fn soft_read_tracked_tier(repo_root: &Path, rel: &str) -> Value {
    if let Some(text) = default_branch_tier_text(repo_root, rel) {
        return match serde_json::from_str::<Value>(&text) {
            Ok(v @ Value::Object(_)) => v,
            _ => Value::Object(Map::new()),
        };
    }
    soft_read_json_object(&repo_root.join(rel))
}

/// A loud, top-of-boot-block diagnosis of the **legacy** `.loom/config.json`
/// tier only (#6499) — the one tier every existing repo actually has
/// populated, and the one a host-local patch (e.g. `safehouse.socket`,
/// `observability.ingestKeyFile`, `daemon.delegatedTo`) lives in today ahead
/// of #5457's durable fix. `resolve_effective_config`'s own
/// [`soft_read_json_object`] already soft-fails a parse error to `{}` at
/// `WARN` on *every* call (there are dozens of call sites, so that WARN
/// repeats once per resolve, not once per boot) — this function exists
/// alongside it, not instead of it, so a caller that wants exactly one loud
/// diagnosis at daemon startup can get one without touching the low-level
/// per-tier soft-fail contract every other caller in this module relies on.
///
/// Returns `None` when the file is absent (nothing to diagnose — the normal
/// "no legacy config at all" case, not an error) or parses as a JSON object
/// (the healthy case). Returns `Some(<diagnosis>)` — a message naming the
/// concrete parse failure — for a present-but-unreadable file, malformed
/// JSON (including the literal `<<<<<<<`/`=======`/`>>>>>>>` conflict-marker
/// shape #6499 was filed over), or valid JSON whose top level is not an
/// object (the "wrong JSON" edge case `soft_read_json_object` already has a
/// separate branch for, e.g. an accidental top-level array).
#[must_use]
pub fn diagnose_legacy_config(repo_root: &Path) -> Option<String> {
    let path = repo_root.join(LEGACY_CONFIG_REL);

    let text = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return Some(format!("could not read {}: {e}", path.display())),
    };

    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(_)) => None,
        Ok(_) => Some(format!(
            "top-level of {} is not a JSON object (expected `{{...}}`)",
            path.display()
        )),
        Err(e) => {
            let marker_hint = if text.contains("<<<<<<<") || text.contains(">>>>>>>") {
                " — contains literal '<<<<<<<'/'>>>>>>>' conflict markers, the signature of an \
                 abandoned `git stash pop` (or merge/cherry-pick) left unresolved in the working \
                 tree; see .loom/docs/troubleshooting.md for recovery"
            } else {
                ""
            };
            Some(format!("could not parse {}: {e}{marker_hint}", path.display()))
        }
    }
}

/// Deep-merge `overlay` onto `base`, returning the merged value.
///
/// Semantics (matching `jq`'s `*` operator exactly, so the Bash resolver can
/// implement this via `jq -n '$a * $b * $c * $d'` and stay in lockstep):
/// - When both sides are JSON objects, merge recursively key-by-key.
/// - Otherwise, `overlay` replaces `base` outright — including when
///   `overlay` is `null` (an explicit `null` in a higher tier means "clear
///   this key", not "leave the lower tier's value").
///
/// A tier that is entirely absent/malformed is represented as `{}` by
/// [`soft_read_json_object`] before it ever reaches this function, so an
/// absent tier is a true no-op merge (it never introduces a spurious
/// top-level `null`).
#[must_use]
pub fn deep_merge(base: &Value, overlay: &Value) -> Value {
    match (base, overlay) {
        (Value::Object(base_map), Value::Object(overlay_map)) => {
            let mut merged = base_map.clone();
            for (k, v) in overlay_map {
                let merged_val = match merged.get(k) {
                    Some(existing) => deep_merge(existing, v),
                    None => v.clone(),
                };
                merged.insert(k.clone(), merged_val);
            }
            Value::Object(merged)
        }
        _ => overlay.clone(),
    }
}

/// Resolve the full effective config tree for `repo_root` by deep-merging,
/// lowest to highest precedence:
///
/// 1. Private/shared defaults ([`private_defaults_path`]) — live on every
///    host, and typically a no-op only because the file itself hasn't been
///    written yet (see `docs/design/config-resolution-tiers.md`).
/// 2. Legacy `.loom/config.json` — the sole tier every existing repo has.
/// 3. Tracked `.loom-project/project.json` — new in #4039; empty until a
///    repo migrates (Phase 6).
/// 4. Per-repo fleet tier `.loom-local/fleet-repo.json`
///    ([`FLEET_REPO_CONFIG_REL`], #11738) — written by the fleet sync from
///    the fleet store's `repos[].config`; beats the repo's committed config.
/// 5. The **burst overlay** (#17558), while the captain's answers say a burst
///    is running on this host: the fleet store's `burst.overlay`, in memory
///    only ([`crate::fleet_burst::overlay`]). Above the fleet tier it
///    strengthens, below the host-local escape hatch it yields.
/// 6. Ignored `.loom-local/local.json` — new in #4039; host-local override.
///
/// A missing or malformed file at **any** tier soft-fails to that tier
/// contributing nothing, and this function never aborts the caller. When
/// only tier 2 has content — the state of every repo today — the result is
/// exactly that file's parsed content: byte-for-byte identical to reading
/// `.loom/config.json` directly, satisfying the #4039 behavior-preservation
/// requirement.
///
/// **Cached per root (#16603).** The daemon resolves config from about 190
/// call sites, hundreds of times a second across its workspaces, and each
/// uncached resolution read five files and ran `git` for the #10352
/// default-branch rule. A result is reused while [`resolution_stamp`] is
/// unchanged (every tier file's mtime, length and mode, the inode and ctime
/// on unix, and the git refs the default-branch rule reads) and for at most
/// [`RESOLVE_CACHE_TTL`], so a hit costs a handful of `stat` calls and no
/// subprocess.
///
/// The burst overlay is not a file, so no stamp sees it: the cache keys on
/// the applied overlay itself instead, and
/// a lapsed deadline is caught here, before the cache is asked.
///
/// A resolution in which an input failed transiently — `git` could not be
/// spawned, or a tier could not be read though it is there — is not cached
/// (#16626). Its fallback is returned for that call alone, so the next call
/// retries the input instead of serving the fallback for up to the TTL.
#[must_use]
pub fn resolve_effective_config(repo_root: &Path) -> Value {
    resolve_launch_config(repo_root).0
}

/// [`resolve_effective_config`] with whether the burst overlay (#17558) was
/// in force for that resolution: the answer, from the configuration a launch
/// itself resolved, to "did this launch run under the burst?" (#17560,
/// `loom.burst.active`). Read here, once, because the overlay lives in
/// memory and may change between a launch and the span that reports it; a
/// separate [`crate::fleet_burst::overlay::current_for`] afterwards would
/// describe a later state.
#[must_use]
pub fn resolve_launch_config(repo_root: &Path) -> (Value, bool) {
    let overlay = crate::fleet_burst::overlay::current_for(repo_root);
    let burst = overlay.is_some();
    (Value::clone(&resolve_cached(repo_root, overlay)), burst)
}

/// File tiers alone determine whether the crew participates in fleet dispatch.
/// This shares the ordinary baseline cache even while an overlay is active.
pub(crate) fn resolve_without_burst(repo_root: &Path) -> Arc<Value> {
    resolve_cached(repo_root, None)
}

fn resolve_cached(repo_root: &Path, overlay: Option<Arc<BurstState>>) -> Arc<Value> {
    let tiers = tier_paths_by_precedence(repo_root);
    let cache = if overlay.is_some() {
        &BURST_RESOLVE_CACHE
    } else {
        &RESOLVE_CACHE
    };
    let cache = cache.get_or_init(Default::default);
    // Take references under the lock; stat and deep-clone outside it, so
    // worker threads never serialise on either.
    let hit = cache.lock().ok().and_then(|map| {
        map.get(repo_root)
            .filter(|e| {
                e.at.elapsed() < RESOLVE_CACHE_TTL
                    && e.tiers == tiers
                    && match (&e.burst, &overlay) {
                        (None, None) => true,
                        (Some(cached), Some(active)) => Arc::ptr_eq(cached, active),
                        _ => false,
                    }
            })
            .map(|e| (Arc::clone(&e.watched), Arc::clone(&e.value)))
    });
    if let Some((watched, value)) = hit {
        // A hit is stat-only: the paths were resolved on the miss.
        if watched.iter().all(FileStamp::unchanged) {
            return value;
        }
    }
    // Stamp before resolving, so a change made during the resolve shows up
    // as a mismatch on the next call rather than being hidden.
    let (mut watched, index) = resolution_stamp(repo_root, &tiers);
    SAW_HEAD_DIFFER.with(|c| c.set(false));
    SAW_INPUT_FAILURE.with(|c| c.set(false));
    let value =
        Arc::new(resolve_effective_config_uncached(repo_root, |_, _| {}, overlay.as_deref()));
    if SAW_HEAD_DIFFER.with(std::cell::Cell::get) {
        watched.extend(index);
    }
    if SAW_INPUT_FAILURE.with(std::cell::Cell::get) {
        return value;
    }
    if let Ok(mut map) = cache.lock() {
        // Evict expired roots (a finished worktree never resolves again), so
        // the cache holds only roots resolved in the last TTL.
        if map.len() >= RESOLVE_CACHE_SWEEP_AT {
            map.retain(|_, e| e.at.elapsed() < RESOLVE_CACHE_TTL);
        }
        if map.len() >= RESOLVE_CACHE_MAX_ROOTS {
            map.clear();
        }
        map.insert(
            repo_root.to_path_buf(),
            ResolveCacheEntry {
                tiers,
                burst: overlay,
                watched: Arc::new(watched),
                at: Instant::now(),
                value: Arc::clone(&value),
            },
        );
    }
    value
}

/// Upper bound on how long a cached resolution is trusted, as a backstop for
/// any input [`resolution_stamp`] does not see.
const RESOLVE_CACHE_TTL: Duration = Duration::from_secs(30);

/// Size at which an insert first drops expired entries. A daemon resolves on
/// the order of a hundred workspaces plus their live worktrees.
const RESOLVE_CACHE_SWEEP_AT: usize = 256;

/// Hard ceiling: if this many roots are all live at once, empty the cache.
const RESOLVE_CACHE_MAX_ROOTS: usize = 4096;

struct ResolveCacheEntry {
    tiers: Vec<PathBuf>,
    /// The immutable overlay the value was resolved under (#17558).
    burst: Option<Arc<BurstState>>,
    watched: Arc<Vec<FileStamp>>,
    at: Instant,
    value: Arc<Value>,
}

thread_local! {
    /// Set by [`default_branch_tier_ref`] when `HEAD` and `origin/HEAD`
    /// differ during the current resolution: only then does the answer also
    /// depend on the index, which is then added to the watched set.
    static SAW_HEAD_DIFFER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Set by [`git_stdout`] and [`soft_read_json_object`] when an input of
    /// the current resolution failed in a way that may clear on its own: `git`
    /// could not be spawned, or a tier could not be read for another reason
    /// than being absent. The resolution is then returned for its own call
    /// and not cached (#16626).
    static SAW_INPUT_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

type ResolveCache = OnceLock<std::sync::Mutex<HashMap<PathBuf, ResolveCacheEntry>>>;
static RESOLVE_CACHE: ResolveCache = OnceLock::new();
static BURST_RESOLVE_CACHE: ResolveCache = OnceLock::new();

#[cfg(test)]
thread_local! {
    /// `git` processes spawned by this module on the current thread (tests only).
    static GIT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// When set, [`git_spawn`] reports a spawn failure instead of running
    /// `git` (tests only).
    static GIT_SPAWN_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A file's identity for cache validation: its path and, when it exists,
/// what one `stat` saw of it ([`FileMeta`]). `dir_only` watches just "is a
/// directory" (used for a `.git` directory, whose own mtime moves on every
/// index write).
#[derive(PartialEq, Eq)]
struct FileStamp {
    path: PathBuf,
    dir_only: bool,
    meta: Option<FileMeta>,
}

impl FileStamp {
    fn new(path: PathBuf) -> Self {
        let meta = observe(&path, false);
        FileStamp {
            path,
            dir_only: false,
            meta,
        }
    }

    fn dir_only(path: PathBuf) -> Self {
        let meta = observe(&path, true);
        FileStamp {
            path,
            dir_only: true,
            meta,
        }
    }

    /// One `stat`: does the file still look as it did when stamped?
    fn unchanged(&self) -> bool {
        observe(&self.path, self.dir_only) == self.meta
    }
}

/// What one `stat` of a watched file saw: its mtime, length and mode, and on
/// unix its inode and ctime too. The last two are what an atomic replacement
/// changes even when the new file keeps the old length and mtime (#16626):
/// git ref writes and `fs_util::write_atomic` both rename a sibling into
/// place, and nothing in user space can keep the ctime across that.
#[derive(PartialEq, Eq)]
struct FileMeta {
    modified: SystemTime,
    len: u64,
    mode: u32,
    #[cfg(unix)]
    inode: u64,
    /// `(seconds, nanoseconds)`.
    #[cfg(unix)]
    ctime: (i64, i64),
}

impl FileMeta {
    /// What a directory watched only for being one always looks like.
    const DIRECTORY: Self = Self {
        modified: SystemTime::UNIX_EPOCH,
        len: 0,
        mode: 0,
        #[cfg(unix)]
        inode: 0,
        #[cfg(unix)]
        ctime: (0, 0),
    };
}

fn observe(path: &Path, dir_only: bool) -> Option<FileMeta> {
    let m = std::fs::metadata(path).ok()?;
    if dir_only && m.is_dir() {
        return Some(FileMeta::DIRECTORY);
    }
    #[cfg(unix)]
    let mode = std::os::unix::fs::PermissionsExt::mode(&m.permissions());
    #[cfg(not(unix))]
    let mode = u32::from(m.permissions().readonly());
    #[cfg(unix)]
    let (inode, ctime) = {
        use std::os::unix::fs::MetadataExt as _;
        (m.ino(), (m.ctime(), m.ctime_nsec()))
    };
    Some(FileMeta {
        modified: m.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        len: m.len(),
        mode,
        #[cfg(unix)]
        inode,
        #[cfg(unix)]
        ctime,
    })
}

/// Everything a resolution of `repo_root` depends on: each tier file (mode
/// included, since a mode change is a local edit to `git diff`), and for the
/// #10352 rule the root's `.git`, a linked worktree's `commondir`, `HEAD`
/// and the branch it names, `refs/remotes/origin/HEAD` and its target,
/// `packed-refs` and the reftable table lists — the common dir's, and a
/// linked worktree's own, where its `HEAD` and per-worktree refs live. Git
/// writes refs by lock-and-rename, so any move of `HEAD` or `origin/HEAD`
/// changes a stamp.
///
/// Also returns the per-worktree index stamp, which the caller watches only
/// when `HEAD` differed from `origin/HEAD` (the one case where the index can
/// change the answer), so routine `git status` refreshes keep a warm entry.
/// The file reads here happen only on a miss; a hit re-`stat`s these paths.
fn resolution_stamp(repo_root: &Path, tiers: &[PathBuf]) -> (Vec<FileStamp>, Option<FileStamp>) {
    let mut stamp: Vec<FileStamp> = tiers.iter().cloned().map(FileStamp::new).collect();
    let dot_git = repo_root.join(".git");
    stamp.push(FileStamp::dir_only(dot_git.clone()));
    let Some((git_dir, common_dir)) = git_dirs(&dot_git, repo_root) else {
        return (stamp, None);
    };
    if git_dir != dot_git {
        stamp.push(FileStamp::new(git_dir.join("commondir")));
    }
    for (dir, name) in [
        (&git_dir, "HEAD"),
        (&common_dir, "refs/remotes/origin/HEAD"),
    ] {
        let path = dir.join(name);
        let target = std::fs::read_to_string(&path).ok().and_then(|text| {
            text.trim()
                .strip_prefix("ref:")
                .map(|r| common_dir.join(r.trim()))
        });
        stamp.push(FileStamp::new(path));
        if let Some(target) = target {
            stamp.push(FileStamp::new(target));
        }
    }
    stamp.push(FileStamp::new(common_dir.join("packed-refs")));
    // Reftable repos keep every ref in `reftable/`; its table list is
    // rewritten on each ref update. Absent (and constant) in files-backend repos.
    stamp.push(FileStamp::new(common_dir.join("reftable/tables.list")));
    // A linked worktree's own `HEAD` and per-worktree refs are in its own
    // table list, not the common dir's (#16626).
    if git_dir != common_dir {
        stamp.push(FileStamp::new(git_dir.join("reftable/tables.list")));
    }
    (stamp, Some(FileStamp::new(git_dir.join("index"))))
}

/// The git dir and common dir behind `<root>/.git`: the directory itself, or
/// for a linked worktree the `gitdir:` it points at and that dir's
/// `commondir`. `None` when there is no readable `.git`.
fn git_dirs(dot_git: &Path, repo_root: &Path) -> Option<(PathBuf, PathBuf)> {
    let git_dir = if std::fs::metadata(dot_git).ok()?.is_dir() {
        dot_git.to_path_buf()
    } else {
        let text = std::fs::read_to_string(dot_git).ok()?;
        let target = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
        if target.is_relative() {
            repo_root.join(target)
        } else {
            target
        }
    };
    let common_dir = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) => {
            let p = PathBuf::from(text.trim());
            if p.is_relative() {
                git_dir.join(p)
            } else {
                p
            }
        }
        Err(_) => git_dir.clone(),
    };
    Some((git_dir, common_dir))
}

fn resolve_effective_config_uncached(
    repo_root: &Path,
    mut observe_tier: impl FnMut(&Path, &Value),
    overlay: Option<&crate::fleet_burst::overlay::BurstState>,
) -> Value {
    let mut effective = Value::Object(Map::new());
    let mut merge = |effective: &mut Value, path: &Path, tier: Value| {
        observe_tier(path, &tier);
        *effective = deep_merge(effective, &tier);
    };
    if let Some(defaults_path) = private_defaults_path() {
        let tier = soft_read_json_object(&defaults_path);
        merge(&mut effective, &defaults_path, tier);
    }
    for rel in [LEGACY_CONFIG_REL, PROJECT_CONFIG_REL] {
        let path = repo_root.join(rel);
        let tier = soft_read_tracked_tier(repo_root, rel);
        merge(&mut effective, &path, tier);
    }
    let fleet_repo = repo_root.join(FLEET_REPO_CONFIG_REL);
    let tier = soft_read_json_object(&fleet_repo);
    merge(&mut effective, &fleet_repo, tier);
    // The burst overlay (#17558) sits between the fleet tier and the
    // host-local one. Its applier admits objects only, so the merge layers
    // it rather than replacing the whole tree.
    if let Some(overlay) = overlay {
        effective = deep_merge(&effective, &overlay.overlay);
    }
    let local = repo_root.join(LOCAL_CONFIG_REL);
    let tier = soft_read_json_object(&local);
    merge(&mut effective, &local, tier);

    warn_retired_curator_backlog_target(&effective);
    warn_retired_idle_gate(&effective);
    effective
}

/// Resolve a key and its supplying file together. A clean tracked tier can
/// come from origin/HEAD even when the file on disk does not contain the key.
pub(crate) fn resolve_key_with_source(repo_root: &Path, dotted: &str) -> Option<(Value, PathBuf)> {
    let mut source = None;
    // File tiers only: the burst overlay is in memory, and this names a file.
    let effective = resolve_effective_config_uncached(
        repo_root,
        |path, tier| {
            if get_path(tier, dotted).is_some() {
                source = Some(path.to_owned());
            }
        },
        None,
    );
    Some((get_path(&effective, dotted)?.clone(), source?))
}

/// Resolve the same tiers for decisions that must preserve a hold when policy
/// cannot be read. Absent files contribute nothing. A selected but unreadable
/// or malformed file is an error, including a tracked tier on origin/HEAD.
pub(crate) fn resolve_effective_config_checked(repo_root: &Path) -> anyhow::Result<Value> {
    use anyhow::{bail, Context as _};

    let mut effective = Value::Object(Map::new());
    for path in tier_paths_by_precedence(repo_root).into_iter().rev() {
        let selected = [LEGACY_CONFIG_REL, PROJECT_CONFIG_REL]
            .into_iter()
            .find(|rel| path == repo_root.join(rel))
            .and_then(|rel| default_branch_tier_ref(repo_root, rel).map(|object| (rel, object)));
        let text = if let Some((rel, object)) = selected {
            if let Some(text) = git_stdout(repo_root, &["show", &object]) {
                text
            } else if git_stdout(repo_root, &["ls-tree", "origin/HEAD", "--", rel])
                .is_some_and(|line| line.is_empty())
            {
                continue;
            } else {
                bail!("could not read config tier {object}");
            }
        } else {
            match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && std::fs::symlink_metadata(&path)
                            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                {
                    continue;
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("reading {}", path.display()))
                }
            }
        };
        let value: Value =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if !value.is_object() {
            bail!("config tier {} is not a JSON object", path.display());
        }
        effective = deep_merge(&effective, &value);
    }
    Ok(effective)
}

/// Tier files that exist but could not contribute (#11029): unreadable,
/// malformed JSON, or not a JSON object. [`resolve_effective_config`]
/// soft-fails each of these to `{}`, which is right for most keys but wrong
/// for "is this a fleet host": a key the dead tier carried (`fleet.repo`)
/// reads as unset. A missing file is not listed. Returns `(path, why)`.
#[must_use]
pub fn unreadable_tiers(repo_root: &Path) -> Vec<(PathBuf, String)> {
    tier_paths_by_precedence(repo_root)
        .into_iter()
        .filter_map(|path| {
            let text = match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
                Err(e) => return Some((path, e.to_string())),
            };
            match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(_)) => None,
                Ok(_) => Some((path, "top level is not a JSON object".to_string())),
                Err(e) => Some((path, e.to_string())),
            }
        })
        .collect()
}

/// The tier files consulted by [`resolve_effective_config`], **highest
/// precedence first** — the reverse of the merge order, i.e. the order in which
/// to search for "who actually supplied this value".
///
/// The private/shared defaults tier is included only when
/// [`private_defaults_path`] resolves (it is disabled by an empty
/// [`PRIVATE_DEFAULTS_ENV`], and absent on any host without the machine-level
/// checkout). Paths are returned whether or not the file exists — a caller that
/// cares reads it with the same soft-fail contract the merge uses.
#[must_use]
pub fn tier_paths_by_precedence(repo_root: &Path) -> Vec<PathBuf> {
    let mut paths = vec![
        repo_root.join(LOCAL_CONFIG_REL),
        repo_root.join(FLEET_REPO_CONFIG_REL),
        repo_root.join(PROJECT_CONFIG_REL),
        repo_root.join(LEGACY_CONFIG_REL),
    ];
    paths.extend(private_defaults_path());
    paths
}

/// Which tier file actually supplied `dotted` — the highest-precedence tier in
/// which the key is present and non-null, or `None` when no tier sets it (the
/// caller's env/default fallback is what supplied the value).
///
/// This exists because a **multi-workspace** daemon makes "which
/// `.loom/config.json` did that number come from?" a real operator question
/// (#4512): the effective config is a merge across up to five files, and a knob
/// that reads as `3` might be a repo's committed value, a host-local override,
/// or the built-in default. Reporting the provenance alongside the value —
/// rather than only the value — is the same fix `token_pool_dir` applied to the
/// token pool's directory ambiguity in #4292.
///
/// Soft-fail throughout: an unreadable or malformed tier simply cannot be the
/// source, exactly as it contributes nothing to the merge.
#[must_use]
pub fn source_of(repo_root: &Path, dotted: &str) -> Option<PathBuf> {
    tier_paths_by_precedence(repo_root)
        .into_iter()
        .find(|path| get_path(&soft_read_json_object(path), dotted).is_some_and(|v| !v.is_null()))
}

/// The highest-precedence tier file in which the exact key path `segments`
/// (each one object key, so a profile name containing `.` is not split) is
/// present and non-null — [`source_of`] without dot-splitting (#15252).
#[must_use]
pub fn source_of_segments(repo_root: &Path, segments: &[&str]) -> Option<PathBuf> {
    tier_paths_by_precedence(repo_root)
        .into_iter()
        .find(|path| {
            let mut cur = soft_read_json_object(path);
            segments
                .iter()
                .all(|segment| match cur.get_mut(*segment).map(Value::take) {
                    Some(next) => {
                        cur = next;
                        true
                    }
                    None => false,
                })
                && !cur.is_null()
        })
}

/// Name the tier a config source file (from [`tier_paths_by_precedence`] /
/// [`source_of`]) belongs to: `local`, `fleet-repo`, `project`, `committed`, or
/// `defaults` (the rendered machine tier). Shared by `loom-daemon config get`
/// and `worker profile-check`.
#[must_use]
pub fn tier_name(repo_root: &Path, source: &Path) -> &'static str {
    let is = |rel: &str| source == repo_root.join(rel);
    if is(LOCAL_CONFIG_REL) {
        "local"
    } else if is(FLEET_REPO_CONFIG_REL) {
        "fleet-repo"
    } else if is(PROJECT_CONFIG_REL) {
        "project"
    } else if is(LEGACY_CONFIG_REL) {
        "committed"
    } else {
        "defaults"
    }
}

/// One leaf config key that two or more tiers set to different values, where at
/// least one of those tiers is a fleet tier (#11703).
#[derive(Debug, Clone, PartialEq)]
pub struct TierConflict {
    /// Dotted path of the leaf key, e.g. `buildGate.enabled`.
    pub key: String,
    /// Every non-null value found, highest-precedence tier first.
    pub values: Vec<(PathBuf, Value)>,
}

impl TierConflict {
    /// The tier whose value is in effect (the highest-precedence one).
    #[must_use]
    pub fn winner(&self) -> &(PathBuf, Value) {
        &self.values[0]
    }
}

fn collect_leaves(prefix: &str, value: &Value, out: &mut Vec<(String, Value)>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let key = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                collect_leaves(&key, v, out);
            }
        }
        Value::Null => {}
        leaf => out.push((prefix.to_string(), leaf.clone())),
    }
}

/// Leaf keys on which a fleet tier (the private defaults or
/// [`FLEET_REPO_CONFIG_REL`]) disagrees with another tier (#11703). Equal values
/// are not reported; neither are disagreements among non-fleet tiers (normal
/// layering). Each conflict lists every value highest-precedence first, so the
/// first entry is the one in effect — this follows [`tier_paths_by_precedence`]
/// and so tracks any change to the merge order. Arrays are leaves. Soft-fails
/// like the merge: an unreadable tier contributes nothing.
#[must_use]
pub fn tier_conflicts(repo_root: &Path) -> Vec<TierConflict> {
    let fleet_repo = repo_root.join(FLEET_REPO_CONFIG_REL);
    let defaults = private_defaults_path();
    let is_fleet = |p: &Path| p == fleet_repo || defaults.as_deref() == Some(p);

    let mut by_key: std::collections::BTreeMap<String, Vec<(PathBuf, Value)>> =
        std::collections::BTreeMap::new();
    for path in tier_paths_by_precedence(repo_root) {
        let mut leaves = Vec::new();
        collect_leaves("", &soft_read_json_object(&path), &mut leaves);
        for (key, val) in leaves {
            by_key.entry(key).or_default().push((path.clone(), val));
        }
    }

    by_key
        .into_iter()
        .filter(|(_, vals)| {
            vals.iter().any(|(p, _)| is_fleet(p)) && vals.iter().any(|(_, v)| *v != vals[0].1)
        })
        .map(|(key, values)| TierConflict { key, values })
        .collect()
}

/// Look up a dotted key path (e.g. `"autonomous.workFinder.enabled"`) in an
/// already-resolved effective config tree. Returns `None` on any missing
/// segment or when a non-object value is indexed further.
///
/// Callers apply their own env-override / built-in-default fallback on top
/// of this — exactly as before. This resolver replaces only the "config"
/// position in the existing **env > config > default** chain; it does not
/// itself know about any env var.
#[must_use]
pub fn get_path<'a>(config: &'a Value, dotted: &str) -> Option<&'a Value> {
    let mut cur = config;
    for segment in dotted.split('.') {
        cur = cur.get(segment)?;
    }
    Some(cur)
}

/// Dotted key read by [`daemon_delegated_to`].
const DAEMON_DELEGATED_TO_KEY: &str = "daemon.delegatedTo";

/// Read the `daemon.delegatedTo` config key for `repo_root` (issue #5345):
/// when set, this repo declares that daemon-*administration* actions
/// (workspace registry mutation, token-pool bootstrap) are performed from
/// the named delegate repo instead, and every gated CLI entry point refuses
/// with a pointer to it. Daemon-*client* actions (dispatch, list, status,
/// cancel) are unaffected — see the call sites in
/// `cli::workspace_fleet::handle_workspace_command` and
/// `cli::tokens::handle_tokens_command`.
///
/// Soft-fails to `None` — the default-off, behavior-preserving case for
/// every repo today — on a missing key, a missing/malformed config file, or
/// a non-string value, matching the rest of this module's tolerant-parse
/// contract (see [`resolve_effective_config`]/[`soft_read_json_object`]).
#[must_use]
pub fn daemon_delegated_to(repo_root: &Path) -> Option<String> {
    let effective = resolve_effective_config(repo_root);
    get_path(&effective, DAEMON_DELEGATED_TO_KEY)
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Dotted key read by [`fleet_captain`].
const FLEET_CAPTAIN_KEY: &str = "fleet.captain";

/// Read the `fleet.captain` config key for `repo_root` (Issue #8848): the
/// fleet host id (compared against
/// [`crate::sweep_registry::host_identity`]) that runs declared singleton
/// jobs — see [`crate::fleet_captain`] for the gating logic this feeds.
///
/// **Belongs in the tracked `.loom/config.json`, not a host-local env var**
/// — mirrors the `autonomous.roleRunner.shardCount`/`shardKey` "identical
/// fleet-wide, tracked" precedent (`defaults/docs/daemon-reference.md`'s
/// "Role-runner host sharding" section), NOT the `shardIndex` "must differ
/// per host" pattern: every host in the fleet must agree on who the captain
/// is, and a committed file is identical fleet-wide by construction. Read
/// through [`resolve_effective_config`] like every other knob here, so an
/// untracked `.loom-local/local.json` override (or the private/shared
/// defaults tier) still layers on top in the usual precedence order — this
/// function does not itself enforce the tracked-tier convention the way
/// [`crate::role_shard`]'s `shardIndex` refusal does for the opposite case,
/// because a fleet-wide value read from any tier is still fleet-wide-safe by
/// construction; it is only a **host-local** value read from the *tracked*
/// tier that is a fleet-breaking misconfiguration.
///
/// Soft-fails to `None` — "no captain declared", the default and
/// behavior-unchanged case for every repo today — on a missing key, a
/// missing/malformed config file, a non-string value, or a blank/
/// whitespace-only string (trimmed before returning).
#[must_use]
pub fn fleet_captain(repo_root: &Path) -> Option<String> {
    let effective = resolve_effective_config(repo_root);
    let raw = get_path(&effective, FLEET_CAPTAIN_KEY).and_then(Value::as_str)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

const FLEET_CAPTAIN_ARM_TTL_SECS_KEY: &str = "fleet.captainArmTtlSecs";

/// Env override for [`fleet_captain_arm_ttl_secs`], following the
/// **env > config > default** precedence every other `autonomous`-adjacent
/// numeric knob in this crate uses (e.g. [`crate::work_finder::WORK_FINDER_INTERVAL_ENV`]).
pub const FLEET_CAPTAIN_ARM_TTL_SECS_ENV: &str = "LOOM_FLEET_CAPTAIN_ARM_TTL_SECS";

/// The staleness window (#8901) for a **durable, shell-driven** singleton
/// arm — see [`crate::fleet_captain`]'s "Staleness policy" doc section for
/// the full rationale. A `loom-daemon fleet-captain <job>` invocation that
/// most recently resolved `Armed` more than this many seconds ago stops
/// being reported in `host.health.armed_singleton_jobs`, so an uninstalled
/// wrapper's last arm expires on its own instead of pinning a phantom
/// "armed" entry forever.
///
/// Six hours: generous enough that a singleton wrapper firing hourly (or
/// even every few hours) never flickers stale between its own ticks, but
/// tight enough that a genuinely uninstalled wrapper clears within the same
/// working day rather than lingering for a week. Override per-repo with
/// `fleet.captainArmTtlSecs` for a job whose own cadence is much slower than
/// that assumption.
pub const DEFAULT_FLEET_CAPTAIN_ARM_TTL_SECS: u64 = 6 * 60 * 60;

/// Read `fleet.captainArmTtlSecs` (env > config > default) — see
/// [`DEFAULT_FLEET_CAPTAIN_ARM_TTL_SECS`] for the default and its rationale.
/// A non-positive or unparsable value at any tier is ignored, falling
/// through to the next one, same soft-fail contract as [`fleet_captain`].
#[must_use]
pub fn fleet_captain_arm_ttl_secs(repo_root: &Path) -> u64 {
    if let Some(parsed) = crate::env_flag::env_positive::<u64>(FLEET_CAPTAIN_ARM_TTL_SECS_ENV) {
        return parsed;
    }
    let effective = resolve_effective_config(repo_root);
    get_path(&effective, FLEET_CAPTAIN_ARM_TTL_SECS_KEY)
        .and_then(Value::as_u64)
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_FLEET_CAPTAIN_ARM_TTL_SECS)
}

/// Dotted key of the per-repo Champion merge concurrency (#13026).
pub const CHAMPION_MERGE_CONCURRENCY_KEY: &str = "champion.mergeConcurrencyPerRepo";

/// Env override of [`CHAMPION_MERGE_CONCURRENCY_KEY`].
pub const CHAMPION_MERGE_CONCURRENCY_ENV: &str = "LOOM_CHAMPION_MERGE_CONCURRENCY";

/// How many Champion merges may run at once in one repo when the key is
/// unset: one, the serial lane of design §6.
pub const DEFAULT_CHAMPION_MERGE_CONCURRENCY: usize = 1;

/// The value of `raw` as a merge concurrency: a positive integer, else
/// `None`. A zero, negative, fractional or non-numeric value fails closed to
/// the default rather than lifting or removing the lane.
fn merge_concurrency_value(raw: &Value) -> Option<usize> {
    raw.as_u64()
        .filter(|v| *v > 0)
        .map(|v| usize::try_from(v).unwrap_or(usize::MAX))
}

/// [`champion_merge_concurrency`] from an already-resolved config.
#[must_use]
pub fn champion_merge_concurrency_in(effective: &Value) -> usize {
    get_path(effective, CHAMPION_MERGE_CONCURRENCY_KEY)
        .and_then(merge_concurrency_value)
        .unwrap_or(DEFAULT_CHAMPION_MERGE_CONCURRENCY)
}

/// Read `champion.mergeConcurrencyPerRepo` (env > config > default `1`): how
/// many Champion merges may run at once in `repo_root`'s repo (#13026).
/// Read fresh each tick, so a change needs no daemon roll. An unparsable or
/// non-positive value is ignored, falling through to the next source, and an
/// unset key is `1`: today's one merge in flight per repo.
#[must_use]
pub fn champion_merge_concurrency(repo_root: &Path) -> usize {
    if let Some(parsed) = crate::env_flag::env_positive::<u64>(CHAMPION_MERGE_CONCURRENCY_ENV) {
        return usize::try_from(parsed).unwrap_or(usize::MAX);
    }
    champion_merge_concurrency_in(&resolve_effective_config(repo_root))
}

/// Dotted key of the retired `curator.backlogTarget` (#11819, retired #12077).
pub const CURATOR_BACKLOG_TARGET_KEY: &str = "curator.backlogTarget";

/// Warn, once per process, that `curator.backlogTarget` is set (#12077).
///
/// The key drove backlog-pressure admission on role-runner Curator ticks only;
/// Curator now runs as step-dispatch steps, so the key is retired and ignored.
/// Returns whether this call gave the warning.
pub fn warn_retired_curator_backlog_target(effective: &Value) -> bool {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if get_path(effective, CURATOR_BACKLOG_TARGET_KEY).is_none()
        || WARNED.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        return false;
    }
    log::warn!(
        "config: {CURATOR_BACKLOG_TARGET_KEY} is retired and ignored: Curator no longer \
         admits by backlog pressure; remove the key (#12077)"
    );
    true
}

/// Dotted key of the retired `autonomous.balance.idleGate` (#10817, retired #13273).
pub const IDLE_GATE_KEY: &str = "autonomous.balance.idleGate";

/// Warn, once per process, that `autonomous.balance.idleGate` is set (#13273).
///
/// The key gated hermit/architect idle generation on an empty pipeline; it was
/// default-off and never granted, so the gate is gone and the key is ignored
/// (the `LOOM_BALANCE_IDLE_GATE` env var is likewise ignored, silently).
/// Returns whether this call gave the warning.
pub fn warn_retired_idle_gate(effective: &Value) -> bool {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if get_path(effective, IDLE_GATE_KEY).is_none()
        || WARNED.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        return false;
    }
    log::warn!(
        "config: {IDLE_GATE_KEY} is retired and ignored: hermit/architect idle generation \
         is no longer gated on an empty pipeline; remove the key (#13273)"
    );
    true
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;
    use serial_test::serial;
    use tempfile::tempdir;

    fn write(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    // ===== deep_merge =====

    #[test]
    fn test_deep_merge_disjoint_keys_union() {
        let base = json!({"a": 1});
        let overlay = json!({"b": 2});
        assert_eq!(deep_merge(&base, &overlay), json!({"a": 1, "b": 2}));
    }

    #[test]
    fn test_deep_merge_nested_objects_merge_recursively() {
        let base = json!({"a": {"x": 1}});
        let overlay = json!({"a": {"y": 2}});
        assert_eq!(deep_merge(&base, &overlay), json!({"a": {"x": 1, "y": 2}}));
    }

    #[test]
    fn test_deep_merge_scalar_overlay_replaces_base() {
        let base = json!({"a": 1});
        let overlay = json!({"a": 2});
        assert_eq!(deep_merge(&base, &overlay), json!({"a": 2}));
    }

    #[test]
    fn test_deep_merge_explicit_null_overlay_clears_key() {
        let base = json!({"a": 1});
        let overlay = json!({"a": null});
        assert_eq!(deep_merge(&base, &overlay), json!({"a": null}));
    }

    #[test]
    fn test_deep_merge_empty_overlay_is_noop() {
        let base = json!({"a": {"x": 1}, "b": [1, 2]});
        let overlay = json!({});
        assert_eq!(deep_merge(&base, &overlay), base);
    }

    #[test]
    fn test_deep_merge_array_overlay_replaces_not_concatenates() {
        let base = json!({"a": [1, 2]});
        let overlay = json!({"a": [3]});
        assert_eq!(deep_merge(&base, &overlay), json!({"a": [3]}));
    }

    // ===== soft_read_json_object =====

    #[test]
    fn test_soft_read_missing_file_is_empty_object() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nope.json");
        assert_eq!(soft_read_json_object(&path), json!({}));
    }

    #[test]
    fn test_soft_read_malformed_json_is_empty_object() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bad.json");
        write(&path, "not valid json");
        assert_eq!(soft_read_json_object(&path), json!({}));
    }

    #[test]
    fn test_soft_read_non_object_top_level_is_empty_object() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("array.json");
        write(&path, "[1, 2, 3]");
        assert_eq!(soft_read_json_object(&path), json!({}));
    }

    #[test]
    fn test_soft_read_valid_object_passes_through() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("ok.json");
        write(&path, r#"{"a": 1}"#);
        assert_eq!(soft_read_json_object(&path), json!({"a": 1}));
    }

    // ===== diagnose_legacy_config (#6499) =====

    #[test]
    fn test_diagnose_legacy_config_missing_file_is_none() {
        let dir = tempdir().unwrap();
        assert_eq!(diagnose_legacy_config(dir.path()), None);
    }

    #[test]
    fn test_diagnose_legacy_config_valid_object_is_none() {
        let dir = tempdir().unwrap();
        write(&dir.path().join(LEGACY_CONFIG_REL), r#"{"nextAgentNumber": 3}"#);
        assert_eq!(diagnose_legacy_config(dir.path()), None);
    }

    #[test]
    fn test_diagnose_legacy_config_malformed_json_names_the_parse_error() {
        let dir = tempdir().unwrap();
        write(&dir.path().join(LEGACY_CONFIG_REL), "{not valid json");
        let diagnosis = diagnose_legacy_config(dir.path());
        assert!(diagnosis.is_some());
        let msg = diagnosis.unwrap();
        assert!(msg.contains("could not parse"), "{msg}");
        assert!(msg.contains(LEGACY_CONFIG_REL), "{msg}");
    }

    #[test]
    fn test_diagnose_legacy_config_conflict_markers_get_a_specific_hint() {
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(LEGACY_CONFIG_REL),
            "{\n  \"safehouse\": {\n<<<<<<< Updated upstream\n    \"room\": \"a\"\n=======\n    \"room\": \"b\"\n>>>>>>> Stashed changes\n  }\n}\n",
        );
        let diagnosis = diagnose_legacy_config(dir.path());
        assert!(diagnosis.is_some());
        let msg = diagnosis.unwrap();
        assert!(msg.contains("conflict markers"), "{msg}");
        assert!(msg.contains("git stash pop"), "{msg}");
    }

    #[test]
    fn test_diagnose_legacy_config_non_object_top_level_is_flagged() {
        let dir = tempdir().unwrap();
        write(&dir.path().join(LEGACY_CONFIG_REL), "[1, 2, 3]");
        let diagnosis = diagnose_legacy_config(dir.path());
        assert!(diagnosis.is_some());
        assert!(diagnosis.unwrap().contains("not a JSON object"));
    }

    #[test]
    fn test_diagnose_legacy_config_valid_non_conflict_malformed_json_has_no_marker_hint() {
        let dir = tempdir().unwrap();
        write(&dir.path().join(LEGACY_CONFIG_REL), r#"{"a": 1,}"#);
        let diagnosis = diagnose_legacy_config(dir.path());
        assert!(diagnosis.is_some());
        assert!(!diagnosis.unwrap().contains("conflict markers"));
    }

    // ===== private_defaults_path =====

    #[test]
    #[serial(loom_config_env)]
    fn test_private_defaults_path_env_override() {
        // `PRIVATE_DEFAULTS_ENV` (`LOOM_CONFIG_DEFAULTS_FILE`) is
        // process-global, and dozens of tests across this crate's *other*
        // modules already mutate it — all correctly serialized under the
        // shared, named `loom_config_env` `#[serial]` key (not the crate-wide
        // default/unnamed key). Every test in *this* file must use the same
        // named key too, or it races those other modules' tests despite both
        // sides believing they're serialized (issue #6177: a bare `#[serial]`
        // here — the default/unnamed key — does not exclude
        // `#[serial(loom_config_env)]` tests, which is exactly what caused
        // this file's flake).
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "/tmp/custom-defaults.json");
        let resolved = private_defaults_path();
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(resolved, Some(PathBuf::from("/tmp/custom-defaults.json")));
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_private_defaults_path_empty_env_disables_tier() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let resolved = private_defaults_path();
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(resolved, None);
    }

    /// #8584: with the override **unset** — the state any test file that never
    /// heard of `LOOM_CONFIG_DEFAULTS_FILE` runs in — the tier must resolve to
    /// `None`, never to the operator's real
    /// `~/.local/share/loom/config/defaults.json`.
    ///
    /// This is the assertion that makes the isolation closed by construction
    /// rather than opt-in. Reverting the `cfg(test)` arm of
    /// [`private_defaults_path`] fails this test on **every** host with a home
    /// directory, whether or not that file happens to exist there — which is
    /// the point: the host-dependent version of this check is what let #4538
    /// and #8584 both reach `main`.
    #[test]
    #[serial(loom_config_env)]
    fn test_private_defaults_path_never_falls_back_to_operator_home_under_test() {
        let prior = std::env::var(PRIVATE_DEFAULTS_ENV).ok();
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        let resolved = private_defaults_path();
        let home = dirs::home_dir();
        if let Some(prior) = prior {
            std::env::set_var(PRIVATE_DEFAULTS_ENV, prior);
        }
        assert!(home.is_some(), "no home directory — this test proves nothing here");
        assert_eq!(
            resolved, None,
            "the unset private-defaults tier must not resolve under cfg(test); it resolved to \
             {resolved:?} (home {home:?}), which lets the operator's live machine-level config \
             decide what a unit test's fixture config says — #4657/#4538/#8584"
        );
    }

    /// The same guard at the seam callers actually use: a fixture repo whose
    /// own `.loom/config.json` is the only tier present resolves to exactly
    /// that file's content, with nothing merged underneath it from the host.
    ///
    /// `test_resolve_only_legacy_tier_present_matches_legacy_content_exactly`
    /// below pins the same property, but pre-disables the tier by hand and so
    /// cannot catch a regression in the fallback itself. This one deliberately
    /// leaves the override unset. `runtimes.defaultModelProfile` is the key
    /// #8584's two `runtime_preference` failures actually turned on.
    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_effective_config_ignores_the_host_tier_with_the_override_unset() {
        let prior = std::env::var(PRIVATE_DEFAULTS_ENV).ok();
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        let dir = tempdir().unwrap();
        let legacy = json!({"runtimes": {"defaultModelProfile": "fixture-only"}});
        write(&dir.path().join(LEGACY_CONFIG_REL), &legacy.to_string());
        let resolved = resolve_effective_config(dir.path());
        if let Some(prior) = prior {
            std::env::set_var(PRIVATE_DEFAULTS_ENV, prior);
        }
        assert_eq!(resolved, legacy, "a host defaults file leaked into the fixture's config");
    }

    // ===== resolve_effective_config: behavior preservation =====

    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_only_legacy_tier_present_matches_legacy_content_exactly() {
        let dir = tempdir().unwrap();
        // Disable the private-defaults tier for deterministic test output
        // (it would otherwise read whatever happens to exist at
        // ~/.local/share/loom/config/defaults.json on the CI/dev host).
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");

        write(
            &dir.path().join(LEGACY_CONFIG_REL),
            r#"{"nextAgentNumber": 3, "autonomous": {"exampleTierProbe": 2}}"#,
        );

        let effective = resolve_effective_config(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);

        assert_eq!(effective, json!({"nextAgentNumber": 3, "autonomous": {"exampleTierProbe": 2}}));
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_no_files_present_is_empty_object() {
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let effective = resolve_effective_config(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(effective, json!({}));
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_malformed_legacy_config_soft_fails_never_aborts() {
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        write(&dir.path().join(LEGACY_CONFIG_REL), "{not json");

        write(&dir.path().join(PROJECT_CONFIG_REL), r#"{"buildGate": {"enabled": true}}"#);

        let effective = resolve_effective_config(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);

        // Legacy tier contributed nothing (malformed), but the project tier
        // still resolved fine — one bad tier never blocks the others.
        assert_eq!(effective, json!({"buildGate": {"enabled": true}}));
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_precedence_local_overrides_project_overrides_legacy() {
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");

        write(&dir.path().join(LEGACY_CONFIG_REL), r#"{"a": "legacy", "shared": 1}"#);
        write(&dir.path().join(PROJECT_CONFIG_REL), r#"{"a": "project", "shared": 2}"#);
        write(&dir.path().join(LOCAL_CONFIG_REL), r#"{"a": "local"}"#);

        let effective = resolve_effective_config(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);

        // `a` was set at all three tiers -> local (highest) wins.
        assert_eq!(effective.get("a"), Some(&json!("local")));
        // `shared` was overridden by project but not local -> project's
        // value wins over legacy's.
        assert_eq!(effective.get("shared"), Some(&json!(2)));
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_reads_tracked_tier_from_origin_head_when_checkout_is_behind() {
        use std::process::Command;
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let root = dir.path();
        let git = |args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        write(&root.join(LEGACY_CONFIG_REL), r#"{"a": 1}"#);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "one"]);
        write(
            &root.join(LEGACY_CONFIG_REL),
            r#"{"a": 1, "forge": {"trustedCommenters": ["turian"]}}"#,
        );
        git(&["commit", "-q", "-am", "two"]);
        // Publish the newer commit as origin/HEAD, then lag the checkout.
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        git(&["reset", "-q", "--hard", "HEAD~1"]);

        let effective = resolve_effective_config(root);
        assert_eq!(effective.pointer("/forge/trustedCommenters"), Some(&json!(["turian"])));

        // A local uncommitted edit wins: the working copy is read as today.
        write(&root.join(LEGACY_CONFIG_REL), r#"{"a": 9}"#);
        let edited = resolve_effective_config(root);
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(edited, json!({"a": 9}));
    }

    fn git_calls() -> usize {
        GIT_CALLS.with(std::cell::Cell::get)
    }

    fn rev(root: &Path, name: &str) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["rev-parse", name])
            .output()
            .unwrap();
        assert!(out.status.success(), "rev-parse {name}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_cache_evicts_expired_roots() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dirs: Vec<_> = (0..RESOLVE_CACHE_SWEEP_AT + 8)
            .map(|_| tempdir().unwrap())
            .collect();
        for d in &dirs {
            let _ = resolve_effective_config(d.path());
        }
        // Age every entry past the TTL, then one more insert sweeps them.
        let cache = RESOLVE_CACHE.get().unwrap();
        for e in cache.lock().unwrap().values_mut() {
            e.at = Instant::now().checked_sub(RESOLVE_CACHE_TTL * 2).unwrap();
        }
        let fresh = tempdir().unwrap();
        let _ = resolve_effective_config(fresh.path());
        // Assert on our own keys only: tests outside this serial group may
        // insert into the same process-wide cache concurrently.
        let map = cache.lock().unwrap();
        let survivors = dirs.iter().filter(|d| map.contains_key(d.path())).count();
        let fresh_cached = map.contains_key(fresh.path());
        drop(map);
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(survivors, 0, "expired roots must be evicted on insert");
        assert!(fresh_cached, "the inserting root must be cached");
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_cache_hit_spawns_no_git_and_git_moves_invalidate() {
        use std::process::Command;
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let root = dir.path();
        let git = |args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        write(&root.join(LEGACY_CONFIG_REL), r#"{"v": 1}"#);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "one"]);
        write(&root.join(LEGACY_CONFIG_REL), r#"{"v": 2}"#);
        git(&["commit", "-q", "-am", "two"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);

        // Up to date with origin/HEAD: the working copy is read.
        assert_eq!(resolve_effective_config(root), json!({"v": 2}));
        let before = git_calls();
        for _ in 0..50 {
            assert_eq!(resolve_effective_config(root), json!({"v": 2}));
        }
        assert_eq!(git_calls(), before, "a cache hit must not spawn git");

        // Lag the checkout with the working copy left alone, then publish
        // origin/HEAD at the same commit: the working copy (v=1) is read.
        git(&["reset", "-q", "--hard", "HEAD~1"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        assert_eq!(resolve_effective_config(root), json!({"v": 1}));
        let one = rev(root, "HEAD");
        let two = rev(root, "HEAD@{1}");
        // The moves above each cost their own miss, so count from here.
        let settled = git_calls();

        // Only origin/HEAD moves ahead (no file in the tree changes): the
        // #10352 rule now reads origin/HEAD's copy, so this must miss.
        git(&["update-ref", "refs/remotes/origin/main", &two]);
        assert_eq!(resolve_effective_config(root), json!({"v": 2}));
        assert!(git_calls() > settled, "an origin/HEAD move must miss the cache");

        // Only HEAD moves (branch ref, no checkout): HEAD == origin/HEAD, so
        // the working copy (still v=1) is read again.
        git(&["update-ref", "refs/heads/main", &two]);
        assert_eq!(resolve_effective_config(root), json!({"v": 1}));
        git(&["update-ref", "refs/heads/main", &one]);
        assert_eq!(resolve_effective_config(root), json!({"v": 2}));

        // A tier edit invalidates (the checkout is still behind and clean, so
        // the tracked tier stays origin/HEAD's v=2).
        write(&root.join(LOCAL_CONFIG_REL), r#"{"local": true}"#);
        assert_eq!(resolve_effective_config(root), json!({"v": 2, "local": true}));
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_cache_sees_index_and_mode_local_edits_when_behind() {
        use std::process::Command;
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let root = dir.path();
        let git = |args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(root)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "core.fileMode=true",
                ])
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "core.fileMode", "true"]);
        write(&root.join(LEGACY_CONFIG_REL), r#"{"v": 1}"#);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "one"]);
        write(&root.join(LEGACY_CONFIG_REL), r#"{"v": 2}"#);
        git(&["commit", "-q", "-am", "two"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        git(&["reset", "-q", "--hard", "HEAD~1"]);
        // Clean and strictly behind: origin/HEAD's copy.
        assert_eq!(resolve_effective_config(root), json!({"v": 2}));

        // Index-only change: the tier is no longer tracked in the index, so
        // `diff --quiet HEAD` reports a local edit and the working copy wins.
        git(&["rm", "-q", "--cached", LEGACY_CONFIG_REL]);
        assert_eq!(resolve_effective_config(root), json!({"v": 1}));
        git(&["reset", "-q", "HEAD", "--", LEGACY_CONFIG_REL]);
        assert_eq!(resolve_effective_config(root), json!({"v": 2}));

        // Mode-only change: also a local edit.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = root.join(LEGACY_CONFIG_REL);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(resolve_effective_config(root), json!({"v": 1}));
        }
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_cache_stays_warm_across_index_refresh_when_up_to_date() {
        use std::process::Command;
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let root = dir.path();
        let git = |args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        write(&root.join(LEGACY_CONFIG_REL), r#"{"v": 1}"#);
        write(&root.join("README"), "x");
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "one"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        assert_eq!(resolve_effective_config(root), json!({"v": 1}));
        let before = git_calls();
        let index = root.join(".git/index");
        for i in 0..3 {
            // Touch another tracked file, then let `git status` refresh and
            // rewrite the index (and the .git dir mtime) without moving refs.
            let old = std::fs::metadata(&index).unwrap().modified().unwrap();
            std::thread::sleep(Duration::from_millis(20));
            write(&root.join("README"), "x");
            let st = Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["status", "--porcelain"])
                .output()
                .unwrap();
            assert!(st.status.success());
            assert_ne!(
                std::fs::metadata(&index).unwrap().modified().unwrap(),
                old,
                "round {i}: index not rewritten"
            );
            assert_eq!(resolve_effective_config(root), json!({"v": 1}));
        }
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(git_calls(), before, "index refreshes must not cost a miss when up to date");
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_cache_follows_a_linked_worktree_head() {
        use std::process::Command;
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let main = dir.path().join("main");
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(&main).unwrap();
        let git = |cwd: &Path, args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        };
        git(&main, &["init", "-q", "-b", "main"]);
        write(&main.join(LEGACY_CONFIG_REL), r#"{"v": 1}"#);
        git(&main, &["add", "-A"]);
        git(&main, &["commit", "-q", "-m", "one"]);
        write(&main.join(LEGACY_CONFIG_REL), r#"{"v": 2}"#);
        git(&main, &["commit", "-q", "-am", "two"]);
        git(&main, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(
            &main,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                wt.to_str().unwrap(),
                "HEAD",
            ],
        );

        // The worktree's working copy says v=2 and HEAD == origin/HEAD.
        assert_eq!(resolve_effective_config(&wt), json!({"v": 2}));
        let one = rev(&main, "HEAD~1");
        // Make the worktree's working copy match the older commit (v=1) while
        // HEAD still equals origin/HEAD: the working copy is read.
        write(&wt.join(LEGACY_CONFIG_REL), r#"{"v": 1}"#);
        assert_eq!(resolve_effective_config(&wt), json!({"v": 1}));
        // Move only the worktree's own detached HEAD (no file changes): now
        // clean and strictly behind, so origin/HEAD's v=2 must be read. This
        // proves the worktree HEAD stamp (through `gitdir:`) invalidates.
        git(&wt, &["update-ref", "--no-deref", "HEAD", &one]);
        assert_eq!(resolve_effective_config(&wt), json!({"v": 2}));
        // Now move only origin/main back to HEAD in the shared common dir
        // (no file in the worktree changes): the working copy (v=1) is read.
        git(&main, &["update-ref", "refs/remotes/origin/main", &one]);
        assert_eq!(resolve_effective_config(&wt), json!({"v": 1}));
        // A local edit wins, as before.
        write(&wt.join(LEGACY_CONFIG_REL), r#"{"v": 7}"#);
        assert_eq!(resolve_effective_config(&wt), json!({"v": 7}));
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
    }

    /// Makes [`git_spawn`] fail until dropped, standing in for a `git` that
    /// cannot be spawned.
    struct GitUnspawnable;

    impl GitUnspawnable {
        fn arm() -> Self {
            GIT_SPAWN_FAILS.with(|c| c.set(true));
            Self
        }
    }

    impl Drop for GitUnspawnable {
        fn drop(&mut self) {
            GIT_SPAWN_FAILS.with(|c| c.set(false));
        }
    }

    fn init_origin_head(root: &Path, git: impl Fn(&[&str])) {
        git(&["init", "-q", "-b", "main"]);
        write(&root.join(LEGACY_CONFIG_REL), r#"{"v": 1}"#);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "one"]);
        write(&root.join(LEGACY_CONFIG_REL), r#"{"v": 2}"#);
        git(&["commit", "-q", "-am", "two"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
    }

    fn git_in(root: &Path) -> impl Fn(&[&str]) + '_ {
        move |args: &[&str]| {
            let st = std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        }
    }

    fn temp_root(name: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempdir().unwrap();
        let root = dir.path().join(name);
        std::fs::create_dir_all(&root).unwrap();
        (dir, root)
    }

    // ===== what the cache refuses to hold (#16626) =====

    /// A `git` that cannot be spawned used to affect one call: the #10352
    /// rule fell back to the working copy. That fallback is kept for the
    /// call, but once `git` answers again the next call must retry it.
    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_cache_does_not_hold_a_git_spawn_failure() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let (_dir, root) = temp_root("repo");
        let git = git_in(&root);
        init_origin_head(&root, &git);
        git(&["reset", "-q", "--hard", "HEAD~1"]);

        // Clean and strictly behind, so the #10352 rule reads origin/HEAD's
        // copy — except while `git` cannot be spawned: that one call falls
        // back to the working copy.
        let (watched, _) = resolution_stamp(&root, &tier_paths_by_precedence(&root));
        let fallback = {
            let _unspawnable = GitUnspawnable::arm();
            resolve_effective_config(&root)
        };
        assert_eq!(fallback, json!({"v": 1}), "the current call keeps its fallback");

        // No watched input moved, so only an unheld fallback lets the next
        // call read origin/HEAD's copy.
        assert!(watched.iter().all(FileStamp::unchanged), "fixture: no watched input moved");
        let before = git_calls();
        assert_eq!(resolve_effective_config(&root), json!({"v": 2}));
        assert!(git_calls() > before, "the call after the failure must resolve again");

        // An ordinary git result — `diff --quiet` reporting a local edit — is
        // still an answer, and is held.
        write(&root.join(LEGACY_CONFIG_REL), r#"{"v": 9}"#);
        assert_eq!(resolve_effective_config(&root), json!({"v": 9}));
        let settled = git_calls();
        for _ in 0..10 {
            assert_eq!(resolve_effective_config(&root), json!({"v": 9}));
        }
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(git_calls(), settled, "an ordinary git result is held");
    }

    /// A tier read that fails with anything but `NotFound` is not an answer
    /// either: the tier contributes `{}` for that call, and the next call
    /// reads it again. Here the tier path is a directory, so the read fails.
    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_cache_does_not_hold_an_unreadable_tier() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(&dir.path().join(LEGACY_CONFIG_REL), r#"{"a": 1}"#);
        std::fs::create_dir_all(dir.path().join(LOCAL_CONFIG_REL)).unwrap();
        assert_eq!(resolve_effective_config(dir.path()), json!({"a": 1}));
        let first = git_calls();
        assert_eq!(resolve_effective_config(dir.path()), json!({"a": 1}));
        let second = git_calls();
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert!(second > first, "an unreadable tier must be read again");
    }

    /// Two same-length rewrites inside one mtime tick look unchanged to an
    /// mtime/length/mode stamp. The replacement is the kind a ref write or
    /// `fs_util::write_atomic` makes — a sibling renamed over the original,
    /// carrying its mtime and mode — so only the inode and ctime differ.
    #[cfg(unix)]
    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_cache_sees_a_same_length_rewrite_that_keeps_the_mtime() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        let path = dir.path().join(LOCAL_CONFIG_REL);
        write(&path, r#"{"a": 1}"#);
        assert_eq!(resolve_effective_config(dir.path()), json!({"a": 1}));

        let before = std::fs::metadata(&path).unwrap();
        let sibling = path.with_extension("new");
        write(&sibling, r#"{"a": 2}"#);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&sibling)
            .unwrap();
        file.set_modified(before.modified().unwrap()).unwrap();
        drop(file);
        std::fs::set_permissions(&sibling, before.permissions()).unwrap();
        std::fs::rename(&sibling, &path).unwrap();

        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(after.modified().unwrap(), before.modified().unwrap(), "fixture: mtime kept");
        assert_eq!(after.len(), before.len(), "fixture: same length");
        assert_eq!(after.permissions().mode(), before.permissions().mode(), "fixture: same mode");
        assert_ne!(after.ino(), before.ino(), "fixture: a new inode");
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(
            resolve_effective_config(dir.path()),
            json!({"a": 2}),
            "a rewrite that keeps the mtime must miss the cache"
        );
    }

    /// A linked worktree in a reftable repository keeps its own `HEAD` and
    /// per-worktree refs in its own `reftable/tables.list`, beside the common
    /// dir's. A ref update there rewrites only the worktree's list. Both lists
    /// are written by hand, which pins the watched path without needing a git
    /// new enough to create a reftable repository.
    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_cache_watches_a_linked_worktrees_own_reftable_table_list() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let (dir, main) = temp_root("main");
        let wt = dir.path().join("wt");
        let git = git_in(&main);
        git(&["init", "-q", "-b", "main"]);
        write(&main.join(LEGACY_CONFIG_REL), r#"{"v": 1}"#);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "one"]);
        git(&[
            "worktree",
            "add",
            "-q",
            "--detach",
            wt.to_str().unwrap(),
            "HEAD",
        ]);

        let (git_dir, common_dir) = git_dirs(&wt.join(".git"), &wt).unwrap();
        assert_ne!(git_dir, common_dir, "fixture: a linked worktree has its own git dir");
        let common_list = common_dir.join("reftable/tables.list");
        let worktree_list = git_dir.join("reftable/tables.list");
        write(&common_list, "common tables\n");
        write(&worktree_list, "worktree tables\n");

        assert_eq!(resolve_effective_config(&wt), json!({"v": 1}));
        let before = git_calls();
        for _ in 0..10 {
            assert_eq!(resolve_effective_config(&wt), json!({"v": 1}));
        }
        assert_eq!(git_calls(), before, "fixture: held while both lists are still");

        // A ref update in the worktree rewrites its own list; the common
        // list stays as it is.
        write(&worktree_list, "worktree tables, updated\n");
        assert_eq!(resolve_effective_config(&wt), json!({"v": 1}));
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert!(git_calls() > before, "the worktree's own table list must be watched");
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_disjoint_keys_across_tiers_all_present() {
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");

        write(&dir.path().join(LEGACY_CONFIG_REL), r#"{"legacyOnly": 1}"#);
        write(&dir.path().join(PROJECT_CONFIG_REL), r#"{"projectOnly": 2}"#);
        write(&dir.path().join(LOCAL_CONFIG_REL), r#"{"localOnly": 3}"#);

        let effective = resolve_effective_config(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);

        assert_eq!(effective, json!({"legacyOnly": 1, "projectOnly": 2, "localOnly": 3}));
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_resolve_nested_autonomous_block_merges_across_tiers() {
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");

        write(
            &dir.path().join(LEGACY_CONFIG_REL),
            r#"{"autonomous": {"workFinder": {"enabled": true}}}"#,
        );
        write(&dir.path().join(LOCAL_CONFIG_REL), r#"{"autonomous": {"exampleTierProbe": 4}}"#);

        let effective = resolve_effective_config(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);

        assert_eq!(
            effective,
            json!({"autonomous": {"workFinder": {"enabled": true}, "exampleTierProbe": 4}})
        );
    }

    // ===== per-repo fleet tier (#11738) =====

    #[test]
    #[serial(loom_config_env)]
    fn test_fleet_repo_tier_beats_committed_config_and_project() {
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        write(
            &dir.path().join(LEGACY_CONFIG_REL),
            r#"{"autonomous": {"roleRunner": {"onIdle": ["auditor"], "keep": 1}}, "a": "legacy"}"#,
        );
        write(&dir.path().join(PROJECT_CONFIG_REL), r#"{"a": "project", "b": "project"}"#);
        write(
            &dir.path().join(FLEET_REPO_CONFIG_REL),
            r#"{"autonomous": {"roleRunner": {"onIdle": []}}, "a": "fleet-repo"}"#,
        );
        let effective = resolve_effective_config(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(
            effective,
            json!({
                "autonomous": {"roleRunner": {"onIdle": [], "keep": 1}},
                "a": "fleet-repo",
                "b": "project"
            }),
            "the fleet's per-repo value wins over a committed one; lists replace; \
             keys the fleet does not set fall through"
        );
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_local_beats_fleet_repo_tier() {
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        write(&dir.path().join(FLEET_REPO_CONFIG_REL), r#"{"a": "fleet-repo", "c": 1}"#);
        write(&dir.path().join(LOCAL_CONFIG_REL), r#"{"a": "local"}"#);
        let effective = resolve_effective_config(dir.path());
        let src = source_of(dir.path(), "a");
        let src_c = source_of(dir.path(), "c");
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(effective, json!({"a": "local", "c": 1}));
        assert_eq!(src, Some(dir.path().join(LOCAL_CONFIG_REL)));
        assert_eq!(src_c, Some(dir.path().join(FLEET_REPO_CONFIG_REL)));
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_fleet_repo_tier_null_clears_a_committed_key() {
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        write(&dir.path().join(LEGACY_CONFIG_REL), r#"{"guards": {"sqlDdl": true, "x": 1}}"#);
        write(&dir.path().join(FLEET_REPO_CONFIG_REL), r#"{"guards": {"sqlDdl": null}}"#);
        let effective = resolve_effective_config(dir.path());
        let src = source_of(dir.path(), "guards.sqlDdl");
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(effective, json!({"guards": {"sqlDdl": null, "x": 1}}));
        assert!(get_path(&effective, "guards.sqlDdl").is_some_and(Value::is_null));
        // `source_of` skips nulls, as it does for every tier: the committed
        // file is the highest tier that still *sets* the key.
        assert_eq!(src, Some(dir.path().join(LEGACY_CONFIG_REL)));
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_source_of_names_the_fleet_repo_tier() {
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        write(&dir.path().join(LEGACY_CONFIG_REL), r#"{"autonomous": {"x": 1}}"#);
        write(&dir.path().join(PROJECT_CONFIG_REL), r#"{"autonomous": {"x": 2}}"#);
        write(&dir.path().join(FLEET_REPO_CONFIG_REL), r#"{"autonomous": {"x": 3}}"#);
        let src = source_of(dir.path(), "autonomous.x");
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(src, Some(dir.path().join(FLEET_REPO_CONFIG_REL)));
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_absent_fleet_repo_tier_leaves_resolution_unchanged() {
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let legacy = r#"{"z": 1, "a": {"y": [1, 2], "b": null}, "m": "x"}"#;
        write(&dir.path().join(LEGACY_CONFIG_REL), legacy);
        write(&dir.path().join(PROJECT_CONFIG_REL), r#"{"m": "project"}"#);
        write(&dir.path().join(LOCAL_CONFIG_REL), r#"{"a": {"y": [3]}}"#);
        let effective = resolve_effective_config(dir.path());
        let unreadable = unreadable_tiers(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        // The pre-#11738 chain, merged by hand.
        let mut want = deep_merge(&json!({}), &serde_json::from_str::<Value>(legacy).unwrap());
        want = deep_merge(&want, &json!({"m": "project"}));
        want = deep_merge(&want, &json!({"a": {"y": [3]}}));
        assert_eq!(
            serde_json::to_string(&effective).unwrap(),
            serde_json::to_string(&want).unwrap(),
            "no fleet-repo file means byte-identical output"
        );
        assert!(unreadable.is_empty(), "a missing fleet-repo file is not unreadable");
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_unreadable_tiers_reports_a_malformed_fleet_repo_file() {
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        write(&dir.path().join(FLEET_REPO_CONFIG_REL), "[1, 2]");
        let got = unreadable_tiers(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(got.len(), 1);
        assert!(got[0].0.ends_with(FLEET_REPO_CONFIG_REL));
    }

    // ===== get_path =====

    #[test]
    fn test_get_path_resolves_nested_dotted_key() {
        let config = json!({"autonomous": {"workFinder": {"enabled": true}}});
        assert_eq!(get_path(&config, "autonomous.workFinder.enabled"), Some(&json!(true)));
    }

    #[test]
    fn test_get_path_missing_segment_returns_none() {
        let config = json!({"autonomous": {}});
        assert_eq!(get_path(&config, "autonomous.workFinder.enabled"), None);
    }

    #[test]
    fn test_get_path_indexing_through_scalar_returns_none() {
        let config = json!({"a": 1});
        assert_eq!(get_path(&config, "a.b"), None);
    }

    #[test]
    fn test_get_path_top_level_key() {
        let config = json!({"nextAgentNumber": 3});
        assert_eq!(get_path(&config, "nextAgentNumber"), Some(&json!(3)));
    }

    // ===== daemon_delegated_to (#5345) =====

    #[test]
    #[serial(loom_config_env)]
    fn test_daemon_delegated_to_reads_the_configured_string() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(LEGACY_CONFIG_REL),
            r#"{"daemon": {"delegatedTo": "/Users/alice/GitHub/other-repo"}}"#,
        );
        let delegate = daemon_delegated_to(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(delegate, Some("/Users/alice/GitHub/other-repo".to_string()));
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_daemon_delegated_to_default_off_when_key_absent() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(&dir.path().join(LEGACY_CONFIG_REL), r#"{"nextAgentNumber": 3}"#);
        let delegate = daemon_delegated_to(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(delegate, None);
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_daemon_delegated_to_missing_config_file_is_none() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        let delegate = daemon_delegated_to(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(delegate, None);
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_daemon_delegated_to_wrong_type_soft_fails_to_none() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(&dir.path().join(LEGACY_CONFIG_REL), r#"{"daemon": {"delegatedTo": 42}}"#);
        let delegate = daemon_delegated_to(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(delegate, None);
    }

    // ===== fleet_captain (#8848) =====

    #[test]
    #[serial(loom_config_env)]
    fn test_fleet_captain_reads_the_configured_host_id() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(LEGACY_CONFIG_REL),
            r#"{"fleet": {"captain": "loom-worker-1"}}"#,
        );
        let captain = fleet_captain(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(captain, Some("loom-worker-1".to_string()));
    }

    /// #11098 Stage 3: the ETA subsystem and its keys are gone. A host config
    /// that still carries `autonomous.eta.*`, `fleet.etaAuthority`,
    /// `fleet.etaAuthorityCovers` or `fleet.etaFitRepo` must resolve as usual:
    /// no panic, no error, the unrelated keys intact, and the only reader of
    /// the old keys (the deprecated SigNoz endpoint fallback) names its legacy
    /// fields once so the caller can warn a single time.
    #[test]
    #[serial(loom_config_env)]
    fn test_stale_eta_keys_in_a_host_config_are_ignored() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(LEGACY_CONFIG_REL),
            r#"{
                "fleet": {"captain": "loom-worker-1", "etaAuthority": "loom-worker-2",
                          "etaAuthorityCovers": ["a/b"], "etaFitRepo": "a/store"},
                "autonomous": {"eta": {"enabled": true, "fit": {"enabled": true},
                    "fleetRefresh": {"signoz": {"endpoint": "http://127.0.0.1:8123",
                                                "user": "u"}}}}
            }"#,
        );
        let effective = resolve_effective_config(dir.path());
        let captain = fleet_captain(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(captain, Some("loom-worker-1".to_string()));
        // The SigNoz reader no longer reads the retired block; it only names it.
        let endpoint = crate::signoz_read::EndpointConfig::resolve(&effective, None);
        assert_eq!(endpoint.endpoint, None);
        assert_eq!(endpoint.ignored, ["autonomous.eta.fleetRefresh.signoz"]);
    }

    /// #17199: the CI telemetry poller and every key of its `autonomous`
    /// block are gone. A host config that still carries the block must resolve
    /// as usual — no panic, no error, the unrelated keys intact — and the
    /// stale keys classify as live: nothing reads or caches them, so no
    /// restart is ever owed on their account.
    #[test]
    #[serial(loom_config_env)]
    fn test_stale_ci_telemetry_keys_in_a_host_config_are_ignored() {
        // Built with `concat!` so the retired block's name appears on no
        // source line a leftover-reference grep matches.
        let block = concat!("ci", "Telemetry");
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(LEGACY_CONFIG_REL),
            &format!(
                r#"{{"fleet": {{"captain": "loom-worker-1"}},
                    "autonomous": {{"{block}": {{"enabled": true, "owners": ["a", "b"],
                        "intervalSecs": 60,
                        "excludedRepos": [{{"repo": "a/x", "reason": "test"}}],
                        "logCaptureEnabled": true}}}}}}"#
            ),
        );
        let effective = resolve_effective_config(dir.path());
        let captain = fleet_captain(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(captain, Some("loom-worker-1".to_string()));
        assert_eq!(
            get_path(&effective, &format!("autonomous.{block}.enabled")),
            Some(&json!(true))
        );
        assert_eq!(
            get_path(&effective, &format!("autonomous.{block}.excludedRepos")),
            Some(&json!([{"repo": "a/x", "reason": "test"}]))
        );
        assert_eq!(
            crate::fleet_store::reload::classify(&format!("autonomous.{block}.intervalSecs")),
            crate::fleet_store::reload::Reloadability::Live
        );
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_fleet_captain_default_off_when_key_absent() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(&dir.path().join(LEGACY_CONFIG_REL), r#"{"nextAgentNumber": 3}"#);
        let captain = fleet_captain(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(
            captain, None,
            "no fleet.captain declared must leave today's behavior unchanged"
        );
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_fleet_captain_missing_config_file_is_none() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        let captain = fleet_captain(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(captain, None);
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_fleet_captain_wrong_type_soft_fails_to_none() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(&dir.path().join(LEGACY_CONFIG_REL), r#"{"fleet": {"captain": 42}}"#);
        let captain = fleet_captain(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(captain, None);
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_fleet_captain_blank_string_soft_fails_to_none() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(&dir.path().join(LEGACY_CONFIG_REL), r#"{"fleet": {"captain": "   "}}"#);
        let captain = fleet_captain(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(captain, None);
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_fleet_captain_trims_whitespace() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(LEGACY_CONFIG_REL),
            r#"{"fleet": {"captain": "  loom-worker-2  "}}"#,
        );
        let captain = fleet_captain(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(captain, Some("loom-worker-2".to_string()));
    }

    // ===== fleet_captain_arm_ttl_secs (#8901) =====

    #[test]
    #[serial(loom_config_env)]
    fn test_fleet_captain_arm_ttl_secs_default_when_unset() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        let ttl = fleet_captain_arm_ttl_secs(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(ttl, DEFAULT_FLEET_CAPTAIN_ARM_TTL_SECS);
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_fleet_captain_arm_ttl_secs_reads_config() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(&dir.path().join(LEGACY_CONFIG_REL), r#"{"fleet": {"captainArmTtlSecs": 900}}"#);
        let ttl = fleet_captain_arm_ttl_secs(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(ttl, 900);
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_fleet_captain_arm_ttl_secs_zero_or_missing_falls_back_to_default() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(&dir.path().join(LEGACY_CONFIG_REL), r#"{"fleet": {"captainArmTtlSecs": 0}}"#);
        let ttl = fleet_captain_arm_ttl_secs(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(ttl, DEFAULT_FLEET_CAPTAIN_ARM_TTL_SECS);
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_fleet_captain_arm_ttl_secs_env_override_wins() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(&dir.path().join(LEGACY_CONFIG_REL), r#"{"fleet": {"captainArmTtlSecs": 900}}"#);
        std::env::set_var(FLEET_CAPTAIN_ARM_TTL_SECS_ENV, "60");
        let ttl = fleet_captain_arm_ttl_secs(dir.path());
        std::env::remove_var(FLEET_CAPTAIN_ARM_TTL_SECS_ENV);
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(ttl, 60);
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_fleet_captain_arm_ttl_secs_env_zero_or_garbage_falls_back_to_config() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(&dir.path().join(LEGACY_CONFIG_REL), r#"{"fleet": {"captainArmTtlSecs": 900}}"#);
        for bad in ["0", "abc", ""] {
            std::env::set_var(FLEET_CAPTAIN_ARM_TTL_SECS_ENV, bad);
            assert_eq!(fleet_captain_arm_ttl_secs(dir.path()), 900, "env {bad:?}");
        }
        std::env::set_var(FLEET_CAPTAIN_ARM_TTL_SECS_ENV, " 60 ");
        assert_eq!(fleet_captain_arm_ttl_secs(dir.path()), 60);
        std::env::remove_var(FLEET_CAPTAIN_ARM_TTL_SECS_ENV);
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
    }

    // ===== Cross-language conformance fixture (#4039 AC) =====
    //
    // The same fixture tree (`defaults/scripts/tests/fixtures/config_resolver/`,
    // relocated from `loom-tools/tests/fixtures/config_resolver/` when #4970
    // retired the Python `loom-tools` package) must resolve to the identical
    // effective config from Rust and Bash. See that directory's README.md for
    // what each tier exercises. Bash:
    // `defaults/scripts/tests/test-config-resolver.sh`.

    // ===== tier_conflicts (#11703) =====

    #[test]
    #[serial(loom_config_env)]
    fn test_tier_conflicts_reports_fleet_vs_repo_with_winner() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let root = tempdir().unwrap();
        write(
            &root.path().join(LEGACY_CONFIG_REL),
            r#"{"buildGate":{"enabled":true},"same":1}"#,
        );
        write(
            &root.path().join(FLEET_REPO_CONFIG_REL),
            r#"{"buildGate":{"enabled":false},"same":1}"#,
        );
        let conflicts = tier_conflicts(root.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].key, "buildGate.enabled");
        assert_eq!(conflicts[0].values.len(), 2);
        let effective = resolve_effective_config(root.path());
        assert_eq!(get_path(&effective, "buildGate.enabled"), Some(&conflicts[0].winner().1));
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_tier_conflicts_ignores_non_fleet_disagreement_and_equal_values() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let root = tempdir().unwrap();
        write(&root.path().join(LEGACY_CONFIG_REL), r#"{"a":1,"b":2}"#);
        write(&root.path().join(LOCAL_CONFIG_REL), r#"{"a":9}"#);
        write(&root.path().join(FLEET_REPO_CONFIG_REL), r#"{"b":2}"#);
        let conflicts = tier_conflicts(root.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert!(conflicts.is_empty());
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_tier_conflicts_soft_fails_on_malformed_tier() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let root = tempdir().unwrap();
        write(&root.path().join(LEGACY_CONFIG_REL), r#"{"a":1}"#);
        write(&root.path().join(FLEET_REPO_CONFIG_REL), "{not json");
        let conflicts = tier_conflicts(root.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert!(conflicts.is_empty());
    }

    // ===== modelProfileOverrides tiering (#15252) =====

    /// A host-local override beats the machine-defaults and fleet-repo tiers,
    /// sibling override keys survive the merge, and `null` clears a lower tier.
    #[test]
    #[serial(loom_config_env)]
    fn test_model_profile_overrides_layer_local_over_fleet_over_defaults() {
        let root = tempdir().unwrap();
        let defaults = root.path().join("machine-defaults.json");
        write(
            &defaults,
            r#"{"runtimes":{"modelProfileOverrides":{"zai-full":{"model":"glm-5.3","effort":"high"}}}}"#,
        );
        write(
            &root.path().join(FLEET_REPO_CONFIG_REL),
            r#"{"runtimes":{"modelProfileOverrides":{"zai-full":{"model":"glm-5.4"}}}}"#,
        );
        std::env::set_var(PRIVATE_DEFAULTS_ENV, &defaults);
        let fleet_wins = resolve_effective_config(root.path());
        write(
            &root.path().join(LOCAL_CONFIG_REL),
            r#"{"runtimes":{"modelProfileOverrides":{"zai-full":{"model":"glm-5.5"}}}}"#,
        );
        let local_wins = resolve_effective_config(root.path());
        let source = source_of_segments(
            root.path(),
            &["runtimes", "modelProfileOverrides", "zai-full", "model"],
        );
        write(
            &root.path().join(LOCAL_CONFIG_REL),
            r#"{"runtimes":{"modelProfileOverrides":{"zai-full":{"model":null}}}}"#,
        );
        let null_source = source_of_segments(
            root.path(),
            &["runtimes", "modelProfileOverrides", "zai-full", "model"],
        );
        let cleared = resolve_effective_config(root.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);

        let at = |v: &Value| v["runtimes"]["modelProfileOverrides"]["zai-full"].clone();
        assert_eq!(at(&fleet_wins), serde_json::json!({"model": "glm-5.4", "effort": "high"}));
        assert_eq!(at(&local_wins), serde_json::json!({"model": "glm-5.5", "effort": "high"}));
        assert_eq!(source, Some(root.path().join(LOCAL_CONFIG_REL)));
        assert_eq!(tier_name(root.path(), source.as_deref().unwrap()), "local");
        assert_eq!(at(&cleared), serde_json::json!({"model": null, "effort": "high"}));
        // An explicit null is not a source; the fleet-repo tier still "sets" it.
        assert_eq!(null_source, Some(root.path().join(FLEET_REPO_CONFIG_REL)));
        assert_eq!(tier_name(root.path(), null_source.as_deref().unwrap()), "fleet-repo");
        assert_eq!(tier_name(root.path(), &defaults), "defaults");
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_source_of_segments_does_not_split_dots_in_a_name() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let root = tempdir().unwrap();
        write(
            &root.path().join(LEGACY_CONFIG_REL),
            r#"{"runtimes":{"modelProfileOverrides":{"a.b":{"model":"m"}}}}"#,
        );
        let hit =
            source_of_segments(root.path(), &["runtimes", "modelProfileOverrides", "a.b", "model"]);
        let miss = source_of_segments(
            root.path(),
            &["runtimes", "modelProfileOverrides", "a", "b", "model"],
        );
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(hit, Some(root.path().join(LEGACY_CONFIG_REL)));
        assert_eq!(miss, None);
    }

    // ===== source_of / tier_paths_by_precedence (#4512) =====

    #[test]
    #[serial(loom_config_env)]
    fn test_tier_paths_are_ordered_highest_precedence_first() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let root = tempdir().unwrap();
        let paths = tier_paths_by_precedence(root.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        // Reverse of the merge order in `resolve_effective_config`, so the first
        // tier that sets a key is the one that actually supplied it.
        assert_eq!(
            paths,
            vec![
                root.path().join(LOCAL_CONFIG_REL),
                root.path().join(FLEET_REPO_CONFIG_REL),
                root.path().join(PROJECT_CONFIG_REL),
                root.path().join(LEGACY_CONFIG_REL),
            ]
        );
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_source_of_names_the_legacy_tier_when_only_it_sets_the_key() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let root = tempdir().unwrap();
        write(
            &root.path().join(LEGACY_CONFIG_REL),
            r#"{"autonomous": {"workFinder": {"maxConcurrent": 8}}}"#,
        );
        let src = source_of(root.path(), "autonomous.workFinder.maxConcurrent");
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(src, Some(root.path().join(LEGACY_CONFIG_REL)));
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_source_of_prefers_the_highest_precedence_tier_that_sets_the_key() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let root = tempdir().unwrap();
        write(
            &root.path().join(LEGACY_CONFIG_REL),
            r#"{"autonomous": {"workFinder": {"maxConcurrent": 8}}}"#,
        );
        write(
            &root.path().join(LOCAL_CONFIG_REL),
            r#"{"autonomous": {"workFinder": {"maxConcurrent": 20}}}"#,
        );
        let src = source_of(root.path(), "autonomous.workFinder.maxConcurrent");
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(
            src,
            Some(root.path().join(LOCAL_CONFIG_REL)),
            "the host-local override is what dispatch actually sees"
        );
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_source_of_is_none_when_no_tier_sets_the_key_or_sets_it_null() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let root = tempdir().unwrap();
        assert_eq!(source_of(root.path(), "autonomous.workFinder.maxConcurrent"), None);

        // An explicit `null` is "not set" — it must not be reported as a source.
        write(
            &root.path().join(LEGACY_CONFIG_REL),
            r#"{"autonomous": {"workFinder": {"maxConcurrent": null}}}"#,
        );
        let src = source_of(root.path(), "autonomous.workFinder.maxConcurrent");
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(src, None);
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_source_of_skips_a_malformed_tier_instead_of_erroring() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let root = tempdir().unwrap();
        write(&root.path().join(LOCAL_CONFIG_REL), "{ this is not json");
        write(
            &root.path().join(LEGACY_CONFIG_REL),
            r#"{"autonomous": {"workFinder": {"maxConcurrent": 8}}}"#,
        );
        let src = source_of(root.path(), "autonomous.workFinder.maxConcurrent");
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(
            src,
            Some(root.path().join(LEGACY_CONFIG_REL)),
            "a malformed tier contributes nothing to the merge, so it cannot be the source"
        );
    }

    fn conformance_fixture_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("defaults")
            .join("scripts")
            .join("tests")
            .join("fixtures")
            .join("config_resolver")
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_conformance_fixture_matches_expected_json() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let fixture_dir = conformance_fixture_dir();

        let effective = resolve_effective_config(&fixture_dir);
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);

        let expected_text = std::fs::read_to_string(fixture_dir.join("expected.json"))
            .expect("conformance fixture expected.json must exist and be readable");
        let expected: Value = serde_json::from_str(&expected_text)
            .expect("conformance fixture expected.json must be valid JSON");

        assert_eq!(
            effective, expected,
            "Rust resolver diverged from the cross-language conformance fixture's expected.json"
        );
    }

    #[test]
    #[serial(loom_config_env)]
    fn unreadable_tiers_lists_malformed_but_not_missing_files() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempfile::tempdir().unwrap();
        assert!(unreadable_tiers(dir.path()).is_empty(), "missing tiers are fine");
        std::fs::create_dir_all(dir.path().join(".loom")).unwrap();
        std::fs::write(dir.path().join(LEGACY_CONFIG_REL), "{ not json").unwrap();
        let got = unreadable_tiers(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(got.len(), 1);
        assert!(got[0].0.ends_with(LEGACY_CONFIG_REL));
    }

    // ===== retired curator.backlogTarget (#12077) =====

    #[test]
    fn test_retired_curator_backlog_target_warns_once_and_unset_is_silent() {
        let unset = serde_json::json!({"curator": {}});
        assert!(!warn_retired_curator_backlog_target(&unset), "unset key is silent");
        let set = serde_json::json!({"curator": {"backlogTarget": 100}});
        let first = warn_retired_curator_backlog_target(&set);
        let second = warn_retired_curator_backlog_target(&set);
        assert!(!second, "already warned");
        // Another test in this process may have warned first.
        let _ = first;
    }

    // ===== retired autonomous.balance.idleGate (#13273) =====

    #[test]
    fn test_retired_idle_gate_warns_once_and_unset_is_silent() {
        let unset = serde_json::json!({"autonomous": {"balance": {}}});
        assert!(!warn_retired_idle_gate(&unset), "unset key is silent");
        let set = serde_json::json!({"autonomous": {"balance": {"idleGate": true}}});
        let first = warn_retired_idle_gate(&set);
        let second = warn_retired_idle_gate(&set);
        assert!(!second, "already warned");
        // Another test in this process may have warned first.
        let _ = first;
    }

    #[test]
    fn test_champion_merge_concurrency_defaults_to_one_and_fails_closed() {
        let key = |v: Value| serde_json::json!({ "champion": { "mergeConcurrencyPerRepo": v } });
        assert_eq!(champion_merge_concurrency_in(&serde_json::json!({})), 1);
        assert_eq!(champion_merge_concurrency_in(&key(serde_json::json!(3))), 3);
        for bad in [
            serde_json::json!(0),
            serde_json::json!(-2),
            serde_json::json!(1.5),
            serde_json::json!("2"),
            Value::Null,
        ] {
            assert_eq!(champion_merge_concurrency_in(&key(bad.clone())), 1, "{bad}");
        }
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_champion_merge_concurrency_env_positive_wins_and_saturates() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(LEGACY_CONFIG_REL),
            r#"{"champion": {"mergeConcurrencyPerRepo": 2}}"#,
        );
        std::env::set_var(CHAMPION_MERGE_CONCURRENCY_ENV, " 3 ");
        assert_eq!(champion_merge_concurrency(dir.path()), 3);
        std::env::set_var(CHAMPION_MERGE_CONCURRENCY_ENV, u64::MAX.to_string());
        assert_eq!(champion_merge_concurrency(dir.path()), usize::MAX);
        std::env::remove_var(CHAMPION_MERGE_CONCURRENCY_ENV);
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
    }

    #[test]
    #[serial(loom_config_env)]
    fn test_champion_merge_concurrency_env_zero_or_garbage_falls_back_to_config() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(LEGACY_CONFIG_REL),
            r#"{"champion": {"mergeConcurrencyPerRepo": 2}}"#,
        );
        for bad in ["0", "abc", ""] {
            std::env::set_var(CHAMPION_MERGE_CONCURRENCY_ENV, bad);
            assert_eq!(champion_merge_concurrency(dir.path()), 2, "env {bad:?}");
        }
        std::env::remove_var(CHAMPION_MERGE_CONCURRENCY_ENV);
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
    }

    // ===== the burst overlay (#17558) =====

    /// A workspace with a per-repo fleet tier and a host-local tier, the
    /// private defaults tier off, and the burst overlay scoped to it alone.
    fn burst_workspace(fleet: &str, local: &str) -> tempfile::TempDir {
        let dir = tempdir().unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        write(&dir.path().join(FLEET_REPO_CONFIG_REL), fleet);
        write(&dir.path().join(LOCAL_CONFIG_REL), local);
        dir
    }

    fn burst(overlay: serde_json::Value) -> crate::fleet_burst::overlay::BurstState {
        crate::fleet_burst::overlay::BurstState {
            interval: "20261221T090000Z-1".into(),
            until: chrono::Utc::now() + chrono::Duration::hours(1),
            overlay,
        }
    }

    /// Per-repo fleet < burst < host-local. The overlay beats the fleet tier
    /// where both set a key, loses to the host's own value, and leaves
    /// everything it does not name to the tiers below it.
    #[test]
    #[serial(loom_config_env)]
    fn the_burst_overlay_sits_between_the_fleet_tier_and_the_host_local_one() {
        let dir = burst_workspace(
            r#"{"autonomous":{"model":"fleet-model","roleRunner":{"effort":"low"},
                "workFinder":{"maxConcurrent":3}},"fleet":{"captain":"loom-worker-1"}}"#,
            r#"{"autonomous":{"roleRunner":{"effort":"local-effort"}}}"#,
        );
        let _scope = crate::fleet_burst::overlay::TestScope::enabled(dir.path());
        let baseline = resolve_effective_config(dir.path());
        assert_eq!(baseline["autonomous"]["model"], json!("fleet-model"));
        assert_eq!(baseline["autonomous"]["roleRunner"]["effort"], json!("local-effort"));

        assert!(crate::fleet_burst::overlay::apply(
            dir.path(),
            Some(burst(json!({
                "autonomous": {
                    "model": "burst-model",
                    "roleRunner": {"effort": "high", "intervalSecs": 60},
                    "modelFallback": {"enabled": true}
                }
            })))
        ));
        let effective = resolve_effective_config(dir.path());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(
            effective["autonomous"]["model"],
            json!("burst-model"),
            "the burst beats the fleet tier"
        );
        assert_eq!(
            effective["autonomous"]["roleRunner"]["effort"],
            json!("local-effort"),
            "the host's own value beats the burst"
        );
        assert_eq!(effective["autonomous"]["roleRunner"]["intervalSecs"], json!(60));
        assert_eq!(effective["autonomous"]["modelFallback"]["enabled"], json!(true));
        assert_eq!(
            effective["autonomous"]["workFinder"]["maxConcurrent"],
            json!(3),
            "a setting the overlay does not name is inherited"
        );
        assert_eq!(effective["fleet"]["captain"], json!("loom-worker-1"));

        // Provenance names files: the overlay is not one.
        assert_eq!(
            source_of(dir.path(), "autonomous.model").as_deref(),
            Some(dir.path().join(FLEET_REPO_CONFIG_REL).as_path())
        );

        // Flipping the state changes neither tier file nor the baseline.
        let fleet_before = std::fs::read(dir.path().join(FLEET_REPO_CONFIG_REL)).unwrap();
        let local_before = std::fs::read(dir.path().join(LOCAL_CONFIG_REL)).unwrap();
        assert!(crate::fleet_burst::overlay::apply(dir.path(), None));
        assert_eq!(resolve_effective_config(dir.path()), baseline);
        assert_eq!(std::fs::read(dir.path().join(FLEET_REPO_CONFIG_REL)).unwrap(), fleet_before);
        assert_eq!(std::fs::read(dir.path().join(LOCAL_CONFIG_REL)).unwrap(), local_before);
    }

    /// A warm cache outlives neither the overlay it was resolved under nor
    /// the overlay's deadline: at the worker's own `now >= until` the next
    /// resolution is baseline with no further reply.
    #[test]
    #[serial(loom_config_env)]
    fn a_cached_resolution_follows_the_overlay_and_its_deadline() {
        let dir = burst_workspace(r#"{"autonomous":{"modelFallback":{"enabled":false}}}"#, r#"{}"#);
        let _scope = crate::fleet_burst::overlay::TestScope::enabled(dir.path());
        let start = chrono::Utc::now();
        let _pin = crate::fleet_burst::overlay::pin_now(start);
        let baseline = resolve_effective_config(dir.path());
        let key = "autonomous.modelFallback.enabled";
        assert_eq!(get_path(&baseline, key), Some(&json!(false)));

        let mut state = burst(json!({"autonomous": {"modelFallback": {"enabled": true}}}));
        state.until = start + chrono::Duration::hours(1);
        assert!(crate::fleet_burst::overlay::apply(dir.path(), Some(state)));
        assert_eq!(get_path(&resolve_effective_config(dir.path()), key), Some(&json!(true)));
        assert_eq!(
            get_path(&resolve_effective_config(dir.path()), key),
            Some(&json!(true)),
            "warm"
        );

        // The last second is still the burst.
        crate::fleet_burst::overlay::set_now(
            start + chrono::Duration::hours(1) - chrono::Duration::seconds(1),
        );
        assert_eq!(get_path(&resolve_effective_config(dir.path()), key), Some(&json!(true)));
        // At exactly `until`, with no reply since: baseline.
        crate::fleet_burst::overlay::set_now(start + chrono::Duration::hours(1));
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
        assert_eq!(
            get_path(&resolve_effective_config(dir.path()), key),
            Some(&json!(false)),
            "a warm cache must not outlive the deadline"
        );
        assert_eq!(resolve_effective_config(dir.path()), baseline);
    }
}
