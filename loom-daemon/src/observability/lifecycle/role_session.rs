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
use crate::telemetry::trace::{journal::ActiveSpan, SpanName, TraceAttributes, TraceContext};
use crate::worker_spawn::egress_proxy::rotation::is_account_name;

/// Short read-only lock timeout for primary-key lookups in `opencode.db`:
/// `session(id)` is indexed, so an uncontended lookup finishes in <1 ms; a
/// bounded timeout keeps span close from stalling on a busy writer.
const OPENCODE_LOOKUP_TIMEOUT: Duration = Duration::from_millis(200);

/// Written by spawn-worker immediately before the adapter starts. A close can
/// use the evidence only for this exact span, even when siblings share a PID.
pub(crate) const SPAN_MARKER: &str = "# LOOM_SESSION_TRACEPARENT ";

const CODEX_STORE_MARKER: &str = "# LOOM_CODEX_SESSION_STORE ";

pub(crate) enum StoreHint {
    CodexStore(String),
    ClaudeAccount(String),
}

pub(crate) fn write_binding(
    log: &mut impl std::io::Write,
    target: &TraceContext,
    hint: Option<StoreHint>,
) -> std::io::Result<()> {
    writeln!(log, "{SPAN_MARKER}{}", target.traceparent())?;
    match hint {
        Some(StoreHint::CodexStore(store)) => writeln!(log, "{CODEX_STORE_MARKER}{store}"),
        Some(StoreHint::ClaudeAccount(account)) => {
            writeln!(log, "{}{account}", crate::sweep_registry::crash_signals::ACCOUNT_LOG_MARKER)
        }
        None => Ok(()),
    }
}

#[derive(Debug, Clone)]
pub(super) struct BoundSession {
    pub target: TraceContext,
    pub session: RuntimeSession,
}

thread_local! {
    static NOTED: RefCell<Option<BoundSession>> = const { RefCell::new(None) };
}

/// Drop any note left behind so a role tick starts clean.
pub(super) fn clear() {
    NOTED.with(|slot| slot.borrow_mut().take());
}

/// Note the confirmed session identity for this thread's closing role tick.
pub(super) fn note(session: Option<BoundSession>) {
    NOTED.with(|slot| {
        *slot.borrow_mut() = session;
    });
}

/// Take this tick's noted session identity.
pub(super) fn take() -> Option<BoundSession> {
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
    /// The code the launched child exited with, when the closing site saw it
    /// exit with one. Not session evidence: it names the run span's failure
    /// class beside `log_region` (#17686).
    pub exit_code: Option<i32>,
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
    pub exit_code: Option<i32>,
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
            exit_code: self.exit_code,
        }
    }
}

/// Isolate the lines belonging to one `sweep_id` dispatch inside a shared
/// per-item log (`step-<role>-<item>.log` or `sweep-issue-<N>.log`): after its
/// `==== loom-daemon dispatch: … sweep_id=<id>` header line, up to the next
/// dispatch header (if any). Returns `None` when the anchor is absent.
#[must_use]
pub fn isolate_dispatch_region<'a>(contents: &'a str, sweep_id: &str) -> Option<&'a str> {
    use crate::step_dispatch::outcome_ledger::{dispatch_section, DispatchSection};

    if sweep_id.is_empty() {
        return None;
    }
    match dispatch_section(contents, sweep_id) {
        DispatchSection::Section(body) => Some(body),
        DispatchSection::Absent | DispatchSection::Headerless(_) => None,
    }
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
    crate::role_runner::model_resolution::role_log_section(contents, tick_anchor)
}

