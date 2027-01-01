//! The step session ledger and soft host affinity (#11913; design
//! `docs/design/work-finder-step-dispatch.md` §"Sessions").
//!
//! Every step the item-first engine spawns starts a fresh session, so a Judge
//! re-review or a Doctor pass re-reads context the previous step on that item
//! already paid for. This ledger remembers, per `(item, role)`, the last
//! session that step ran, so a later step on the same item may `--resume` it
//! (the launch mode of `roll_pause::resume`).
//!
//! * **Host-local.** The ledger is one JSON file under the workspace's
//!   `.loom/`; a session store is only reachable from the host that ran it, so
//!   a fleet-wide ledger would add nothing. A host never learns of another
//!   host's sessions.
//! * **Written at the step end** ([`record_ended`], called from
//!   `step_end::settle`) and **read at dispatch** ([`decide`], called from
//!   `step_spawn::spawn_prepared_step`).
//! * **A preference, never eligibility.** [`decide`] only ever answers
//!   "resume this session" or "run fresh"; nothing here removes an item from
//!   the draw. A holder that is gone, a record past its TTL or over the
//!   context cap, or a store that is unreachable all mean a fresh step. A
//!   fresh step on an item that had a record carries a written handoff
//!   ([`handoff`]), a summary and never the session.
//! * **Roles.** [`sources`] names which earlier roles' sessions a role may
//!   resume. A Judge resumes only a Judge: it never inherits the author's
//!   context ([`Refusal::JudgeMayNotResumeAuthor`]).
//! * **Default off** ([`Config::enabled`]): `LOOM_STEP_SESSION_RESUME` or
//!   `autonomous.stepSessionResume.enabled`. Flipping the default waits on
//!   the resume-vs-fresh experiment, which is tracked outside this repo.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::step_role::StepRole;

/// Env override of [`Config::enabled`].
pub const ENABLED_ENV: &str = "LOOM_STEP_SESSION_RESUME";
/// Default time a record stays resumable after its step ended.
pub const DEFAULT_TTL: Duration = Duration::from_secs(60 * 60);
/// Default cap on the session transcript a resume will carry (bytes).
pub const DEFAULT_CONTEXT_CAP: u64 = 2 * 1024 * 1024;
/// Records kept per ledger; the oldest are dropped past it.
const MAX_RECORDS: usize = 512;

/// The ledger's knobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub enabled: bool,
    pub ttl: Duration,
    pub context_cap: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            ttl: DEFAULT_TTL,
            context_cap: DEFAULT_CONTEXT_CAP,
        }
    }
}

impl Config {
    /// The config for the workspace at `root`: env over
    /// `autonomous.stepSessionResume` in the effective configuration
    /// ([`crate::config_resolver::resolve_effective_config`]) over the default
    /// (off). Keys: `enabled`, `ttlSecs`, `contextCapBytes`.
    #[must_use]
    pub fn load(root: &Path) -> Self {
        let effective = crate::config_resolver::resolve_effective_config(root);
        let block = effective.pointer("/autonomous/stepSessionResume");
        Self::from_parts(block, std::env::var(ENABLED_ENV).ok().as_deref())
    }

    /// [`Self::load`]'s rule over an already-read block and env value. Pure.
    #[must_use]
    pub fn from_parts(block: Option<&serde_json::Value>, env_enabled: Option<&str>) -> Self {
        let mut c = Self::default();
        let secs = |k: &str| {
            block
                .and_then(|b| b.get(k))
                .and_then(serde_json::Value::as_u64)
        };
        if let Some(v) = block
            .and_then(|b| b.get("enabled"))
            .and_then(serde_json::Value::as_bool)
        {
            c.enabled = v;
        }
        if let Some(v) = env_enabled.map(str::trim).filter(|v| !v.is_empty()) {
            c.enabled = matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
        }
        if let Some(v) = secs("ttlSecs") {
            c.ttl = Duration::from_secs(v);
        }
        if let Some(v) = secs("contextCapBytes") {
            c.context_cap = v;
        }
        c
    }
}

