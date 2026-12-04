//! Read-only per-model token accounting from Codex's own rollout session
//! store (Issue #8594).
//!
//! # Why this module exists
//!
//! [`crate::transcript_tokens`] sums per-model token usage **only** from
//! Claude Code's on-disk JSONL transcripts, and [`crate::opencode_usage`] does
//! the same job for OpenCode's SQLite session store. A sweep or role tick
//! dispatched on Codex wrote neither, so it reached the public fleet feed with
//! no `tokens_by_model` at all. The numbers exist the whole time, on disk, in
//! Codex's own rollout store:
//! `${CODEX_HOME:-~/.codex}/sessions/<YYYY>/<MM>/<DD>/rollout-*.jsonl`. This
//! module locates those files and reads them — the same role
//! [`crate::opencode_usage`] plays for OpenCode, behind the runtime-dispatch
//! seam in [`crate::usage_source`].
//!
//! # Security: `sessions/**/rollout-*.jsonl` only, ever
//!
//! `$CODEX_HOME` is a **credential-bearing directory**. It holds `auth.json`
//! (OAuth tokens and API keys), `config.toml`, `history.jsonl` (every prompt
//! the operator ever typed) and several SQLite stores, all siblings of the
//! `sessions/` tree this reader wants. So the whole file-open surface of this
//! module is one function — [`read_rollout`] — reached only for a path that
//! [`is_rollout_path`] accepted, i.e. a file under the `sessions/` subtree
//! ([`SESSIONS_DIR`]) whose name starts with [`ROLLOUT_PREFIX`] and ends with
//! [`ROLLOUT_SUFFIX`]. Every forbidden basename in that directory fails at
//! least one of those three tests.
//!
//! [`tests::the_only_file_open_in_this_module_is_the_guarded_rollout_reader`]
//! pins that by scanning the module's OWN SOURCE for file-open idioms — not
//! merely by testing behavior — so a future edit that opens a second path
//! fails a test that says exactly why, the same discipline
//! [`crate::opencode_usage`]'s `SESSION_QUERY` scan establishes for its SQL
//! surface. A companion behavioral test drives a fixture `$CODEX_HOME` with a
//! planted secret in every credential-bearing sibling and asserts none of them
//! is opened and none of their bytes reaches the output.
//!
//! # Which `$CODEX_HOME`: every home a launch could have written to
//!
//! A daemon-dispatched Codex sweep does **not** write under the daemon's own
//! `$CODEX_HOME`. `spawn-codex.sh`'s managed headless path runs
//! `loom-daemon tokens select --provider codex --export`, which exports
//! `CODEX_HOME=<pool profile dir>` (`~/.loom/codex-profiles/<name>`) into the
//! **child's** env only, so the rollouts land in
//! `<profile>/sessions/<YYYY>/<MM>/<DD>/`. A reader that looked only at the
//! daemon's ambient home would miss every pool-selected launch.
//!
//! So [`codex_homes`] returns the ambient home (`CODEX_HOME`, else
//! `~/.codex`) **plus** every directory directly under the pooled-profile root
//! ([`crate::tokens_pool::paths::codex_profile_root`], `LOOM_CODEX_PROFILE_ROOT`
//! overridable). Scanning homes the launch did not use is safe: every row
//! must still match the caller's `session_meta.cwd` set and window (or exact
//! session ids), so another profile's sessions cannot be misattributed. A
//! provisioned profile symlinks its `sessions/` to the default account's
//! (#8694), so the same rollout can be reachable through two homes; each file
//! is read once, keyed by its canonical path. The explicit
//! [`CODEX_HOME_ENV`] (`LOOM_CODEX_HOME`) pin is exact — it replaces the whole
//! set rather than joining it. The [`is_rollout_path`] gate is applied per
//! home, so a profile's own `auth.json` is exactly as unreachable as the
//! default home's.
//!
//! # Session identification
//!
//! A sweep's or role tick's own Codex sessions are identified by the rollout's
//! `session_meta.cwd` (the working directory Codex was invoked from, matched
//! against an explicit caller-supplied set — see [`crate::usage_source`] for
//! how a sweep's set gains its worktree and a role tick's does not) plus the
//! caller's own wall-clock window. That is the same two-part key
//! [`crate::opencode_usage`] uses.
//!
//! Unlike OpenCode's store, Codex's store also carries the exact session id
//! (`session_meta.session_id`, which is also the rollout filename's own uuid),
//! so [`sessions`] reports it on every row and [`SessionFilter::ids`] accepts
//! an explicit id set — the strictly-more-precise attribution #8507's design
//! note asked for. It is offered rather than required: directory+window
//! remains the default, and an id set narrows it when a caller has one (a
//! step's log names its own, #14048). Ids NARROW rather than replace: the
//! directory and window constraints still apply to an id-matched rollout
//! (`SessionFilter::matches`); only an ids-only filter (empty `directories`)
//! drops the directory constraint.
//!
//! # Mapping to [`ModelUsageTotals`]
//!
//! Codex has no analogue to Claude's prompt-caching `speed`/`service_tier`
//! axes, so every row uses the literal `"standard"` default for both — the
//! same default [`crate::opencode_usage`] and
//! [`crate::script_helpers::transcript_usage`] apply, so the grouping key's
//! vocabulary stays one vocabulary across all three readers.
//!
//! The four counters are mapped to keep Claude's **disjoint** vocabulary,
//! because Codex's are nested (verified below):
//!
//! | `ModelUsageTotals` | from Codex |
//! |---|---|
//! | `input` | `input_tokens - cached_input_tokens - cache_write_input_tokens` |
//! | `cache_read` | `cached_input_tokens` |
//! | `output` | `output_tokens` (`reasoning_output_tokens` is a SUBSET — never added) |
//! | `cache_write_5m` | `cache_write_input_tokens` (Codex reports no TTL; `0` when absent) |
//! | `cache_write_1h` | `0` |
//!
//! # Schema provenance
//!
//! Verified live on 2026-09-22 against this host's own `~/.codex/sessions/`
//! tree: **140** `rollout-*.jsonl` files (and no non-rollout file anywhere in
//! that tree) written by `codex` 0.46.0 and 0.154.0, carrying **12,001**
//! `token_count` events of which **11,868** have a non-null `info`. What that
//! survey established, and which this module's decoding depends on:
//!
//! * `reasoning_output_tokens > output_tokens` in **0** of 11,868 samples ⇒
//!   reasoning is a subset of output, so adding them would double-count. (The
//!   opposite of OpenCode, whose `tokens_reasoning` IS a separate counter.)
//! * `cached_input_tokens > input_tokens` in **0** of 11,868 samples ⇒ cached
//!   input is a subset of input, so `input` must have it subtracted out.
//! * `cache_write_input_tokens` (newer Codex only, Issue #8966): surveyed on
//!   2026-09-25 across this host's `~/.codex/sessions`, **72** usage objects
//!   carry a non-zero value, and in all 72 `cache_write_input_tokens +
//!   cached_input_tokens <= input_tokens` and `total_tokens == input_tokens +
//!   output_tokens` ⇒ cache writes are a SUBSET of input, disjoint from the
//!   cached part, so they are moved out of `input` into `cache_write_5m`.
//! * `total_tokens == input_tokens + output_tokens` in 11,840 of 11,868 ⇒
//!   `total_tokens` is redundant with the parts, so this module never reads it
//!   and the 28 older-format disagreements cost nothing.
//! * `total_token_usage` is **cumulative over the session** and every
//!   `token_count` event is emitted TWICE in a row with identical contents.
//!   Both facts are handled by one mechanism: [`fold_rollout`] accumulates
//!   per-field **deltas** against the previous event, so a duplicate
//!   contributes exactly `0` and a mid-session model switch attributes each
//!   turn's delta to the `turn_context.model` in force at that point.
//! * `session_meta` carries the session id under `id` in all 140 rollouts and
//!   additionally under `session_id` only in the 0.154.0 one, so
//!   [`fold_rollout`] reads `session_id` first and falls back to `id`.
//!   `model_provider` likewise exists only from 0.154.0 — hence
//!   [`CodexSessionUsage::provider`] being an `Option`, never a filled-in
//!   default.
//! * `turn_context` precedes the first usage-bearing `token_count` in **all
//!   140** rollouts: replaying the whole store through this module's own
//!   attribution rule drops **0** of 587,337,443 observed tokens for
//!   "no model named yet". The rule below is therefore a genuine safety net,
//!   not a silent tax on real usage. A rollout with no readable model id is
//!   still DROPPED, never given a guessed name.
//!
//! A future version that renames or retypes a field degrades to `None` here
//! (every decode failure is treated as "no data", never a panic and never a
//! fabricated reading).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, Datelike as _, Duration, NaiveDate, Utc};

