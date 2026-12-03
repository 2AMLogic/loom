//! Runtime session identity for `loom.role_attempt` and `loom.runtime.run`
//! spans (#16652).
//!
//! Records two metadata-only attributes when a launch is confirmed to have
//! reached a runtime session:
//! - `loom.runtime.session_id`: the Claude Code UUID, Codex rollout session id,
//!   or OpenCode `session.id` row key;
//! - `loom.runtime.session_store`: a closed, path-free store identifier
//!   (`claude-projects`, `claude-seat:<name>`, `codex-profile:<name>`,
//!   `codex-sessions`, `opencode-db:<ver>`, `opencode-seat:<name>`,
//!   `opencode-db`, `opencode-db:ephemeral`).
//!
//! Together with the span resource's `host.name` / `host.id`, these let a
//! downstream scorer locate the exact archived transcript/rollout/DB slice
//! without putting any filesystem path or transcript bytes in telemetry.
//!
//! Evidence comes solely from the launch's own isolated output and runtime
//! state (never a shared whole-log scan), and an attempt that never reached a
//! session (e.g. a preflight refusal) leaves both attributes unset.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

pub use crate::telemetry::trace::journal::role_session::{
    RuntimeSession, KEYS, SESSION_ID, SESSION_STORE,
};
use crate::telemetry::trace::TraceAttributes;
use crate::worker_spawn::egress_proxy::rotation::is_account_name;

/// Short read-only lock timeout for primary-key lookups in `opencode.db`:
/// `session(id)` is indexed, so an uncontended lookup finishes in <1 ms; a
/// bounded timeout keeps span close from stalling on a busy writer.
const OPENCODE_LOOKUP_TIMEOUT: Duration = Duration::from_millis(200);

thread_local! {
    static NOTED: RefCell<Option<RuntimeSession>> = const { RefCell::new(None) };
}

/// Drop any note left behind so a role tick starts clean.
pub(super) fn clear() {
    NOTED.with(|slot| slot.borrow_mut().take());
}

/// Note the confirmed session identity for this thread's closing role tick.
pub fn note(session: Option<RuntimeSession>) {
    NOTED.with(|slot| {
        *slot.borrow_mut() = session;
    });
}

/// Take this tick's noted session identity.
pub(super) fn take() -> Option<RuntimeSession> {
    NOTED.with(|slot| slot.borrow_mut().take())
}

/// Launch-scoped evidence used to confirm whether a runtime session started and
/// identify both its session ID and store.
#[derive(Debug, Clone, Default)]
pub struct LaunchSessionEvidence<'a> {
    /// Runtime known at launch (`claude`, `codex`, `opencode`, ...).
    pub runtime: Option<&'a str>,
    /// Isolated log region appended by this launch only (after the tick anchor
    /// or `sweep_id=<id>` header). Never a whole shared log file.
    pub log_region: Option<&'a str>,
    /// Pinned (`LOOM_CLAUDE_SESSION_ID`) or resumed (`LOOM_RESUME_SESSION_ID`)
    /// Claude UUID assigned to this launch.
    pub claude_session_id: Option<&'a str>,
    /// `true` when `claude_session_id` came from a resume (where the `.jsonl`
    /// file already existed before this launch).
    pub claude_resumed: bool,
    /// Codex profile/account name known from launch or span metadata.
    pub codex_account: Option<&'a str>,
    /// Codex `CODEX_HOME` directory if known for this launch.
    pub codex_home: Option<&'a Path>,
    /// Path to this launch's live-captured Codex resume handle file, if any.
    pub codex_handle_file: Option<&'a Path>,
}

/// Owned counterpart of [`LaunchSessionEvidence`] for call sites that read the
/// log region and lock/ledger metadata once before passing it into lifecycle
/// close helpers.
#[derive(Debug, Clone, Default)]
pub struct OwnedSessionEvidence {
    pub runtime: Option<String>,
    pub log_region: Option<String>,
    pub claude_session_id: Option<String>,
    pub claude_resumed: bool,
    pub codex_account: Option<String>,
    pub codex_home: Option<PathBuf>,
    pub codex_handle_file: Option<PathBuf>,
}