/// One step's session, as it ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub item: u32,
    pub role: StepRole,
    pub host: String,
    pub runtime: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The session store (Codex: the account's `CODEX_HOME`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_store: Option<String>,
    /// The session container the step ran in, for a session-exec run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// The Codex sandbox mode of the original launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    pub ended_at: DateTime<Utc>,
    /// Bytes of the session transcript when the step ended.
    pub context_size: u64,
}

/// The records of one host's workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub records: Vec<SessionRecord>,
}

/// Why a role may not resume a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// A Judge resumes only a Judge: never the author's (Builder's or
    /// Doctor's) session, which would carry the author's reasoning into the
    /// review.
    JudgeMayNotResumeAuthor,
    /// The role is not one that resumes anything.
    RoleDoesNotResume,
}

/// The earlier roles whose session a step of `role` prefers, in order. Pure.
///
/// Doctor: its own last session, else the Builder's. Builder retries its own;
/// Judge only its own. Curator and Champion steps are short and resume
/// nothing.
#[must_use]
pub fn sources(role: StepRole) -> &'static [StepRole] {
    match role {
        StepRole::Judge => &[StepRole::Judge],
        StepRole::Builder => &[StepRole::Builder],
        StepRole::Doctor => &[StepRole::Doctor, StepRole::Builder],
        StepRole::Curator | StepRole::ChampionPromote | StepRole::ChampionMerge => &[],
    }
}

/// Whether a step of `into` may resume a session that `from` ran. Pure.
///
/// # Errors
/// [`Refusal`] when it may not.
pub fn may_resume(from: StepRole, into: StepRole) -> Result<(), Refusal> {
    if into == StepRole::Judge && from != StepRole::Judge {
        return Err(Refusal::JudgeMayNotResumeAuthor);
    }
    if sources(into).contains(&from) {
        Ok(())
    } else {
        Err(Refusal::RoleDoesNotResume)
    }
}

/// Why a step runs fresh although the ledger was consulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreshReason {
    Disabled,
    NoRecord,
    OtherHost,
    Expired,
    OverContextCap,
    StoreUnreachable,
}

impl FreshReason {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::NoRecord => "no_record",
            Self::OtherHost => "other_host",
            Self::Expired => "expired",
            Self::OverContextCap => "over_context_cap",
            Self::StoreUnreachable => "store_unreachable",
        }
    }
}

/// What a dispatch does with the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// `--resume` this session.
    Resume(SessionRecord),
    /// Run fresh; `handoff` summarises the earlier session when one existed.
    Fresh {
        reason: FreshReason,
        handoff: Option<String>,
    },
}

/// Decide how a step of `role` on `item` launches. `store_reachable` answers
/// whether a record's session store can be read (`session_store_reachable`);
/// it is only called for a record that passed every other check. Pure.
#[must_use]
pub fn decide(
    ledger: &Ledger,
    item: u32,
    role: StepRole,
    now: DateTime<Utc>,
    local_host: &str,
    cfg: &Config,
    store_reachable: &dyn Fn(&SessionRecord) -> bool,
) -> Decision {
    let fresh = |reason, held: Option<&SessionRecord>| Decision::Fresh {
        reason,
        handoff: held.map(|r| handoff(r, role)),
    };
    if !cfg.enabled {
        return fresh(FreshReason::Disabled, None);
    }
    let Some(record) = newest(ledger, item, role) else {
        return fresh(FreshReason::NoRecord, None);
    };
    if record.host != local_host {
        return fresh(FreshReason::OtherHost, Some(record));
    }
    let age = (now - record.ended_at).to_std().unwrap_or(Duration::ZERO);
    if age > cfg.ttl {
        return fresh(FreshReason::Expired, Some(record));
    }
    if record.context_size > cfg.context_cap {
        return fresh(FreshReason::OverContextCap, Some(record));
    }
    // A transcript written inside a persistent seat resumes only in that seat
    // (#14371). The launch pins the record's account and store (#14981), so a
    // seat-stored record resumes like any other; `store_reachable` is also
    // where a pin that cannot be honoured (account gone, bad-marked,
    // exhausted) resolves Fresh with a handoff, instead of a failed launch.
    if !store_reachable(record) {
        return fresh(FreshReason::StoreUnreachable, Some(record));
    }
    Decision::Resume(record.clone())
}