use crate::observability::ops::quota::tail::{BoundaryFingerprint, CursorAction, FileCursor};
use crate::script_helpers::sweep_experiment::ModelUsageTotals;

/// The `speed`/`service_tier` bucket every Codex row is grouped under — see
/// the module doc's "Mapping" section for why.
const DEFAULT_BUCKET: &str = "standard";

/// The ONLY subdirectory of `$CODEX_HOME` this module ever descends into (see
/// the module doc's "Security" section). Its credential-bearing siblings —
/// `auth.json`, `config.toml`, `history.jsonl`, `sqlite/`, `*.sqlite` — are
/// outside it by construction.
pub const SESSIONS_DIR: &str = "sessions";

/// The ONLY filename prefix this module ever opens.
pub const ROLLOUT_PREFIX: &str = "rollout-";

/// The ONLY filename suffix this module ever opens.
pub const ROLLOUT_SUFFIX: &str = ".jsonl";

/// Env override naming an exact `$CODEX_HOME` — for tests, and for an operator
/// whose host does not match [`codex_home`]'s default. Mirrors
/// [`crate::opencode_usage::OPENCODE_DB_ENV`]'s convention: a Loom-namespaced
/// override that takes precedence over discovery.
pub const CODEX_HOME_ENV: &str = "LOOM_CODEX_HOME";

/// Codex's own home override, honored second so an operator who already
/// relocated Codex does not have to restate it for Loom.
pub const CODEX_NATIVE_HOME_ENV: &str = "CODEX_HOME";

/// How far outside the caller's UTC window the date-partitioned directory scan
/// reaches. Codex names `sessions/<YYYY>/<MM>/<DD>/` by the host's LOCAL date
/// while the window is UTC, and the largest real UTC offset is under 24h, so
/// one day of pad on each side cannot miss a rollout — and bounds the scan to
/// a handful of directories instead of the whole multi-year tree.
const DATE_PAD: i64 = 1;

/// `$CODEX_HOME`: [`CODEX_HOME_ENV`], else [`CODEX_NATIVE_HOME_ENV`], else
/// `<home>/.codex`.
///
/// `home` is injectable for tests; production passes `None` (resolves via
/// `dirs::home_dir`).
#[must_use]
pub fn codex_home(home: Option<&Path>) -> Option<PathBuf> {
    for key in [CODEX_HOME_ENV, CODEX_NATIVE_HOME_ENV] {
        if let Some(value) = std::env::var_os(key).map(PathBuf::from) {
            if !value.as_os_str().is_empty() {
                return Some(value);
            }
        }
    }
    Some(
        home.map(Path::to_path_buf)
            .or_else(dirs::home_dir)?
            .join(".codex"),
    )
}