impl OwnedSessionEvidence {
    #[must_use]
    pub fn as_ref(&self) -> LaunchSessionEvidence<'_> {
        LaunchSessionEvidence {
            runtime: self.runtime.as_deref(),
            log_region: self.log_region.as_deref(),
            claude_session_id: self.claude_session_id.as_deref(),
            claude_resumed: self.claude_resumed,
            codex_account: self.codex_account.as_deref(),
            codex_home: self.codex_home.as_deref(),
            codex_handle_file: self.codex_handle_file.as_deref(),
        }
    }
}

/// Isolate the lines belonging to one `sweep_id` dispatch inside a shared
/// per-item log (`step-<role>-<item>.log` or `sweep-issue-<N>.log`): after its
/// `==== loom-daemon dispatch: … sweep_id=<id>` header line, up to the next
/// dispatch header (if any). Returns `None` when the anchor is absent.
#[must_use]
pub fn isolate_dispatch_region<'a>(contents: &'a str, sweep_id: &str) -> Option<&'a str> {
    if sweep_id.is_empty() {
        return None;
    }
    let anchor = format!("sweep_id={sweep_id}");
    let tail = crate::api_keys_pool::ingest::region_after(contents, &anchor)?;
    let body = match tail.find('\n') {
        Some(nl) => &tail[nl + 1..],
        None => "",
    };
    const NEXT_HEADER: &str = "\n==== loom-daemon dispatch:";
    Some(match body.find(NEXT_HEADER) {
        Some(end) => &body[..end],
        None => body,
    })
}

/// Isolate the lines belonging to one role-runner tick inside a shared
/// per-role log (`role-<role>.log`): after its `tick_anchor` header line, up
/// to the next `==== loom-daemon role_runner:` header (if any). Returns `None`
/// when the anchor is absent.
#[must_use]
pub fn isolate_role_tick_region<'a>(contents: &'a str, tick_anchor: &str) -> Option<&'a str> {
    if tick_anchor.is_empty() {
        return None;
    }
    let tail = crate::api_keys_pool::ingest::region_after(contents, tick_anchor)?;
    let body = match tail.find('\n') {
        Some(nl) => &tail[nl + 1..],
        None => "",
    };
    const NEXT_HEADER: &str = "\n==== loom-daemon role_runner:";
    Some(match body.find(NEXT_HEADER) {
        Some(end) => &body[..end],
        None => body,
    })
}

/// Resolve a confirmed [`RuntimeSession`] from `evidence` alone (for a launch
/// with no `loom.runtime.run` span).
#[must_use]
pub fn resolve(evidence: &LaunchSessionEvidence<'_>) -> Option<RuntimeSession> {
    resolve_with_run_attributes(evidence, &TraceAttributes::new())
}

/// Resolve a confirmed [`RuntimeSession`] from `evidence`, enriched with
/// runtime/account metadata already stamped on the launch's `loom.runtime.run`
/// span.
#[must_use]
pub fn resolve_with_run_attributes(
    evidence: &LaunchSessionEvidence<'_>,
    run_attrs: &TraceAttributes,
) -> Option<RuntimeSession> {
    let runtime = effective_runtime(evidence, run_attrs);
    let span_codex_account = (runtime.as_deref() == Some("codex"))
        .then(|| {
            run_attrs
                .get(crate::observability::llm_account::CODEX_KEY)
                .or_else(|| run_attrs.get(crate::observability::llm_account::KEY))
                .map(String::as_str)
        })
        .flatten();
    let codex_account = evidence.codex_account.or(span_codex_account);

    match runtime.as_deref() {
        Some("claude") => resolve_claude(evidence),
        Some("codex") => resolve_codex(evidence, codex_account),
        Some("opencode") => resolve_opencode(evidence),
        None => resolve_opencode(evidence)
            .or_else(|| resolve_codex(evidence, codex_account))
            .or_else(|| resolve_claude(evidence)),
        Some(_) => None,
    }
}

fn clean_runtime(value: Option<&str>) -> Option<&str> {
    value
        .map(str::trim)
        .filter(|r| !r.is_empty() && !r.eq_ignore_ascii_case("unknown"))
}