/// The newest record on `item` that `role` may resume: the first of
/// [`sources`] with a record wins, so a Doctor prefers its own last session.
fn newest(ledger: &Ledger, item: u32, role: StepRole) -> Option<&SessionRecord> {
    sources(role).iter().find_map(|from| {
        ledger
            .records
            .iter()
            .filter(|r| r.item == item && r.role == *from && may_resume(r.role, role).is_ok())
            .max_by_key(|r| r.ended_at)
    })
}

/// The written handoff a fresh step receives in place of a session. A
/// summary of what ran, never the session itself.
#[must_use]
pub fn handoff(record: &SessionRecord, into: StepRole) -> String {
    format!(
        "Loom handoff: an earlier {} step on #{} ended at {} (session not resumed). \
You are a fresh {into} step: re-read the item's current state from the forge rather than \
trusting memory of the earlier pass.",
        record.role,
        record.item,
        record.ended_at.to_rfc3339()
    )
}

/// The prompt a resumed step receives (the roll prompt would be wrong: no
/// roll paused it).
#[must_use]
pub fn resume_prompt(record: &SessionRecord, role: StepRole) -> String {
    format!(
        "Loom: you are resumed as the next {role} step on #{} (your earlier {} step ended at {}). \
The item may have changed since: re-read its labels, comments and diff from the forge, then \
do this step's work.",
        record.item,
        record.role,
        record.ended_at.to_rfc3339()
    )
}

impl Ledger {
    /// Add `record`, replacing the same `(item, role)`'s earlier one.
    pub fn upsert(&mut self, record: SessionRecord) {
        self.records
            .retain(|r| !(r.item == record.item && r.role == record.role));
        self.records.push(record);
        if self.records.len() > MAX_RECORDS {
            let drop = self.records.len() - MAX_RECORDS;
            self.records.sort_by_key(|r| r.ended_at);
            self.records.drain(..drop);
        }
    }

    /// Drop records older than `ttl` at `now`.
    pub fn prune(&mut self, now: DateTime<Utc>, ttl: Duration) {
        self.records
            .retain(|r| (now - r.ended_at).to_std().map_or(true, |age| age <= ttl));
    }
}

/// Where the workspace's ledger lives.
#[must_use]
pub fn path_for(root: &Path) -> PathBuf {
    root.join(".loom").join("step-sessions.json")
}

/// Read the ledger; an absent or unreadable file is an empty one.
#[must_use]
pub fn load(root: &Path) -> Ledger {
    std::fs::read_to_string(path_for(root))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// Write the ledger atomically ([`crate::fs_util::write_atomic`]).
///
/// # Errors
/// The filesystem's.
pub fn save(root: &Path, ledger: &Ledger) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(ledger).map_err(std::io::Error::other)?;
    crate::fs_util::write_atomic(&path_for(root), &bytes, crate::fs_util::AtomicOpts::default())
}

/// The Claude session a spawned step runs, noted at spawn and taken at its
/// end. Only Claude sessions are pinned by id at launch, so only they are
/// ledgered; a Codex id appears after launch, in a handle file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotedSession {
    pub session_id: String,
    /// `true` when this launch resumed an existing Claude session rather than
    /// pinning a fresh UUID (#16652).
    pub resumed: bool,
}

type Noted = std::collections::HashMap<(PathBuf, String), NotedSession>;

fn noted() -> &'static std::sync::Mutex<Noted> {
    static NOTED: std::sync::OnceLock<std::sync::Mutex<Noted>> = std::sync::OnceLock::new();
    NOTED.get_or_init(Default::default)
}

/// Note the session `sweep_id` runs (called at spawn).
pub fn note_session(root: &Path, sweep_id: &str, session: NotedSession) {
    let mut n = noted()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if n.len() >= 1024 {
        n.clear();
    }
    n.insert((root.to_path_buf(), sweep_id.to_string()), session);
}