/// Every `$CODEX_HOME` a Codex launch on this host could have written its
/// rollouts under — see the module doc's "Which `$CODEX_HOME`" section.
///
/// An explicit [`CODEX_HOME_ENV`] pin is exact and returns only itself.
/// Otherwise: [`codex_home`]'s ambient home first, then every directory
/// directly under the pooled-profile root, sorted, de-duplicated by canonical
/// path. Homes that do not exist are kept (they contribute nothing), so the
/// result names what was consulted.
///
/// `home` is injectable for tests: with it given and `LOOM_CODEX_PROFILE_ROOT`
/// unset, the profile root is `<home>/.loom/codex-profiles`, so a test never
/// reaches the operator's real pool.
#[must_use]
pub fn codex_homes(home: Option<&Path>) -> Vec<PathBuf> {
    if let Some(pinned) = std::env::var_os(CODEX_HOME_ENV).map(PathBuf::from) {
        if !pinned.as_os_str().is_empty() {
            return vec![pinned];
        }
    }
    let mut homes: Vec<PathBuf> = codex_home(home).into_iter().collect();
    if let Some(root) = profile_root(home) {
        if let Ok(entries) = std::fs::read_dir(&root) {
            let mut profiles: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .collect();
            profiles.sort();
            homes.extend(profiles);
        }
    }
    let mut seen = HashSet::new();
    homes.retain(|h| seen.insert(h.canonicalize().unwrap_or_else(|_| h.clone())));
    homes
}

/// The pooled Codex profile root: the tokens-pool resolver when
/// `LOOM_CODEX_PROFILE_ROOT` is set or no `home` was injected, else
/// `<home>/.loom/codex-profiles` (the resolver's own default shape).
fn profile_root(home: Option<&Path>) -> Option<PathBuf> {
    match home {
        Some(home)
            if std::env::var_os(crate::tokens_pool::paths::CODEX_PROFILE_ROOT_ENV).is_none() =>
        {
            Some(home.join(".loom").join("codex-profiles"))
        }
        _ => crate::tokens_pool::paths::codex_profile_root(),
    }
}

/// Whether `path` is one this module is allowed to open: a file directly under
/// the `<codex_home>/sessions/` subtree whose name is `rollout-*.jsonl`.
///
/// The whole authorization check, in one place, so
/// [`tests::the_only_file_open_in_this_module_is_the_guarded_rollout_reader`]
/// has one predicate to pin rather than a scattered set of conditions.
#[must_use]
pub fn is_rollout_path(codex_home: &Path, path: &Path) -> bool {
    let sessions = codex_home.join(SESSIONS_DIR);
    if !path.starts_with(&sessions) {
        return false;
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(ROLLOUT_PREFIX) && n.ends_with(ROLLOUT_SUFFIX))
}

/// Every rollout file that could hold a session inside `window`, across every
/// home [`codex_homes`] names.
///
/// Each file appears once even when two homes reach it (a provisioned
/// profile's `sessions/` symlinks to the default account's, #8694).
#[must_use]
pub fn discover_rollouts(
    home: Option<&Path>,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> Vec<PathBuf> {
    discover_home_rollouts(home, window)
        .0
        .into_iter()
        .map(|(_, path)| path)
        .collect()
}

/// [`discover_rollouts`], paired with the home each path was found under —
/// the home [`read_rollout`]'s gate must check it against — and with whether
/// any home's walk came back incomplete (#14668; see [`rollouts_under`]).
fn discover_home_rollouts(
    home: Option<&Path>,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> (Vec<(PathBuf, PathBuf)>, bool) {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let mut incomplete = false;
    for codex_home in codex_homes(home) {
        let (paths, walk_incomplete) = rollouts_under(&codex_home, window);
        incomplete |= walk_incomplete;
        for path in paths {
            if seen.insert(path.canonicalize().unwrap_or_else(|_| path.clone())) {
                found.push((codex_home.clone(), path));
            }
        }
    }
    (found, incomplete)
}

/// Every rollout file that could hold a session inside `window`, under one
/// `$CODEX_HOME`, paired with whether the walk is incomplete (#14668).
///
/// Only `<sessions>/<YYYY>/<MM>/<DD>/` directories whose date falls inside the
/// window padded by [`DATE_PAD`] are descended into; `window: None` scans the
/// whole tree. Every returned path has passed [`is_rollout_path`] — that is
/// the authorization gate, and this is the only producer of paths
/// [`read_rollout`] is ever given.
///
/// A walk is incomplete when it cannot enumerate a candidate directory or
/// identify an eligible child. An absent `sessions/` tree contributes no
/// rollouts. Names outside the padded window are excluded before checking
/// their metadata or attempting to descend into them.
///
/// Sorted, so output is deterministic for tests and operator diffs.
fn rollouts_under(
    codex_home: &Path,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> (Vec<PathBuf>, bool) {
    let sessions = codex_home.join(SESSIONS_DIR);
    let allowed_dates = window.map(|(start, end)| {
        (
            (start - Duration::days(DATE_PAD)).date_naive(),
            (end + Duration::days(DATE_PAD)).date_naive(),
        )
    });
    let mut found = Vec::new();
    // sessions/<YYYY>/<MM>/<DD>/rollout-*.jsonl — three fixed levels.
    let (years, mut incomplete) = numeric_children(&sessions, true, |year| {
        allowed_dates.is_none_or(|(first, last)| (first.year()..=last.year()).contains(&year))
    });
    for (year_path, year) in years {
        let (months, unreadable) = numeric_children(&year_path, false, |month| {
            allowed_dates.is_none_or(|(first, last)| {
                (1..=12).contains(&month)
                    && (year != first.year() || month >= first.month() as i32)
                    && (year != last.year() || month <= last.month() as i32)
            })
        });
        incomplete |= unreadable;
        for (month_path, month) in months {
            let (days, unreadable) = numeric_children(&month_path, false, |day| {
                allowed_dates.is_none_or(|(first, last)| {
                    NaiveDate::from_ymd_opt(year, month as u32, day as u32)
                        .is_some_and(|date| (first..=last).contains(&date))
                })
            });
            incomplete |= unreadable;
            for (day_path, _) in days {
                let Ok(entries) = std::fs::read_dir(&day_path) else {
                    incomplete = true;
                    continue;
                };
                for entry in entries {
                    let Ok(entry) = entry else {
                        incomplete = true;
                        continue;
                    };
                    let path = entry.path();
                    if !is_rollout_path(codex_home, &path) {
                        continue;
                    }
                    match path.metadata() {
                        Ok(metadata) if metadata.is_file() => found.push(path),
                        Ok(_) => {}
                        Err(_) => incomplete = true,
                    }
                }
            }
        }
    }
    found.sort();
    (found, incomplete)
}

/// Enumerate numerically named directories that could contain candidate
/// rollouts. Check eligibility before metadata, so failures on irrelevant
/// names cannot affect the result. A failed entry read has no known name
/// to exclude and makes enumeration incomplete.
fn numeric_children(
    dir: &Path,
    missing_is_empty: bool,
    eligible: impl Fn(i32) -> bool,
) -> (Vec<(PathBuf, i32)>, bool) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            return (Vec::new(), !missing_is_empty || error.kind() != std::io::ErrorKind::NotFound);
        }
    };
    let mut out = Vec::new();
    let mut incomplete = false;
    for entry in entries {
        let Ok(entry) = entry else {
            incomplete = true;
            continue;
        };
        let name = entry.file_name();
        let Some(value) = name
            .to_str()
            .and_then(|name| name.parse().ok())
            .filter(|v| eligible(*v))
        else {
            continue;
        };
        let path = entry.path();
        match path.metadata() {
            Ok(metadata) if metadata.is_dir() => out.push((path, value)),
            Ok(_) => {}
            Err(_) => incomplete = true,
        }
    }
    out.sort();
    (out, incomplete)
}