fn effective_runtime(
    evidence: &LaunchSessionEvidence<'_>,
    run_attrs: &TraceAttributes,
) -> Option<String> {
    if let Some(rt) = clean_runtime(evidence.runtime) {
        return Some(rt.to_ascii_lowercase());
    }
    if let Some(rt) = clean_runtime(run_attrs.get("loom.runtime").map(String::as_str)) {
        return Some(rt.to_ascii_lowercase());
    }
    let region = evidence.log_region?;
    if let Some(attr) = crate::launch_record::last_launch_runtime(region) {
        if let Some(rt) = clean_runtime(Some(attr.runtime.as_str())) {
            return Some(rt.to_ascii_lowercase());
        }
    }
    if let Some(rt) = crate::launch_record::last_resolved_runtime(region) {
        if let Some(rt) = clean_runtime(Some(rt.as_str())) {
            return Some(rt.to_ascii_lowercase());
        }
    }
    parse_cli_start_runtime(region)
}

/// Parse the runtime from a line-anchored `# LOOM_CLI_START runtime=<rt>`.
#[must_use]
pub fn parse_cli_start_runtime(log_region: &str) -> Option<String> {
    log_region.lines().rev().find_map(|line| {
        let rest = line.trim_start().strip_prefix("# LOOM_CLI_START")?;
        rest.split_whitespace().find_map(|tok| {
            tok.strip_prefix("runtime=")
                .and_then(|rt| clean_runtime(Some(rt)))
                .map(str::to_ascii_lowercase)
        })
    })
}

/// Whether `log_region` contains a line-anchored `# LOOM_CLI_START` marker
/// (optionally matching `runtime`).
#[must_use]
pub fn log_has_cli_start(log_region: &str, runtime: Option<&str>) -> bool {
    log_region.lines().any(|line| {
        let Some(rest) = line.trim_start().strip_prefix("# LOOM_CLI_START") else {
            return false;
        };
        match runtime {
            None => true,
            Some(want) => rest.split_whitespace().any(|tok| {
                tok.strip_prefix("runtime=")
                    .is_some_and(|rt| rt.eq_ignore_ascii_case(want))
            }),
        }
    })
}

/// Parse the account name from a line-anchored `# LOOM_ACCOUNT name=<name>`
/// marker written by `spawn-codex.sh`.
#[must_use]
pub fn parse_loom_account(log_region: &str) -> Option<String> {
    log_region.lines().rev().find_map(|line| {
        let rest = line.trim_start().strip_prefix("# LOOM_ACCOUNT")?;
        rest.split_whitespace().find_map(|tok| {
            let name = tok.strip_prefix("name=")?;
            is_account_name(name).then(|| name.to_owned())
        })
    })
}

fn resolve_claude(evidence: &LaunchSessionEvidence<'_>) -> Option<RuntimeSession> {
    let id = evidence
        .claude_session_id
        .map(str::trim)
        .filter(|id| crate::roll_pause::resume::valid_session_id(id))?;
    // A resumed Claude session's `.jsonl` already existed on disk before this
    // launch; require `# LOOM_CLI_START runtime=claude` in this launch's own
    // output so a preflight refusal on a resume does not claim a session ran.
    if evidence.claude_resumed
        && evidence
            .log_region
            .is_some_and(|region| !log_has_cli_start(region, Some("claude")))
    {
        return None;
    }
    let host_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".claude")));
    let seat_root = crate::tokens_pool::claude_seat::seat_root();
    let store = locate_claude_session_store(id, host_dir.as_deref(), seat_root.as_deref())?;
    RuntimeSession::new(id, store)
}

/// Confirm `session_id` has a `<session_id>.jsonl` transcript file on disk and
/// return its path-free store label (`claude-projects` or
/// `claude-seat:<name>`). Returns `None` if no matching transcript exists.
#[must_use]
pub fn locate_claude_session_store(
    session_id: &str,
    host_dir: Option<&Path>,
    seat_root: Option<&Path>,
) -> Option<String> {
    if !crate::roll_pause::resume::valid_session_id(session_id) {
        return None;
    }
    if host_dir.is_some_and(|dir| claude_project_transcript_exists(dir, session_id)) {
        return Some("claude-projects".to_owned());
    }
    let root = seat_root?;
    let mut names: Vec<String> = std::fs::read_dir(root)
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| crate::tokens_pool::claude_seat::is_seat(root, n))
        .collect();
    names.sort();
    for name in names {
        let home = crate::tokens_pool::claude_seat::home_dir(root, &name);
        if claude_project_transcript_exists(&home, session_id) && is_account_name(&name) {
            return Some(format!("claude-seat:{name}"));
        }
    }
    None
}