/// Peek at the session noted for `sweep_id` without removing it (so
/// `take_session` still hands it to `step_end::settle`, #16652).
#[must_use]
pub fn peek_session(root: &Path, sweep_id: &str) -> Option<NotedSession> {
    noted()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(root.to_path_buf(), sweep_id.to_string()))
        .cloned()
}

/// Whether a step holds this session, including PR steps without an issue lock.
#[cfg(unix)]
pub(crate) fn holds_session(id: &str) -> bool {
    noted()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .any(|session| session.session_id == id)
}

/// The session noted for `sweep_id`, removed.
#[must_use]
pub fn take_session(root: &Path, sweep_id: &str) -> Option<NotedSession> {
    noted()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&(root.to_path_buf(), sweep_id.to_string()))
}

/// Bytes of `session_id`'s Claude transcript under `config_dir`'s `projects`.
#[must_use]
pub fn claude_transcript_size(config_dir: &Path, session_id: &str) -> u64 {
    let name = format!("{session_id}.jsonl");
    std::fs::read_dir(config_dir.join("projects"))
        .map(|dirs| {
            dirs.filter_map(Result::ok)
                .filter_map(|d| std::fs::metadata(d.path().join(&name)).ok())
                .map(|m| m.len())
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0)
}

/// Bytes of `session_id`'s Codex rollout under `codex_home`'s `sessions` tree
/// (`sessions/YYYY/MM/DD/rollout-…-<session_id>.jsonl`). Bounded to the same
/// depth as [`crate::roll_pause::resume::session_store_reachable`].
#[must_use]
pub fn codex_rollout_size(codex_home: &Path, session_id: &str) -> u64 {
    fn walk(dir: &Path, session_id: &str, depth: u8) -> u64 {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        entries
            .filter_map(Result::ok)
            .map(|e| {
                let Ok(ft) = e.file_type() else {
                    return 0;
                };
                if ft.is_dir() {
                    if depth > 0 {
                        walk(&e.path(), session_id, depth - 1)
                    } else {
                        0
                    }
                } else if ft.is_file() {
                    let name = e.file_name();
                    let name = name.to_string_lossy();
                    if name.starts_with("rollout-")
                        && name.contains(session_id)
                        && name.ends_with(".jsonl")
                    {
                        e.metadata().map(|m| m.len()).unwrap_or(0)
                    } else {
                        0
                    }
                } else {
                    0
                }
            })
            .max()
            .unwrap_or(0)
    }
    walk(&codex_home.join("sessions"), session_id, 4)
}

/// The live-captured handle file path for step `sweep_id` under `root`, when
/// `sweep_id` is a valid pause-state item id.
#[must_use]
pub fn codex_handle_path(root: &Path, sweep_id: &str) -> Option<PathBuf> {
    crate::roll_pause::valid_item_id(sweep_id).then(|| {
        crate::roll_pause::item_dir(&crate::roll_pause::default_pause_root(root), sweep_id)
            .join(crate::roll_pause::HANDLE_FILE)
    })
}

/// Where a Claude session's transcript lives (#14371): the host config dir, or
/// the private home of the persistent seat whose Claude wrote it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocatedSession {
    /// The seat home holding the transcript. `None` for the host config dir,
    /// which is where an unrecorded store is already looked for.
    pub store: Option<PathBuf>,
    /// The seat's name, when `store` is a seat home.
    pub account: Option<String>,
    /// Bytes of the transcript, `0` when none was found.
    pub size: u64,
}

/// Find `session_id`'s transcript under `host_dir`, else under each registered
/// seat of `seat_root` (sorted, so the answer is deterministic). The session id
/// is the key: a seat's Claude has its own `CLAUDE_CONFIG_DIR`, so the host's
/// `projects/` never holds a seat step's transcript.
#[must_use]
pub fn locate_claude_session(
    host_dir: Option<&Path>,
    seat_root: Option<&Path>,
    session_id: &str,
) -> LocatedSession {
    use crate::tokens_pool::claude_seat as seat;
    if let Some(size) = host_dir
        .map(|d| claude_transcript_size(d, session_id))
        .filter(|s| *s > 0)
    {
        return LocatedSession {
            size,
            ..LocatedSession::default()
        };
    }
    let Some(root) = seat_root else {
        return LocatedSession::default();
    };
    let mut names: Vec<String> = std::fs::read_dir(root)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| seat::is_seat(root, n))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    for name in names {
        let home = seat::home_dir(root, &name);
        let size = claude_transcript_size(&home, session_id);
        if size > 0 {
            return LocatedSession {
                store: Some(home),
                account: Some(name),
                size,
            };
        }
    }
    LocatedSession::default()
}