pub use crate::session_filter::SessionFilter;

/// One attributable Codex session, already decoded and folded — the shape both
/// [`tokens_by_model`] and [`sessions`] produce.
///
/// One row **per model** within a session, not one per session: a session that
/// switched models mid-run contributes one row each, because
/// [`fold_rollout`]'s delta accumulation can attribute each turn's usage to the
/// model that served it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexSessionUsage {
    /// `turn_context.model`, e.g. `gpt-5.6-sol`.
    pub model: String,
    /// `session_meta.model_provider`, e.g. `openai`. `None` for a rollout
    /// written before that field existed (pre-0.154.0).
    pub provider: Option<String>,
    /// `session_meta.cwd` verbatim.
    pub directory: String,
    /// `session_meta.session_id` — also the rollout filename's uuid.
    pub session_id: Option<String>,
    /// `session_meta.timestamp`, the session's creation instant.
    pub created_at: DateTime<Utc>,
    /// `input_tokens - cached_input_tokens - cache_write_input_tokens` (see
    /// the module doc's mapping).
    pub input: i64,
    /// `cached_input_tokens`.
    pub cache_read: i64,
    /// `cache_write_input_tokens` (#8966); `0` for a Codex that reports none.
    pub cache_write: i64,
    /// `output_tokens` — INCLUSIVE of `reasoning_output_tokens`.
    pub output: i64,
}

impl CodexSessionUsage {
    /// Whether this row recorded any token usage at all. Codex writes a
    /// `token_count` event with `info: null` on a turn that produced no usage,
    /// and a rollout can exist with no usage at all — a real artifact, but not
    /// usage, and folding it in would publish a fabricated `0`-token model
    /// badge for a model that was never billed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.input == 0 && self.cache_read == 0 && self.cache_write == 0 && self.output == 0
    }
}

/// The four cumulative counters one `token_count` event carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Counters {
    pub(crate) input: i64,
    pub(crate) cached_input: i64,
    /// `cache_write_input_tokens`, a subset of `input` (#8966).
    pub(crate) cache_write: i64,
    pub(crate) output: i64,
}

impl Counters {
    /// Read the three counters this module uses off a `total_token_usage`
    /// object. `reasoning_output_tokens` is deliberately NOT read: it is a
    /// subset of `output_tokens` (see the module doc's provenance survey), so
    /// reading it could only invite double-counting. `total_tokens` is not read
    /// either — it is redundant with the parts.
    pub(crate) fn from_total_usage(value: &serde_json::Value) -> Option<Self> {
        let count = |key: &str| value.get(key).and_then(serde_json::Value::as_i64);
        Some(Self {
            input: count("input_tokens")?,
            cached_input: count("cached_input_tokens").unwrap_or(0),
            cache_write: count("cache_write_input_tokens").unwrap_or(0),
            output: count("output_tokens").unwrap_or(0),
        })
    }

    /// The per-field increase from `self` to `next`, clamped at zero.
    ///
    /// Clamped rather than signed because these are cumulative counters that
    /// must only ever grow; a decrease (a format change, a compaction that
    /// rebases them) is unreadable, and treating it as negative usage would
    /// silently subtract real spend from a sibling model's row.
    /// Input that was neither a cache read nor a cache write — the disjoint
    /// `input` of Claude's vocabulary (#8966).
    pub(crate) fn uncached_input(self) -> i64 {
        (self.input - self.cached_input - self.cache_write).max(0)
    }

    pub(crate) fn delta(self, next: Self) -> Self {
        Self {
            input: (next.input - self.input).max(0),
            cached_input: (next.cached_input - self.cached_input).max(0),
            cache_write: (next.cache_write - self.cache_write).max(0),
            output: (next.output - self.output).max(0),
        }
    }
}

/// Incremental chunk returned by [`RolloutPath::read_capped_from`].
pub(crate) struct RolloutChunk {
    /// Complete `\n`-terminated lines read starting from the caller's offset.
    pub(crate) lines: Vec<String>,
    /// Trailing unterminated final line (if the file did not end in `\n`).
    pub(crate) trailing: Option<String>,
    /// Byte offset just past the last complete `\n`-terminated line.
    pub(crate) next_offset: u64,
    /// Rolling 64-byte fingerprint ending at `next_offset`.
    pub(crate) tail: BoundaryFingerprint,
    /// `true` when the read started from byte 0 (either requested or because
    /// the boundary fingerprint detected an in-place rewrite).
    pub(crate) was_reset: bool,
    /// Post-read file metadata from the open descriptor, when available.
    pub(crate) post_meta: Option<std::fs::Metadata>,
    /// Total raw bytes read in this call (for diagnostics/tests).
    pub(crate) bytes_read: u64,
}