/// A role runner that directly launched a childless attempt already knows its
/// context from role_command. Step roots are sweeps and have no such fallback.
pub(super) fn bind(
    evidence: &LaunchSessionEvidence<'_>,
    active: &[ActiveSpan],
    role_attempt: Option<&TraceContext>,
) -> Option<BoundSession> {
    let region = evidence.log_region.unwrap_or_default();
    let mut markers = region
        .match_indices(SPAN_MARKER)
        .filter(|(at, _)| *at == 0 || region[..*at].ends_with('\n'));
    let mut scoped = evidence.clone();
    let target = if let Some((at, _)) = markers.next() {
        if markers.next().is_some() {
            return None; // Multiple launches contributed to this evidence.
        }
        let (marker, body) = region[at + SPAN_MARKER.len()..].split_once('\n')?;
        let context = TraceContext::parse(marker.trim_end_matches('\r')).ok()?;
        scoped.log_region = Some(body);
        context
    } else {
        role_attempt?.clone()
    };
    let record = &active.iter().find(|s| s.record.context == target)?.record;
    if !matches!(record.name, SpanName::RuntimeRun | SpanName::RoleAttempt) {
        return None;
    }
    let session = resolve_with_run_attributes(&scoped, &record.attributes)?;
    Some(BoundSession { target, session })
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
    let run_runtime = clean_runtime(run_attrs.get("loom.runtime").map(String::as_str));
    if let (Some(expected), Some(actual)) = (clean_runtime(evidence.runtime), run_runtime) {
        if !expected.eq_ignore_ascii_case(actual) {
            return None;
        }
    }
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
        Some("claude") => {
            let account = run_attrs.get(crate::observability::llm_account::KEY);
            resolve_claude(evidence, account.map(String::as_str))
        }
        Some("codex") => resolve_codex(evidence, codex_account),
        Some("opencode") => resolve_opencode(evidence),
        None => resolve_opencode(evidence)
            .or_else(|| resolve_codex(evidence, codex_account))
            .or_else(|| resolve_claude(evidence, None)),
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
    log_region
        .lines()
        .rev()
        .find_map(cli_start_runtime)
        .map(str::to_ascii_lowercase)
}

pub(crate) fn cli_start_runtime(line: &str) -> Option<&str> {
    let mut words = line.trim_start().strip_prefix("# ")?.split_whitespace();
    if words.next()? != "LOOM_CLI_START" {
        return None;
    }
    words.find_map(|word| {
        word.strip_prefix("runtime=")
            .and_then(|rt| clean_runtime(Some(rt)))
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

fn resolve_claude(
    evidence: &LaunchSessionEvidence<'_>,
    span_account: Option<&str>,
) -> Option<RuntimeSession> {
    let id = evidence
        .claude_session_id
        .map(str::trim)
        .filter(|id| crate::roll_pause::resume::valid_session_id(id))?;
    // A resumed Claude session's `.jsonl` already existed on disk before this
    // launch; require `# LOOM_CLI_START runtime=claude` in this launch's own
    // output so a preflight refusal on a resume does not claim a session ran.
    if evidence.claude_resumed
        && !evidence.log_region.is_some_and(|region| {
            region
                .lines()
                .filter_map(cli_start_runtime)
                .any(|rt| rt.eq_ignore_ascii_case("claude"))
        })
    {
        return None;
    }
    let host_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".claude")));
    let seat_root = crate::tokens_pool::claude_seat::seat_root();
    // An adapter draw is in the bound log. The launcher logs its own draw
    // before the binding and stamps the selected account on the run span.
    let logged_account = evidence.log_region.and_then(parse_loom_account);
    let store = locate_claude_session_store(
        id,
        host_dir.as_deref(),
        seat_root.as_deref(),
        logged_account.as_deref().or(span_account),
    )?;
    RuntimeSession::new(id, store)
}