fn upsert_step_record(
    root: &Path,
    cfg: &Config,
    record: SessionRecord,
    linked_pr: Option<u32>,
    ended_at: DateTime<Utc>,
) {
    let mut ledger = load(root);
    ledger.prune(ended_at, cfg.ttl);
    // A Builder step runs on issue `#I` while a later Doctor step runs on the
    // PR `#P` that Builder opened or updated (#18123): record under both keys
    // so `decide_for(root, P, StepRole::Doctor)` finds Builder's session.
    if record.role == StepRole::Builder {
        if let Some(pr) = linked_pr.filter(|&pr| pr > 0 && pr != record.item) {
            let mut pr_record = record.clone();
            pr_record.item = pr;
            ledger.upsert(pr_record);
        }
    }
    ledger.upsert(record);
    if let Err(e) = save(root, &ledger) {
        log::warn!("step_dispatch: session ledger not written: {e}");
    }
}

/// Record the session of a Claude step that ended (`step_end::settle`). A
/// no-op when the feature is off or the role resumes nothing. Best effort: a
/// failed write only costs a fresh step later.
pub fn record_ended(
    root: &Path,
    item: u32,
    role: StepRole,
    noted: &NotedSession,
    ended_at: DateTime<Utc>,
) {
    record_ended_with_linked_pr(root, item, role, noted, None, ended_at);
}

/// [`record_ended`], also linking a Builder step's session to the PR `#P` it
/// opened or updated (`linked_pr`).
pub fn record_ended_with_linked_pr(
    root: &Path,
    item: u32,
    role: StepRole,
    noted: &NotedSession,
    linked_pr: Option<u32>,
    ended_at: DateTime<Utc>,
) {
    let cfg = Config::load(root);
    if !cfg.enabled || sources(role).is_empty() {
        return;
    }
    let session_id = noted.session_id.clone();
    if !crate::roll_pause::resume::valid_session_id(&session_id) {
        return;
    }
    let host_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".claude")));
    let located = locate_claude_session(
        host_dir.as_deref(),
        crate::tokens_pool::claude_seat::seat_root().as_deref(),
        &session_id,
    );
    upsert_step_record(
        root,
        &cfg,
        SessionRecord {
            item,
            role,
            host: crate::host_identity::lease_host_identity(),
            runtime: "claude".to_string(),
            session_id,
            account: located.account,
            session_store: located.store.map(|p| p.display().to_string()),
            container: None,
            sandbox: None,
            ended_at,
            context_size: located.size,
        },
        linked_pr,
        ended_at,
    );
}