struct RolloutRead {
    lines: Vec<String>,
    trailing: Option<String>,
    next_offset: u64,
    tail: BoundaryFingerprint,
    was_reset: bool,
    post_meta: Option<std::fs::Metadata>,
    bytes_read: u64,
    complete: bool,
}

/// Read one rollout file's lines starting from `offset`. **The whole file-open
/// surface of this module** (see the module doc's "Security" section): it
/// refuses any path [`is_rollout_path`] does not accept, so no
/// credential-bearing sibling of the `sessions/` tree can be opened even by a
/// caller that constructed a path by hand.
///
/// `None` when the path is not an authorized rollout or cannot be opened.
///
/// `max_bytes` is a ceiling on the total file size read: at most
/// `max_bytes.saturating_sub(start_offset) + 1` bytes are read from
/// `start_offset`, and a file larger than `max_bytes` yields `None`, so a
/// rollout that grew past a caller's size check between its `stat` and this
/// read is still never loaded whole. `u64::MAX` is no ceiling (the usage path,
/// which streams one file at a time).
fn read_rollout(
    codex_home: &Path,
    path: &Path,
    offset: u64,
    expected_tail: Option<BoundaryFingerprint>,
    max_bytes: u64,
) -> Option<RolloutRead> {
    if !is_rollout_path(codex_home, path) {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let (start_offset, was_reset, mut tail) = if offset > 0 {
        let fp = expected_tail.unwrap_or_default();
        if fp.verify_before_offset(&mut file, offset).ok()? {
            (offset, false, fp)
        } else {
            file.seek(SeekFrom::Start(0)).ok()?;
            (0, true, BoundaryFingerprint::default())
        }
    } else {
        (0, true, BoundaryFingerprint::default())
    };
    let remaining_limit = if max_bytes == u64::MAX {
        u64::MAX
    } else {
        max_bytes.saturating_sub(start_offset).saturating_add(1)
    };
    let mut reader = BufReader::new(file.take(remaining_limit));
    let mut lines = Vec::new();
    let mut trailing = None;
    let mut complete = true;
    let mut position = start_offset;
    let mut bytes_read = 0u64;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                bytes_read += n as u64;
                let ends_with_newline = buf.last() == Some(&b'\n');
                let trimmed_len = if ends_with_newline {
                    let len = buf.len() - 1;
                    if len > 0 && buf[len - 1] == b'\r' {
                        len - 1
                    } else {
                        len
                    }
                } else {
                    buf.len()
                };
                match std::str::from_utf8(&buf[..trimmed_len]) {
                    Ok(line) => {
                        if ends_with_newline {
                            position += n as u64;
                            tail.push(&buf);
                            lines.push(line.to_string());
                        } else {
                            trailing = Some(line.to_string());
                            break;
                        }
                    }
                    Err(_) => {
                        complete = false;
                        break;
                    }
                }
            }
            Err(_) => {
                complete = false;
                break;
            }
        }
    }
    let limited = reader.into_inner();
    if max_bytes != u64::MAX && limited.limit() == 0 {
        // `max_bytes + 1` total bytes were reached: the file is over the ceiling.
        return None;
    }
    let post_meta = limited.into_inner().metadata().ok();
    Some(RolloutRead {
        lines,
        trailing,
        next_offset: position,
        tail,
        was_reset,
        post_meta,
        bytes_read,
        complete,
    })
}

/// One authorized rollout path, paired with the home whose
/// [`is_rollout_path`] gate it passed. Only [`rollout_paths`] constructs one,
/// so [`RolloutPath::read_capped`] can only ever open a discovered rollout.
#[derive(Debug, Clone)]
pub struct RolloutPath {
    home: PathBuf,
    path: PathBuf,
}

impl RolloutPath {
    /// The rollout file's path, for `stat` and ledger keys.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read this rollout's lines through [`read_rollout`]'s guard, holding at
    /// most `max_bytes` of it: `None` when it is unreadable or larger than
    /// `max_bytes`.
    #[must_use]
    pub fn read_capped(&self, max_bytes: u64) -> Option<Vec<String>> {
        read_rollout(&self.home, &self.path, 0, None, max_bytes).map(|mut read| {
            if let Some(trailing) = read.trailing {
                read.lines.push(trailing);
            }
            read.lines
        })
    }

    /// Incrementally read bytes appended from `offset` through [`read_rollout`]'s
    /// guard, enforcing `max_bytes` against total file size.
    #[must_use]
    pub(crate) fn read_capped_from(
        &self,
        offset: u64,
        expected_tail: Option<BoundaryFingerprint>,
        max_bytes: u64,
    ) -> Option<RolloutChunk> {
        read_rollout(&self.home, &self.path, offset, expected_tail, max_bytes).map(|read| {
            RolloutChunk {
                lines: read.lines,
                trailing: read.trailing,
                next_offset: read.next_offset,
                tail: read.tail,
                was_reset: read.was_reset,
                post_meta: read.post_meta,
                bytes_read: read.bytes_read,
            }
        })
    }
}