fn claude_project_transcript_exists(config_dir: &Path, session_id: &str) -> bool {
    let filename = format!("{session_id}.jsonl");
    std::fs::read_dir(config_dir.join("projects")).is_ok_and(|entries| {
        entries
            .filter_map(Result::ok)
            .any(|e| e.path().join(&filename).is_file())
    })
}

fn resolve_codex(
    evidence: &LaunchSessionEvidence<'_>,
    codex_account: Option<&str>,
) -> Option<RuntimeSession> {
    let handle = evidence
        .codex_handle_file
        .and_then(crate::roll_pause::resume::read_handle);
    let session_id = match evidence.log_region {
        Some(region) => {
            let ids = crate::usage_source::native_session_ids(region).codex;
            match ids.len() {
                1 => Some(ids[0].clone()),
                0 => handle
                    .as_ref()
                    .map(|h| h.session_id.as_str())
                    .filter(|id| crate::roll_pause::resume::valid_session_id(id))
                    .map(str::to_owned),
                _ => None,
            }
        }
        None => handle
            .as_ref()
            .map(|h| h.session_id.as_str())
            .filter(|id| crate::roll_pause::resume::valid_session_id(id))
            .map(str::to_owned),
    }?;
    let log_account = evidence.log_region.and_then(parse_loom_account);
    let account = codex_account
        .filter(|name| is_account_name(name))
        .or(log_account.as_deref())
        .or_else(|| {
            handle
                .as_ref()
                .and_then(|h| h.account.as_deref())
                .filter(|name| is_account_name(name))
        });
    let codex_home: Option<PathBuf> = evidence.codex_home.map(Path::to_path_buf).or_else(|| {
        handle
            .as_ref()
            .and_then(|h| h.session_store.as_deref())
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
    });
    let profile_root = codex_profiles_root();
    let store = classify_codex_store(account, codex_home.as_deref(), profile_root.as_deref());
    RuntimeSession::new(session_id, store)
}

fn codex_profiles_root() -> Option<PathBuf> {
    std::env::var_os("LOOM_CODEX_PROFILE_ROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".loom").join("codex-profiles")))
}

/// Path-free Codex store identifier: `codex-profile:<name>` for a pooled
/// profile, else `codex-sessions` for ambient `~/.codex/sessions`.
#[must_use]
pub fn classify_codex_store(
    account: Option<&str>,
    codex_home: Option<&Path>,
    profile_root: Option<&Path>,
) -> String {
    if let Some(name) = account.filter(|n| is_account_name(n)) {
        return format!("codex-profile:{name}");
    }
    if let Some(home) = codex_home {
        if let Some(root) = profile_root {
            if let Ok(rel) = home.strip_prefix(root) {
                if let Some(name) = rel
                    .components()
                    .next()
                    .and_then(|c| c.as_os_str().to_str())
                    .filter(|n| is_account_name(n))
                {
                    return format!("codex-profile:{name}");
                }
            }
        }
        if home
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            == Some("codex-profiles")
        {
            if let Some(name) = home
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| is_account_name(n))
            {
                return format!("codex-profile:{name}");
            }
        }
    }
    "codex-sessions".to_owned()
}

fn resolve_opencode(evidence: &LaunchSessionEvidence<'_>) -> Option<RuntimeSession> {
    let region = evidence.log_region?;
    let ids = crate::usage_source::native_session_ids(region).opencode;
    if ids.len() != 1 {
        return None;
    }
    let id = &ids[0];
    let seat_root = crate::tokens_pool::opencode_seat::seat_root();
    let candidates = opencode_session_db_candidates(seat_root.as_deref());
    let bin_hint = std::env::var_os("LOOM_OPENCODE_BIN")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let store =
        locate_opencode_session_store(id, &candidates, seat_root.as_deref(), bin_hint.as_deref());
    RuntimeSession::new(id, store)
}