/// Confirm `session_id` has a `<session_id>.jsonl` transcript file on disk and
/// return its path-free store label (`claude-projects` or
/// `claude-seat:<name>`). Returns `None` if no matching transcript exists.
///
/// A known launch account pins the search to its registered seat home or,
/// for an unseated account, to the host. Without an account, exactly one
/// store must contain the transcript.
#[must_use]
pub fn locate_claude_session_store(
    session_id: &str,
    host_dir: Option<&Path>,
    seat_root: Option<&Path>,
    launch_account: Option<&str>,
) -> Option<String> {
    if !crate::roll_pause::resume::valid_session_id(session_id) {
        return None;
    }
    let mut found: Vec<String> = Vec::new();
    if host_dir.is_some_and(|dir| claude_project_transcript_exists(dir, session_id)) {
        found.push("claude-projects".to_owned());
    }
    if let Some(root) = seat_root {
        let mut names: Vec<String> = std::fs::read_dir(root)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| crate::tokens_pool::claude_seat::is_seat(root, n))
            .collect();
        names.sort();
        for name in names {
            let home = crate::tokens_pool::claude_seat::home_dir(root, &name);
            if claude_project_transcript_exists(&home, session_id) && is_account_name(&name) {
                found.push(format!("claude-seat:{name}"));
            }
        }
    }
    if let Some(account) = launch_account {
        if !is_account_name(account) {
            return None;
        }
        let selected = match seat_root {
            Some(root) if crate::tokens_pool::claude_seat::is_seat(root, account) => {
                format!("claude-seat:{account}")
            }
            _ => "claude-projects".to_owned(),
        };
        return found.contains(&selected).then_some(selected);
    }
    if found.len() == 1 {
        found.pop()
    } else {
        None
    }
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
        .and_then(crate::roll_pause::resume::read_handle)
        .filter(|h| h.runtime == "codex");
    let banner_ids = evidence
        .log_region
        .map(crate::usage_source::native_session_ids)
        .unwrap_or_default();
    let session_id = match banner_ids.codex.as_slice() {
        [id] => id,
        [] => &handle.as_ref()?.session_id,
        _ => return None,
    };
    if !crate::roll_pause::resume::valid_session_id(session_id) {
        return None;
    }
    let handle = handle.as_ref().filter(|h| h.session_id == *session_id);
    let log_account = evidence.log_region.and_then(parse_loom_account);
    let account = codex_account
        .filter(|name| is_account_name(name))
        .or(log_account.as_deref())
        .or_else(|| {
            handle
                .and_then(|h| h.account.as_deref())
                .filter(|name| is_account_name(name))
        });
    let codex_home: Option<PathBuf> = evidence.codex_home.map(Path::to_path_buf).or_else(|| {
        handle
            .and_then(|h| h.session_store.as_deref())
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
    });
    let profile_root = codex_profiles_root();
    let recorded = evidence
        .log_region
        .and_then(|r| r.lines().next())
        .and_then(|line| line.strip_prefix(CODEX_STORE_MARKER));
    let store = match recorded {
        Some(s)
            if s == "codex-sessions"
                || s.strip_prefix("codex-profile:")
                    .is_some_and(is_account_name) =>
        {
            s.to_owned()
        }
        Some(_) => return None,
        None => classify_codex_store(account, codex_home.as_deref(), profile_root.as_deref())?,
    };
    RuntimeSession::new(session_id, store)
}