/// Every rollout across every [`codex_homes`] store that could hold a session
/// inside `window`, **unread**, for consumers that need the raw lines (the
/// `session.summary` adapter, [`crate::activity::codex_summary`]). The caller
/// stats each one and decides whether to read it, so an unchanged or
/// oversized rollout is never opened.
#[must_use]
pub fn rollout_paths(
    home: Option<&Path>,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> Vec<RolloutPath> {
    discover_home_rollouts(home, window)
        .0
        .into_iter()
        .map(|(home, path)| RolloutPath { home, path })
        .collect()
}

/// Fold one rollout's lines into per-model rows.
///
/// The whole of this module's arithmetic, split out so it can be driven
/// directly from literal lines in a test without a filesystem — and so the
/// mapping documented at the module level has exactly one implementation.
///
/// Returns an empty `Vec` for a rollout that is unattributable, carries no
/// usage, or names no model: the caller collapses that to `None` (see
/// [`tokens_by_model`]'s "unknown != zero" contract).
#[must_use]
pub fn fold_rollout(
    lines: &[String],
    filter: &SessionFilter,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> Vec<CodexSessionUsage> {
    fold_rollout_selected(lines, filter, window).rows
}

/// [`fold_rollout`]'s full outcome, keeping the evidence a by-id read needs
/// ([`lookup_ids`], #14664/#14668). A `selected` rollout passed both the
/// filter and window. A `discarded` nonblank JSON line could carry identity,
/// window, or usage evidence, so a read like that cannot establish absence.
struct FoldedRollout {
    selected: bool,
    discarded: bool,
    rows: Vec<CodexSessionUsage>,
}

/// Incremental per-rollout folding state, independent of `filter` and
/// `window`, so a rollout file's lines can be folded once and appended to on
/// subsequent passes as new lines arrive.
#[derive(Debug, Clone, Default)]
pub(crate) struct RolloutFoldState {
    pub(crate) directory: Option<String>,
    provider: Option<String>,
    pub(crate) session_id: Option<String>,
    created_at: Option<DateTime<Utc>>,
    model: Option<String>,
    previous: Counters,
    by_model: BTreeMap<String, Counters>,
    discarded: bool,
    incomplete: bool,
}

impl RolloutFoldState {
    /// Fold one raw JSONL line into this rollout's running state.
    pub(crate) fn fold_line(&mut self, line: &str) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            self.discarded |= !line.trim().is_empty();
            return;
        };
        let payload = value.get("payload");
        match value.get("type").and_then(serde_json::Value::as_str) {
            Some("session_meta") => {
                let Some(payload) = payload else { return };
                self.directory = string_field(payload, "cwd");
                self.provider = string_field(payload, "model_provider");
                self.session_id =
                    string_field(payload, "session_id").or_else(|| string_field(payload, "id"));
                self.created_at = string_field(payload, "timestamp")
                    .or_else(|| string_field(&value, "timestamp"))
                    .and_then(|ts| parse_instant(&ts));
            }
            // The model in force for the turns that follow. A rollout that
            // switches models writes a new `turn_context`, which is what makes
            // the per-model split below honest rather than a whole-session
            // guess.
            Some("turn_context") => {
                if let Some(next) = payload.and_then(|p| string_field(p, "model")) {
                    self.model = Some(next);
                }
            }
            Some("event_msg") => {
                let Some(payload) = payload else { return };
                if payload.get("type").and_then(serde_json::Value::as_str) != Some("token_count") {
                    return;
                }
                // `info: null` is Codex's own "no usage on this turn" — a
                // reading of silence, so it advances nothing.
                let Some(current) = payload
                    .get("info")
                    .and_then(|info| info.get("total_token_usage"))
                    .and_then(Counters::from_total_usage)
                else {
                    return;
                };
                let delta = self.previous.delta(current);
                self.previous = current;
                // Never guess a model name: usage observed before any
                // `turn_context` named a model is unattributable and dropped.
                let Some(model) = self.model.as_ref() else {
                    return;
                };
                let entry = self.by_model.entry(model.clone()).or_default();
                entry.input += delta.input;
                entry.cached_input += delta.cached_input;
                entry.cache_write += delta.cache_write;
                entry.output += delta.output;
            }
            _ => {}
        }
    }

    /// Project this rollout's folded state against `filter` and `window`.
    fn select(
        &self,
        filter: &SessionFilter,
        window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    ) -> FoldedRollout {
        let Some(directory) = self.directory.as_ref() else {
            return FoldedRollout {
                selected: false,
                discarded: self.discarded,
                rows: Vec::new(),
            };
        };
        if !filter.matches(directory, self.session_id.as_deref()) {
            return FoldedRollout {
                selected: false,
                discarded: self.discarded,
                rows: Vec::new(),
            };
        }
        // `session_meta.timestamp` is present in every observed rollout; one
        // without a decodable instant is unattributable to a window, so it is
        // dropped rather than assumed to be inside it.
        let Some(created_at) = self.created_at else {
            return FoldedRollout {
                selected: false,
                discarded: self.discarded,
                rows: Vec::new(),
            };
        };
        if let Some((start, end)) = window {
            if created_at < start || created_at > end {
                return FoldedRollout {
                    selected: false,
                    discarded: self.discarded,
                    rows: Vec::new(),
                };
            }
        }
        FoldedRollout {
            selected: true,
            discarded: self.discarded,
            rows: self
                .by_model
                .iter()
                .map(|(model, counters)| CodexSessionUsage {
                    model: model.clone(),
                    provider: self.provider.clone(),
                    directory: directory.clone(),
                    session_id: self.session_id.clone(),
                    created_at,
                    // Keep Claude's DISJOINT vocabulary: Codex's `input_tokens`
                    // includes its `cached_input_tokens`, so the cached part is moved
                    // to `cache_read` rather than counted twice.
                    input: counters.uncached_input(),
                    cache_read: counters.cached_input,
                    cache_write: counters.cache_write,
                    output: counters.output,
                })
                .filter(|row| !row.is_empty())
                .collect(),
        }
    }

    /// Per-model usage rows for the rollout's own `cwd` (used by
    /// `activity::codex_summary` without re-folding from byte 0).
    pub(crate) fn rows_for_own_directory(&self) -> Vec<CodexSessionUsage> {
        let Some(cwd) = self.directory.as_deref() else {
            return Vec::new();
        };
        self.select(&SessionFilter::directories(&[cwd.into()]), None)
            .rows
    }
}