/// Record the Codex session of a step that ended from its live-captured
/// `roll_pause` handle (#18123). A no-op when the feature is off, the role
/// resumes nothing, or the handle lacks a valid Codex session id and store.
pub fn record_codex_ended(
    root: &Path,
    item: u32,
    role: StepRole,
    captured: &crate::roll_pause::resume::CapturedHandle,
    linked_pr: Option<u32>,
    ended_at: DateTime<Utc>,
) {
    let cfg = Config::load(root);
    if !cfg.enabled || sources(role).is_empty() {
        return;
    }
    if captured.runtime != "codex"
        || !crate::roll_pause::resume::valid_session_id(&captured.session_id)
    {
        return;
    }
    let Some(store) = captured
        .session_store
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let size = codex_rollout_size(Path::new(store), &captured.session_id);
    let non_empty = |v: &Option<String>| {
        v.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    upsert_step_record(
        root,
        &cfg,
        SessionRecord {
            item,
            role,
            host: crate::host_identity::lease_host_identity(),
            runtime: "codex".to_string(),
            session_id: captured.session_id.clone(),
            account: non_empty(&captured.account),
            session_store: Some(store.to_string()),
            container: non_empty(&captured.container),
            sandbox: non_empty(&captured.sandbox),
            ended_at,
            context_size: size,
        },
        linked_pr,
        ended_at,
    );
}

/// Settle a finished step's session into the ledger (`step_end::settle`): a
/// noted Claude session when one was pinned at spawn, else a live-captured
/// Codex `handle.json` from the step's pause-state directory (#18123).
pub fn settle_step_session(
    root: &Path,
    sweep_id: &str,
    item: u32,
    role: StepRole,
    linked_pr: Option<u32>,
    ended_at: DateTime<Utc>,
) {
    if let Some(noted) = take_session(root, sweep_id) {
        record_ended_with_linked_pr(root, item, role, &noted, linked_pr, ended_at);
        return;
    }
    let Some(handle_file) = codex_handle_path(root, sweep_id) else {
        return;
    };
    if let Some(captured) = crate::roll_pause::resume::read_handle(&handle_file) {
        record_codex_ended(root, item, role, &captured, linked_pr, ended_at);
    }
}

/// Whether the account `record` must resume in can be selected now (#14981,
/// #18123): asked early so a pin that cannot be honoured (account missing,
/// disabled, container down, bad-marked, or exhausted) runs Fresh with a
/// handoff rather than failing the spawn. A record with no account
/// (host-stored) has nothing to pin.
fn pinned_account_usable(root: &Path, record: &SessionRecord) -> bool {
    let Some(account) = record.account.as_deref() else {
        return true;
    };
    if record.runtime == "codex" {
        return pinned_codex_account_usable(root, account, record.session_store.as_deref());
    }
    crate::tokens_pool::select::select_pinned_token(root, account, None).is_ok()
}

fn pinned_codex_account_usable(
    root: &Path,
    account_name: &str,
    session_store: Option<&str>,
) -> bool {
    use crate::tokens_pool::{
        account_registry::{account_inventory_quiet, AccountProvider},
        health::inventory_health_snapshot,
        session_lifecycle::liveness,
    };
    let Ok(inventory) = account_inventory_quiet(root, AccountProvider::Codex) else {
        return false;
    };
    let Some(account) = inventory
        .iter()
        .find(|a| a.id.name == account_name && a.enabled)
    else {
        return false;
    };
    if let Some(store) = session_store.map(str::trim).filter(|s| !s.is_empty()) {
        let store_path = Path::new(store);
        let matches = account.credential_reference == store_path
            || (store_path.canonicalize().ok().is_some()
                && account.credential_reference.canonicalize().ok()
                    == store_path.canonicalize().ok());
        if !matches {
            return false;
        }
    }
    let liveness = liveness::published();
    if liveness::is_session_down(account, liveness.as_ref())
        || liveness::bare_sandbox_blocked(account)
    {
        return false;
    }
    let now = crate::script_helpers::now_epoch_secs();
    let Ok(health_state) = inventory_health_snapshot(root, &inventory, now) else {
        return false;
    };
    health_state
        .get(&account.id)
        .is_none_or(|entry| entry.is_eligible_at(now))
}

/// [`decide`] for the workspace at `root`, against the real ledger, host and
/// session stores.
#[must_use]
pub fn decide_for(root: &Path, item: u32, role: StepRole) -> Decision {
    let cfg = Config::load(root);
    if !cfg.enabled || sources(role).is_empty() {
        return Decision::Fresh {
            reason: FreshReason::Disabled,
            handoff: None,
        };
    }
    decide(
        &load(root),
        item,
        role,
        Utc::now(),
        &crate::host_identity::lease_host_identity(),
        &cfg,
        &|r| {
            crate::roll_pause::resume::session_store_reachable(
                &r.runtime,
                &r.session_id,
                r.session_store.as_deref(),
            )
            .is_ok()
                && pinned_account_usable(root, r)
        },
    )
}

#[cfg(test)]
#[path = "session_ledger_tests.rs"]
mod tests;