fn codex_profiles_root() -> Option<PathBuf> {
    std::env::var_os("LOOM_CODEX_PROFILE_ROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".loom").join("codex-profiles")))
}

/// Path-free Codex store identifier: `codex-profile:<name>` for a pooled
/// profile and `codex-sessions` for ambient `~/.codex/sessions`. An explicit
/// home outside either archive location has no store label.
#[must_use]
pub fn classify_codex_store(
    account: Option<&str>,
    codex_home: Option<&Path>,
    profile_root: Option<&Path>,
) -> Option<String> {
    if let Some(home) = codex_home {
        if dirs::home_dir().is_some_and(|dir| home == dir.join(".codex")) {
            return Some("codex-sessions".into());
        }
        if home.parent()? != profile_root? {
            return None;
        }
        let name = home.file_name()?.to_str()?;
        return is_account_name(name).then(|| format!("codex-profile:{name}"));
    }
    Some(match account.filter(|n| *n != ".codex" && is_account_name(n)) {
        Some(name) => format!("codex-profile:{name}"),
        None => "codex-sessions".to_owned(),
    })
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
    let seat = parse_loom_seat(region);
    let store =
        locate_opencode_session_store(id, &candidates, seat_root.as_deref(), seat.as_deref())?;
    RuntimeSession::new(id, store)
}

fn opencode_session_db_candidates(seat_root: Option<&Path>) -> Vec<PathBuf> {
    // Shares the usage reader's bounded guarded-launch discovery and exact DB pin.
    let mut out = crate::opencode_usage::discover_opencode_dbs(None);
    if std::env::var_os(crate::opencode_usage::OPENCODE_DB_ENV).is_some() {
        return out;
    }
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

    out
}

/// Parse the seat name from the line-anchored `# LOOM_SEAT seat=<name>` marker
/// the launcher writes when a launch is routed into a registered OpenCode seat.
#[must_use]
pub fn parse_loom_seat(log_region: &str) -> Option<String> {
    log_region.lines().rev().find_map(|line| {
        let rest = line.trim_start().strip_prefix("# LOOM_SEAT ")?;
        rest.split_whitespace().find_map(|tok| {
            let name = tok.strip_prefix("seat=")?;
            is_account_name(name).then(|| name.to_owned())
        })
    })
}

/// Find which OpenCode SQLite DB holds `session_id` (via an indexed
/// primary-key lookup) and return its path-free store label.
///
/// A launch routed into seat `launch_seat` only owns a row in that seat's
/// database. Without a seat, the lookup answers only when exactly one store
/// holds the row; a launch that cannot tell duplicate stores apart gets `None`.
#[must_use]
pub fn locate_opencode_session_store(
    session_id: &str,
    candidates: &[PathBuf],
    seat_root: Option<&Path>,
    launch_seat: Option<&str>,
) -> Option<String> {
    let mut found: Vec<String> = Vec::new();
    for db in candidates {
        let Some(store) = classify_opencode_db_path(db, seat_root) else {
            continue;
        };
        if opencode_db_has_session(db, session_id) && !found.contains(&store) {
            found.push(store);
        }
    }
    if let Some(seat) = launch_seat {
        let want = format!("opencode-seat:{seat}");
        return found.contains(&want).then_some(want);
    }
    if found.len() == 1 {
        found.pop()
    } else {
        None
    }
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

fn valid_version_token(ver: &str) -> bool {
    !ver.is_empty()
        && ver.len() <= 64
        && ver.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && ver
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// Classify only the database at a known store's exact layout. A DB pin
/// controls where to look for the row, but does not create an archive mapping.
fn classify_opencode_db_path(db_path: &Path, seat_root: Option<&Path>) -> Option<String> {
    let home = dirs::home_dir();
    if home
        .as_ref()
        .is_some_and(|h| db_path == h.join(".local/share/opencode/opencode.db"))
    {
        return Some("opencode-db".into());
    }
    // The seat and native stores share this suffix with the versioned
    // store (whose data root is the version's xdg directory).
    if !db_path.ends_with("data/opencode/opencode.db") {
        return None;
    }
    let store = db_path.ancestors().nth(3)?;
    if seat_root.is_some_and(|root| store.parent() == Some(root)) {
        let seat = store.file_name()?.to_str().filter(|s| is_account_name(s))?;
        return Some(format!("opencode-seat:{seat}"));
    }
    let parent = store.parent()?;
    let name = store.file_name()?;
    // A guarded store has two directory names below the configured base:
    // the workspace and the individual launch.
    if parent.file_name().is_some()
        && crate::native_tools::provision::reap::default_base()
            .is_some_and(|base| parent.parent() == Some(base.as_path()))
    {
        return Some("opencode-db:ephemeral".into());
    }
    if name != "xdg" || parent.parent()? != home?.join(".loom/opt") {
        return None;
    }
    let version = parent.file_name()?.to_str()?.strip_prefix("opencode-")?;
    valid_version_token(version).then(|| format!("opencode-db:{version}"))
}

#[cfg(test)]
#[path = "role_session/tests.rs"]
mod tests;