fn fold_rollout_selected(
    lines: &[String],
    filter: &SessionFilter,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> FoldedRollout {
    let mut state = RolloutFoldState::default();
    for line in lines {
        state.fold_line(line);
    }
    state.select(filter, window)
}

/// Upper bound on cached rollout cursors kept in memory.
const MAX_CACHED_ROLLOUTS: usize = 16_384;

#[derive(Debug, Clone, Default)]
struct CachedRollout {
    cursor: FileCursor,
    tail: BoundaryFingerprint,
    state: RolloutFoldState,
    trailing: Option<String>,
}

impl CachedRollout {
    fn effective_state(&self) -> RolloutFoldState {
        let mut state = self.state.clone();
        if let Some(trailing) = self.trailing.as_deref() {
            state.fold_line(trailing);
        }
        state
    }
}

#[derive(Debug, Default)]
struct RolloutCursorCache {
    entries: HashMap<PathBuf, CachedRollout>,
    #[cfg(test)]
    opens: u64,
    #[cfg(test)]
    bytes_read: u64,
}

impl RolloutCursorCache {
    fn evict_if_full(&mut self) {
        if self.entries.len() <= MAX_CACHED_ROLLOUTS {
            return;
        }
        let target = MAX_CACHED_ROLLOUTS / 2;
        let mut by_age: Vec<(Option<std::time::SystemTime>, PathBuf)> = self
            .entries
            .iter()
            .map(|(k, v)| (v.cursor.mtime, k.clone()))
            .collect();
        by_age.sort_by_key(|(mtime, _)| *mtime);
        let drop_count = self.entries.len().saturating_sub(target);
        for (_, key) in by_age.into_iter().take(drop_count) {
            self.entries.remove(&key);
        }
    }
}

static ROLLOUT_CACHE: OnceLock<Mutex<RolloutCursorCache>> = OnceLock::new();

fn rollout_cache() -> &'static Mutex<RolloutCursorCache> {
    ROLLOUT_CACHE.get_or_init(|| Mutex::new(RolloutCursorCache::default()))
}

/// Read and incrementally fold one rollout through the process-global
/// [`FileCursor`] cache: unchanged files are never opened, appended files read
/// only bytes after `cursor.offset`, and truncated/replaced files reset to
/// byte 0.
fn read_cached_rollout(codex_home: &Path, path: &Path) -> Option<RolloutFoldState> {
    read_cached_rollout_in(rollout_cache(), codex_home, path)
}

fn read_cached_rollout_in(
    cache_mutex: &Mutex<RolloutCursorCache>,
    codex_home: &Path,
    path: &Path,
) -> Option<RolloutFoldState> {
    if !is_rollout_path(codex_home, path) {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());

    let (offset, expected_tail, is_reset) = {
        let cache = cache_mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match cache.entries.get(&key) {
            Some(entry) => match entry.cursor.classify(&meta) {
                CursorAction::Unchanged => return Some(entry.effective_state()),
                CursorAction::Append(offset) => (offset, Some(entry.tail), false),
                CursorAction::Reset => (0, None, true),
            },
            None => (0, None, true),
        }
    };

    let Some(read) = read_rollout(codex_home, path, offset, expected_tail, u64::MAX) else {
        if is_reset {
            let mut cache = cache_mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.entries.remove(&key);
        }
        return None;
    };
    let final_meta = read.post_meta.as_ref().unwrap_or(&meta);

    let mut cache = cache_mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    #[cfg(test)]
    {
        cache.opens += 1;
        cache.bytes_read += read.bytes_read;
    }
    #[cfg(not(test))]
    let _ = read.bytes_read;

    if is_reset || read.was_reset {
        let mut state = RolloutFoldState::default();
        for line in &read.lines {
            state.fold_line(line);
        }
        state.incomplete = !read.complete;
        let entry = CachedRollout {
            cursor: FileCursor::from_meta(read.next_offset, final_meta),
            tail: read.tail,
            state,
            trailing: read.trailing,
        };
        let out = entry.effective_state();
        cache.entries.insert(key, entry);
        cache.evict_if_full();
        Some(out)
    } else {
        let new_id = FileCursor::from_meta(0, final_meta).identity;
        if let Some(entry) = cache.entries.get_mut(&key) {
            if entry.cursor.offset == offset
                && (entry.cursor.identity.is_none() || entry.cursor.identity == new_id)
            {
                for line in &read.lines {
                    entry.state.fold_line(line);
                }
                entry.state.incomplete |= !read.complete;
                entry.cursor.offset = read.next_offset;
                entry.cursor.update_meta(final_meta);
                entry.tail = read.tail;
                entry.trailing = read.trailing;
            }
            return Some(entry.effective_state());
        }
        // Entry was evicted while we read: fall back to a full read so no
        // prefix lines are lost.
        drop(cache);
        let full = read_rollout(codex_home, path, 0, None, u64::MAX)?;
        let full_meta = full.post_meta.as_ref().unwrap_or(&meta);
        let mut state = RolloutFoldState::default();
        for line in &full.lines {
            state.fold_line(line);
        }
        state.incomplete = !full.complete;
        let entry = CachedRollout {
            cursor: FileCursor::from_meta(full.next_offset, full_meta),
            tail: full.tail,
            state,
            trailing: full.trailing,
        };
        let out = entry.effective_state();
        let mut cache = cache_mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        #[cfg(test)]
        {
            cache.opens += 1;
            cache.bytes_read += full.bytes_read;
        }
        cache.entries.insert(key, entry);
        cache.evict_if_full();
        Some(out)
    }
}