fn opencode_session_db_candidates(seat_root: Option<&Path>) -> Vec<PathBuf> {
    if let Some(pinned) = std::env::var_os(crate::opencode_usage::OPENCODE_DB_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        return vec![pinned];
    }
    let mut out = Vec::new();
    // 1. Managed Loom OpenCode installs (`~/.loom/opt/opencode-<ver>/xdg/data/opencode/opencode.db`).
    if let Some(home) = dirs::home_dir() {
        let opt = home.join(".loom").join("opt");
        if let Ok(entries) = std::fs::read_dir(&opt) {
            let mut managed: Vec<PathBuf> = entries
                .flatten()
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .is_some_and(|n| n.starts_with("opencode-"))
                })
                .map(|e| {
                    e.path()
                        .join("xdg")
                        .join("data")
                        .join("opencode")
                        .join("opencode.db")
                })
                .filter(|p| p.is_file())
                .collect();
            managed.sort();
            out.extend(managed);
        }
    }
    // 2. Persistent OpenCode seats (`<seat_root>/<seat>/data/opencode/opencode.db`).
    if let Some(root) = seat_root {
        if let Ok(entries) = std::fs::read_dir(root) {
            let mut seats: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path().join("data").join("opencode").join("opencode.db"))
                .filter(|p| p.is_file())
                .collect();
            seats.sort();
            out.extend(seats);
        }
    }
    // 3. Ambient XDG default (`${XDG_DATA_HOME:-~/.local/share}/opencode/opencode.db`).
    let xdg = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".local").join("share")))
        .map(|d| d.join("opencode").join("opencode.db"));
    if let Some(path) = xdg.filter(|p| p.is_file()) {
        if !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// Find which OpenCode SQLite DB holds `session_id` (via an indexed
/// primary-key lookup) and return its path-free store label. Falls back to
/// `opencode-db:<ver>` from `bin_hint` or `opencode-db` when no DB holds it
/// locally.
#[must_use]
pub fn locate_opencode_session_store(
    session_id: &str,
    candidates: &[PathBuf],
    seat_root: Option<&Path>,
    bin_hint: Option<&Path>,
) -> String {
    for db in candidates {
        if opencode_db_has_session(db, session_id) {
            return classify_opencode_db_path(db, seat_root);
        }
    }
    if let Some(ver) = bin_hint.and_then(opencode_version_from_path) {
        return format!("opencode-db:{ver}");
    }
    "opencode-db".to_owned()
}

fn opencode_db_has_session(db_path: &Path, session_id: &str) -> bool {
    if !db_path.is_file() {
        return false;
    }
    let uri = crate::tokens_pool::monitor_db::read_only_uri(db_path);
    let Ok(conn) = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    ) else {
        return false;
    };
    let _ = conn.busy_timeout(OPENCODE_LOOKUP_TIMEOUT);
    conn.query_row("SELECT 1 FROM session WHERE id = ?1 LIMIT 1", [session_id], |_| Ok(()))
        .is_ok()
}

/// Extract a validated `<ver>` token from any path component shaped
/// `opencode-<ver>` (e.g. `~/.loom/opt/opencode-1.18.31/...`).
#[must_use]
pub fn opencode_version_from_path(path: &Path) -> Option<String> {
    path.components().find_map(|c| {
        let name = c.as_os_str().to_str()?;
        let ver = name.strip_prefix("opencode-")?;
        valid_version_token(ver).then(|| ver.to_owned())
    })
}

fn valid_version_token(ver: &str) -> bool {
    !ver.is_empty()
        && ver.len() <= 64
        && ver.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && ver
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// Path-free OpenCode store identifier from a matched `opencode.db` path.
#[must_use]
pub fn classify_opencode_db_path(db_path: &Path, seat_root: Option<&Path>) -> String {
    if let Some(root) = seat_root {
        if let Ok(rel) = db_path.strip_prefix(root) {
            if let Some(name) = rel
                .components()
                .next()
                .and_then(|c| c.as_os_str().to_str())
                .filter(|n| is_account_name(n))
            {
                return format!("opencode-seat:{name}");
            }
        }
    }
    if let Some(ver) = opencode_version_from_path(db_path) {
        return format!("opencode-db:{ver}");
    }
    if db_path
        .components()
        .any(|c| c.as_os_str().to_str() == Some("native-tools"))
    {
        return "opencode-db:ephemeral".to_owned();
    }
    "opencode-db".to_owned()
}

#[cfg(test)]
#[path = "role_session/tests.rs"]
mod tests;