/// A non-empty, trimmed string field, or `None` — the "omit rather than guess"
/// contract every reader in this tree follows.
pub(crate) fn string_field(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Parse an RFC3339 instant into UTC. `None` — never "now" — for anything that
/// does not parse.
pub(crate) fn parse_instant(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Every attributable session row across every [`codex_homes`] rollout store, sorted
/// oldest-first.
///
/// The listing counterpart of [`tokens_by_model`], for the `codex-usage` CLI's
/// backfill path: an operator reconciling a past window needs the per-session
/// rows (and their session ids and providers), not only the folded totals.
///
/// `home` is injectable for tests (see [`codex_home`]); production passes
/// `None`.
#[must_use]
pub fn sessions(
    filter: &SessionFilter,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    home: Option<&Path>,
) -> Vec<CodexSessionUsage> {
    let mut all: Vec<CodexSessionUsage> = discover_home_rollouts(home, window)
        .0
        .into_iter()
        .filter_map(|(root, path)| read_cached_rollout(&root, &path))
        .flat_map(|state| state.select(filter, window).rows)
        .collect();
    all.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.model.cmp(&b.model))
    });
    all
}

/// Per-`(model, speed, service_tier)` token totals for `filter` across
/// every [`codex_homes`] rollout store (Issue #8594) — the Codex counterpart of
/// [`crate::opencode_usage::tokens_by_model`], reached through the
/// runtime-dispatch seam in [`crate::usage_source`].
///
/// `window`, when given, is used exactly as passed with no internal slack —
/// the caller (a sweep's whole-run window vs. a role tick's few minutes)
/// already knows what slack its own cadence needs. It additionally bounds the
/// directory scan (see [`discover_rollouts`]).
///
/// `None` — never `Some(vec![])` — when no rollout store was found at all, or
/// when nothing attributable was found in it: "unknown != zero", the same
/// contract the Claude and OpenCode readers follow.
#[must_use]
pub fn tokens_by_model(
    filter: &SessionFilter,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    home: Option<&Path>,
) -> Option<Vec<ModelUsageTotals>> {
    fold_sessions(sessions(filter, window, home))
}

/// The usage rows or the reason a by-id Codex read could not produce them —
/// the rollout-store counterpart of [`crate::opencode_usage::IdLookup`], so
/// `usage_source::native_close_usage` can say WHY a Codex run closed without
/// usage (#14664) instead of one undifferentiated "nothing attributable".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdLookup {
    /// The named sessions' attributable per-model rows.
    Found(Vec<ModelUsageTotals>),
    /// No rollout store held a readable candidate rollout: the store side of
    /// the read failed (absent — nothing discovered in the window's date
    /// directories — or unreadable), so no conclusion about the ids follows.
    NoStore,
    /// Every candidate rollout was read and none was selected by the
    /// id + window key.
    NotFound,
    /// A named rollout was selected by the whole key but recorded no tokens.
    NoUsage,
}

/// Read the sessions named in `ids` once and preserve the evidence for a
/// missing result (#14664), mirroring [`crate::opencode_usage::lookup_ids`].
///
/// The key is id + window, exactly as a step's read has been since #14540:
/// `window` bounds the date-directory scan and each rollout's
/// `session_meta.timestamp`. There is deliberately NO directory retry on an
/// id miss — a directory-keyed second read could fold a sibling launch's
/// spend into this one, the hazard #14540 already ruled out.
///
/// #14668: a miss is only "confirmed absence" when every candidate read was
/// COMPLETE. A date directory the walk could not enumerate, a rollout whose
/// byte stream stopped mid-read (#14664) and a rollout with a line dropped as
/// unparseable JSON each leave the requested session's identity or usage
/// unknown, so the miss routes to [`IdLookup::NoStore`] — "investigate the
/// store" — rather than `NotFound`/`NoUsage`. Rows always win first: a valid
/// usage result keeps its totals whatever else the store failed to yield.
#[must_use]
pub fn lookup_ids(
    ids: &[String],
    window: (DateTime<Utc>, DateTime<Utc>),
    home: Option<&Path>,
) -> IdLookup {
    if ids.is_empty() {
        return IdLookup::NotFound;
    }
    let filter = SessionFilter::ids(ids);
    let mut rows: Vec<CodexSessionUsage> = Vec::new();
    let mut selected = false;
    let mut read_any = false;
    let mut read_incomplete = false;
    let (candidates, walk_incomplete) = discover_home_rollouts(home, Some(window));
    read_incomplete |= walk_incomplete;
    for (root, path) in candidates {
        let Some(state) = read_cached_rollout(&root, &path).filter(|state| !state.incomplete)
        else {
            read_incomplete = true;
            continue;
        };
        read_any = true;
        let folded = state.select(&filter, Some(window));
        selected |= folded.selected;
        read_incomplete |= folded.discarded;
        rows.extend(folded.rows);
    }
    if let Some(totals) = fold_sessions(rows) {
        return IdLookup::Found(totals);
    }
    if read_incomplete || !read_any {
        IdLookup::NoStore
    } else if selected {
        IdLookup::NoUsage
    } else {
        IdLookup::NotFound
    }
}

/// Fold already-selected session rows into per-model totals.
///
/// Split out so a test can drive it from literal rows, and so the `codex-usage`
/// CLI can list the rows AND print their totals from one read.
#[must_use]
pub fn fold_sessions(
    sessions: impl IntoIterator<Item = CodexSessionUsage>,
) -> Option<Vec<ModelUsageTotals>> {
    let mut totals: BTreeMap<String, ModelUsageTotals> = BTreeMap::new();
    for session in sessions.into_iter().filter(|s| !s.is_empty()) {
        let entry = totals
            .entry(session.model.clone())
            .or_insert_with(|| ModelUsageTotals {
                model: session.model.clone(),
                speed: DEFAULT_BUCKET.to_string(),
                service_tier: DEFAULT_BUCKET.to_string(),
                ..ModelUsageTotals::default()
            });
        entry.input = entry.input.saturating_add(session.input);
        entry.cache_read = entry.cache_read.saturating_add(session.cache_read);
        // Codex reports cache writes with no TTL (#8966): the 5-minute bucket
        // is the TTL-less default; `cache_write_1h` stays `0`, never a
        // fabricated split.
        entry.cache_write_5m = entry.cache_write_5m.saturating_add(session.cache_write);
        entry.output = entry.output.saturating_add(session.output);
    }
    (!totals.is_empty()).then(|| totals.into_values().collect())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
