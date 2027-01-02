//! Token selection algorithm — 3-tier priority, ported from
//! `loom_tools.tokens.select`.
//!
//! Hosts with registered Claude seats rotate across eligible accounts on
//! every tier. Elsewhere, when a repository identity resolves and the active
//! window is enabled, each tier uses the same time-rotating choice (#18122).
//! In order of preference, with their legacy fallbacks:
//!   1. Fresh ranking (< 10 min): prefer healthy accounts below the 5h load
//!      gate (#4195), falling back to other eligible rows. `tokens.spreadTopN`
//!      caps the candidate set. Without affinity, use the rotation cursor.
//!   2. Allowlist: choose among allowed accounts, otherwise at random within it.
//!   3. All token files: fall back to a uniform random pick.
//!
//! In all tiers, bad-marked tokens ([`super::bad_tokens::is_bad`]) are
//! skipped. When the caller names a model class ([`select_token_for_class`],
//! `tokens select --model`), that skip narrows to
//! [`super::bad_tokens::is_bad_for_class`]: an account marked bad only for a
//! *different* class stays selectable, while every class-less mark keeps
//! blocking exactly as before (#8058). The `.ranking` file contributes two distinct exclusion sets to
//! tiers 2/3:
//!
//! - **Hard** ([`is_hard_excluded`]: `exhausted` unconditionally; `blocked`
//!   unless the account's `.bad_tokens` history positively shows an
//!   already-expired *session-limit* mark, issue #7522)
//!   — applied at *any* ranking age, and never dropped by the fail-safe
//!   retry's advisory readmission (issue #5629). Tier 1 has always
//!   hard-excluded these in every pass; before #5629 the knowledge stopped
//!   there unless the ranking happened to be stale, so a fresh ranking whose
//!   only rows were `exhausted` fell through to a tier-3 `mode=random` pick of
//!   exactly the account it had just ruled out.
//! - **Advisory** (any other non-healthy status, e.g. `rate_limited`) — only
//!   sourced from a *stale* `.ranking` (issue #3894), and dropped by a
//!   fail-safe retry if the exclusions would otherwise empty the pool.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::account_registry::AccountProvider;
use super::bad_tokens::{
    blocking_entry_in_dir_with_snapshot, exhaustion_cooldown_secs, latest_block_was_session_limit,
    EXHAUSTION_COOLDOWN_ENV,
};
use super::bootstrap::{read_manifest_rows, ManifestRow};
use super::claude_seat;
use super::paths::{has_token_files, is_token_path, resolve_tokens_dir, shared_tokens_dir};
use super::repo_affinity::{repo_affinity_hash, repo_affinity_slug};
use super::rng::Rng;
use super::rotation::next_rotation_index;

/// Ranking file is considered fresh for this many seconds.
const RANKING_FRESH_SECONDS: u64 = 600; // 10 min

/// Env override for `tokens.activeWindowSize` (#18122). `<= 0` disables
/// rotating window selection and restores full-pool round-robin rotation.
pub const ACTIVE_WINDOW_SIZE_ENV: &str = "LOOM_TOKEN_ACTIVE_WINDOW_SIZE";

/// Env override for `tokens.activeWindowRotateSecs` (#18122). Clamped to at
/// least [`MIN_ACTIVE_WINDOW_ROTATE_SECS`].
pub const ACTIVE_WINDOW_ROTATE_SECS_ENV: &str = "LOOM_TOKEN_ACTIVE_WINDOW_ROTATE_SECS";

/// Default active-window width (`tokens.activeWindowSize`, #18122).
pub const DEFAULT_ACTIVE_WINDOW_SIZE: usize = 4;

/// Default active-window rotation period in seconds
/// (`tokens.activeWindowRotateSecs`, #18122: 30 minutes).
pub const DEFAULT_ACTIVE_WINDOW_ROTATE_SECS: u64 = 1800;

/// Floor on `tokens.activeWindowRotateSecs` so misconfiguration cannot divide
/// by zero or thrash the window sub-minute (#18122).
pub const MIN_ACTIVE_WINDOW_ROTATE_SECS: u64 = 60;

/// Exit code when no token is available (matches sysexits.h EX_CONFIG).
pub const EX_CONFIG: i32 = 78;

/// Default 5h-window load threshold for the tier-1 *preferred* pass (issue
/// #4195). An account at/above this fraction of its 5h rate-limit window is
/// excluded from the preferred pass (a soft eligibility gate layered on top of
/// the #3909 rotation-cursor spread) and readmitted in the fallback pass, so a
/// fully-loaded pool still dispatches. Overridable via `LOOM_TOKEN_5H_LOAD_GATE`
/// (a value > 1.0 disables the gate). A missing/unparseable utilization is
/// treated as unknown → never gated. Mirrors `select.py:_DEFAULT_5H_LOAD_GATE`.
const DEFAULT_5H_LOAD_GATE: f64 = 0.70;

/// Statuses considered positively healthy (issue #3991 — allowlist of
/// known-good statuses, not a denylist of known-bad ones). The empty string
/// is included: a ranking line with no status field means "probe recorded no
/// adverse signal".
fn is_healthy_status(status: &str) -> bool {
    status == "available" || status.is_empty()
}

/// Whether `status` durably excludes `name` from every tier/pass (#5629),
/// including the tier-1 empty-pool fallback pass and the tier-2/3 fail-safe
/// retry.
///
/// `exhausted` (a hit weekly/monthly ceiling) is unconditional — it comes
/// from a probe's 7d-utilization reading or a carried prior row, not from
/// `.bad_tokens`. The writer bounds header-less 2xx / `unknown` carry-forward;
/// this selector does not check its reset. Handing an exhausted account out
/// "because the pool would otherwise be empty" does not produce a working
/// spawn, it produces a spawn that burns its retry budget and dies.
///
/// `blocked` has **three** producers, and only one of them is a `.bad_tokens`
/// snapshot:
///
/// | Cause | `.bad_tokens` entry | Site |
/// |---|---|---|
/// | already bad-marked (no network call) | yes | `check::probe_account_with_blocking` |
/// | probe returned **401** (`error: auth_401`) | **no** | `check::dispatch_probe` |
/// | credential **shape mismatch** (#5608) | **no** | `check::dispatch_probe` |
///
/// So the row is re-verified against live `.bad_tokens` state, but readmission
/// requires **positive evidence** that the block came from a session-limit mark
/// (issue #7522):
///
/// - a live blocking entry → still hard-excluded (unchanged pre-#7522
///   behavior);
/// - no live entry, but the account's latest historical entry names the 5h
///   session window ([`latest_block_was_session_limit`]) → readmitted. This is
///   the #7522 case: a session-limit `.bad_tokens` entry kept hard-excluding
///   its account long after the 5h window reset and
///   [`super::bad_tokens::is_bad`]/[`blocking_entry_in_dir`] already agreed it was selectable
///   again, until the next `tokens check --ranking` happened to run. It also
///   covers a `tokens unblock`'d session entry.
/// - no `.bad_tokens` history at all → hard-excluded, exactly as before #7522.
///   This is the 401 / shape-mismatch shape, and it must stay excluded: a
///   revoked or mis-bound credential never self-heals, so readmitting it lets
///   the fail-safe retry ([`select_token`]'s second pass, which filters only on
///   [`super::bad_tokens::is_bad`] plus this set) hand out a permanently dead account, loses
///   #4643's empty-pool diagnostic on an all-dead pool, and makes
///   [`has_usable_account`] report that pool as worth failing over to. That is
///   the regression #5629's hard set exists to prevent.
fn is_hard_excluded(
    tokens_dir: &Path,
    name: &str,
    status: &str,
    ranking: &RankingSnapshot,
) -> bool {
    match status {
        "exhausted" => true,
        "blocked" => {
            blocking_entry_in_dir_with_snapshot(tokens_dir, name, None, ranking).is_some()
                || !latest_block_was_session_limit(tokens_dir, name)
        }
        _ => false,
    }
}

/// A token chosen by [`select_token`]. `Debug` redacts the key.
#[derive(Clone, PartialEq, Eq)]
pub struct SelectedToken {
    /// Basename without the `.token` extension.
    pub name: String,
    /// Absolute path to the `.token` file.
    pub file: PathBuf,
    /// Token contents (whitespace-stripped).
    pub key: String,
    /// `"ranked"` | `"allowlist"` | `"random"`.
    pub mode: &'static str,
    /// This account's `index.json` `upstream_id`, when the pool has a
    /// manifest row for it (design D1/D2/D9 of
    /// `docs/design/token-pool-provider-identity.md`). `None` for a name
    /// with no manifest row at all — a hand-provisioned pool never had one
    /// to carry, so this is never fabricated (issue #5609).
    pub upstream_id: Option<String>,
}

impl std::fmt::Debug for SelectedToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SelectedToken")
            .field("name", &self.name)
            .field("file", &self.file)
            .field("key", &"<redacted>")
            .field("mode", &self.mode)
            .field("upstream_id", &self.upstream_id)
            .finish()
    }
}

/// No tokens available — bootstrap has not been run, or all are bad.
#[derive(Debug, Clone)]
pub struct EmptyTokenPoolError(pub String);

impl std::fmt::Display for EmptyTokenPoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for EmptyTokenPoolError {}

/// Identity of the binary that evaluated this selection — version, build
/// commit, and build timestamp (#4643).
///
/// The 2026-07-30 incident (13h-old exhaustion entries appearing to block
/// every spawn) could not be diagnosed from the sweep log because the failure
/// text never said *which* binary decided. `spawn-claude.sh` resolves the
/// daemon binary independently of any running daemon (`$LOOM_DAEMON_BIN` →
/// PATH → build-output candidates), so a stale binary at the selection site is
/// a real, recurring hypothesis — and now a directly checkable one: this string
/// is stamped into the empty-pool error itself.
#[must_use]
pub fn deciding_binary_identity() -> String {
    format!("loom-daemon {}", crate::self_update::BUILD_IDENTITY)
}

/// Render a whole-second duration compactly (`5h48m`, `48m12s`, `12s`) for
/// the cooldown-remaining field of the empty-pool detail.
fn format_secs(secs: i64) -> String {
    let secs = secs.max(0);
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}h{m:02}m")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

/// One line of per-token exclusion detail for the empty-pool error (#4643):
/// account name, exclusion cause, reason class (auth = permanent vs
/// exhaustion = TTL), the entry's own timestamp, and the cooldown remaining.
///
/// Computed in the error path by re-walking the pool rather than threading
/// state through the three tier functions: reaching this point means every
/// tier — including the fail-safe retry that drops the stale-`.ranking`
/// advisory exclusions — came up empty, so the surviving causes are exactly
/// "bad-marked", "`.ranking`-hard-excluded" (#5629), "empty", and
/// "unreadable", all of which are re-derivable per token without disturbing
/// the selection hot path.
fn describe_exclusion(
    tokens_dir: &Path,
    token_file: &Path,
    model_class: Option<&str>,
    ranking: &RankingSnapshot,
    hard_excluded: &HashMap<String, String>,
    manifest: &HashMap<String, ManifestRow>,
) -> String {
    let name = stem(token_file);
    if let Some(status) = hard_excluded.get(&name) {
        // The re-probe advice is load-bearing, not decorative: since #7420,
        // `tokens check --ranking` genuinely re-probes a monitor-sourced row
        // whose own reset instant has already passed (before that it
        // short-circuited on `ranking.json` and copied the frozen row
        // forward, so the advice named a command that could not clear the
        // exclusion it was offered for). `--source probe` is the escalation
        // for a row whose reset is still in the future but is suspected
        // stale anyway.
        return format!(
            "{name}: hard-excluded by .ranking status ({status}) — never readmitted by the \
             fail-safe; re-probe with `loom-daemon tokens check --ranking` (this re-probes an \
             account whose reset time has already passed, #7420; use `--source probe` to force \
             a probe of every account)"
        );
    }
    if is_non_claude(manifest, &name) {
        let provider = manifest
            .get(&name)
            .map_or_else(|| "unknown".to_string(), |row| row.provider.to_string());
        return format!(
            "{name}: hard-excluded — index.json names provider {provider:?}, not claude (#5609)"
        );
    }
    if let Some(entry) =
        blocking_entry_in_dir_with_snapshot(tokens_dir, &name, model_class, ranking)
    {
        let class = entry.class.label();
        let permanence = entry.class.permanence();
        let clears = match entry.cooldown_remaining_secs {
            Some(remaining) => format!("clears in {}", format_secs(remaining)),
            None => format!("needs `loom-daemon tokens unblock {name}`"),
        };
        return format!(
            "{name}: bad-marked [{class}, {permanence}] at {} — \"{}\"; {clears}",
            entry.timestamp, entry.reason
        );
    }
    match read_token_file(token_file) {
        Ok(key) if key.is_empty() => format!("{name}: empty .token file"),
        Ok(_) => format!("{name}: no usable tier admitted it (not bad-marked, key non-empty)"),
        Err(e) => format!("{name}: unreadable .token file ({e})"),
    }
}

fn shared_pool_hint() -> String {
    match shared_tokens_dir() {
        Some(dir) => format!(" (shared machine-level pool {} also checked)", dir.display()),
        None => String::new(),
    }
}

/// The refusal notice appended to every empty-pool error when `workspace` holds
/// a retired in-worktree pool (issue #9135).
///
/// Without it, retiring the in-worktree pool turns a working host into "No
/// .token files in ~/.loom/tokens" with no hint that the credentials the
/// operator provisioned are sitting one directory away, deliberately ignored.
/// That is the same diagnosis gap [`shadowed_shared_pool_hint`] was written for
/// (#6614) — an unexplained empty pool costs hours.
fn retired_pool_notice(workspace: &Path) -> String {
    match super::paths::retired_in_worktree_pool(workspace) {
        Some(pool) => format!("\n  {}", super::paths::in_worktree_pool_error(&pool)),
        None => String::new(),
    }
}

/// Count of `.token` files in `dir` that are **usable**: neither bad-marked
/// ([`super::bad_tokens::is_bad`]'s underlying check, via [`blocking_entry_in_dir`] so this
/// works against an arbitrary already-resolved directory rather than
/// re-deriving one from a workspace root) nor hard-excluded by that
/// directory's own `.ranking` file ([`is_hard_excluded`]: `exhausted`
/// unconditionally, `blocked` unless a session-limit mark provably expired, at
/// any ranking age, per #5629/#7522). A count of `0`
/// means "no usable account" — the boolean check `shadowed_shared_pool_hint`
/// used to make on its own.
///
/// This is deliberately stricter than [`has_token_files`] (presence-only) —
/// it is the check [`shadowed_shared_pool_hint`] needs so it never tells an
/// operator to retire a repo-local pool in favor of a shared pool that is
/// itself fully dead (issue #6758): presence alone cannot distinguish a
/// shared pool worth failing over to from one in the exact same exhausted
/// state as the repo-local pool that shadowed it. The exact count (rather
/// than just yes/no) is what [`shadowed_shared_pool_hint`]'s "spawnable
/// accounts" diagnostic reports (issue #7527).
fn usable_account_count_with_snapshot(dir: &Path, ranking: &RankingSnapshot) -> usize {
    let hard = ranking.hard_exclusions(dir);
    list_token_files(dir)
        .into_iter()
        .filter(|f| {
            let name = stem(f);
            !hard.contains_key(&name)
                && blocking_entry_in_dir_with_snapshot(dir, &name, None, ranking).is_none()
        })
        .count()
}

pub(crate) fn usable_account_count(dir: &Path) -> usize {
    let ranking = RankingSnapshot::read(&dir.join(".ranking"));
    usable_account_count_with_snapshot(dir, &ranking)
}

/// [`usable_account_count`], scoped to one model class (#13873): `.ranking`
/// hard exclusions stay account-wide (exactly as [`select_token_for_class`]
/// treats them), while a `.bad_tokens` mark scoped to a *different* class no
/// longer removes the account — the same narrowing [`select_token_for_class`]
/// applies to a real selection, so a preflight count can never disagree with
/// what a spawn would discover.
pub(crate) fn usable_account_count_for_class(dir: &Path, model_class: &str) -> usize {
    let ranking = RankingSnapshot::read(&dir.join(".ranking"));
    let hard = ranking.hard_exclusions(dir);
    list_token_files(dir)
        .into_iter()
        .filter(|f| {
            let name = stem(f);
            !hard.contains_key(&name)
                && blocking_entry_in_dir_with_snapshot(dir, &name, Some(model_class), &ranking)
                    .is_none()
        })
        .count()
}

/// [`usable_account_count`] asking the **any-class** question (#13873): an
/// account counts while *some* known model class
/// ([`crate::script_helpers::model_tiers::TASK_TOOL_ALIASES`], the rung
/// universe the fallback walks) has no blocking mark for it — so a
/// class-scoped mark removes the account only from its own class, while an
/// account marked for every class (or by a class-less/auth mark, either of
/// which blocks every class) counts for none. This is the pool-level read
/// the fallback-aware preflights use when no single model is in hand: it
/// holds only when no known model class could spawn from this pool. Note
/// this is 4× the per-account scans of [`usable_account_count`] — the
/// same re-read-`.bad_tokens`-per-account shape that function already has,
/// accepted because the model-less preflights run once per tick, not per
/// spawn.
pub(crate) fn usable_account_count_any_class(dir: &Path) -> usize {
    let ranking = RankingSnapshot::read(&dir.join(".ranking"));
    let hard = ranking.hard_exclusions(dir);
    list_token_files(dir)
        .into_iter()
        .filter(|f| {
            let name = stem(f);
            !hard.contains_key(&name)
                && crate::script_helpers::model_tiers::TASK_TOOL_ALIASES
                    .iter()
                    .any(|class| {
                        blocking_entry_in_dir_with_snapshot(dir, &name, Some(class), &ranking)
                            .is_none()
                    })
        })
        .count()
}

// ---------------------------------------------------------------------------
// Preflight spawnable-count snapshot (issue #7607)
// ---------------------------------------------------------------------------

/// Snapshot of the pool [`select_token`] would actually resolve to for
/// `workspace_root` (issue #7607) — the same repo-local/shared resolution
/// [`resolve_tokens_dir`] performs (#3938/#7527), with the total `*.token`
/// file count and the [`usable_account_count`] subset that would actually
/// survive a real selection attempt (bad-marked + `.ranking`-hard-excluded
/// accounts removed).
///
/// The role runner's pre-spawn preflight
/// (`role_runner::ScriptRoleInvocationRunner::invoke`) is the primary
/// consumer: `usable == 0` with `total > 0` is the "pool present but fully
/// exhausted" state a real spawn would otherwise discover ~10s into
/// `spawn-claude.sh`'s own token-selection preflight (`EX_CONFIG`, exit 78) —
/// this snapshot lets the caller detect that BEFORE spawning anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnablePoolState {
    /// The resolved pool directory (repo-local shadow pool when it holds
    /// `.token` files, else the shared machine-level pool — #3938/#7527).
    pub dir: PathBuf,
    /// Total `*.token` files in `dir`.
    pub total: usize,
    /// The subset of `total` that is neither bad-marked nor
    /// `.ranking`-hard-excluded — i.e. would actually be selectable.
    pub usable: usize,
}

/// Resolve `workspace_root`'s effective pool and snapshot its spawnable
/// account count (issue #7607). See [`SpawnablePoolState`] for field
/// semantics.
#[must_use]
pub fn spawnable_pool_state(workspace_root: &Path) -> SpawnablePoolState {
    let dir = resolve_tokens_dir(workspace_root);
    let total = list_token_files(&dir).len();
    let usable = usable_account_count(&dir);
    SpawnablePoolState { dir, total, usable }
}

/// [`spawnable_pool_state`] with the usable count scoped to one model class
/// (#13873) — the pool a spawn of that class would actually select from, per
/// [`usable_account_count_for_class`]. The selection-time model fallback's
/// rung walk probes this per chain entry.
#[must_use]
pub fn spawnable_pool_state_for_class(
    workspace_root: &Path,
    model_class: &str,
) -> SpawnablePoolState {
    let dir = resolve_tokens_dir(workspace_root);
    let total = list_token_files(&dir).len();
    let usable = usable_account_count_for_class(&dir, model_class);
    SpawnablePoolState { dir, total, usable }
}

/// [`spawnable_pool_state`] with the usable count asking the any-class
/// question (#13873) — per [`usable_account_count_any_class`], an account
/// counts while some known model class stays unmarked for it. The
/// fallback-aware pool preflights read this when no single launch model is
/// in hand, so a fable-exhausted pool with healthy opus capacity does not
/// hold dispatch — while a pool whose every account is marked for every
/// class holds exactly as the account-wide read would.
#[must_use]
pub fn spawnable_pool_state_any_class(workspace_root: &Path) -> SpawnablePoolState {
    let dir = resolve_tokens_dir(workspace_root);
    let total = list_token_files(&dir).len();
    let usable = usable_account_count_any_class(&dir);
    SpawnablePoolState { dir, total, usable }
}

// ---------------------------------------------------------------------------
// Cross-host-stable pool identity (issue #8001)
// ---------------------------------------------------------------------------

/// A **cross-host-stable** identity for the pool at `dir`: the SHA-256 of its
/// sorted account names, hex-encoded and truncated to 16 chars. `None` when
/// `dir` holds no `*.token` files at all (the ABSENT-pool condition, #4642 —
/// there is no pool to identify).
///
/// # Why an account-set fingerprint and not the pool directory path
///
/// [`SpawnablePoolState::dir`] is a **local absolute path**, so it is the
/// wrong shape for any cross-host key — exactly the reason
/// [`crate::host_identity::repo_slug`] exists rather than keying on the
/// workspace root. A path
/// key is wrong in *both* directions here:
///
/// - **False negative.** Two hosts sharing the same accounts resolve
///   `~/.loom/tokens` to two different absolute paths (`/Users/a/...` vs
///   `/home/b/...`). A path-keyed broadcast would never match, making it
///   useless precisely in the deployment shape it exists for.
/// - **False positive.** Two hosts with genuinely *different* pools can
///   resolve to the same path string (identical usernames, or two checkouts
///   each holding their own `<repo>/.loom/tokens` repo-local shadow pool at
///   the same relative path). A path-keyed broadcast would suppress a peer
///   whose pool is healthy — the exact hazard
///   `work_finder::pool_preflight`'s module doc warns against.
///
/// Account names are the right key because **exhaustion is a property of the
/// accounts, not of the directory**: a `.bad_tokens` exhaustion mark and a
/// `.ranking` hard exclusion both record an upstream rate-limit state that is
/// shared by every host holding a credential for that same account. Two hosts
/// bootstrapped from the same accounts therefore fingerprint identically
/// (broadcast applies, correctly), and a repo-local shadow pool holding a
/// different account set fingerprints differently (broadcast does not apply,
/// also correctly).
///
/// # Why hashed rather than the names themselves
///
/// The advertisement rides a shared safehouse room. Account names come from
/// the pool's `*.token` filenames, which `tokens import-from-monitor` derives
/// from the account itself — potentially an email local-part. Hashing keeps
/// the key matchable without publishing account identities to the room.
#[must_use]
pub fn pool_account_fingerprint(dir: &Path) -> Option<String> {
    use sha2::Digest;

    let mut names: Vec<String> = list_token_files(dir).iter().map(|p| stem(p)).collect();
    if names.is_empty() {
        return None;
    }
    // `list_token_files` already sorts by path, but sort by *name* explicitly:
    // the key must not depend on the directory prefix in any way.
    names.sort();
    names.dedup();
    let mut hasher = sha2::Sha256::new();
    hasher.update(names.join("\n").as_bytes());
    Some(hex::encode(hasher.finalize())[..16].to_string())
}

/// Cap, in seconds, on how far into the future [`pool_clear_estimate`] will
/// ever report (issue #7607) — mirrors the `900 s` ceiling named in the
/// issue's backoff proposal. Purely a presentation bound: the role runner
/// re-checks [`spawnable_pool_state`] fresh on every tick regardless of this
/// estimate, so a too-early or too-late guess here never delays (or
/// artificially extends) a real readmission — it only shapes the
/// operator-facing log/detail text.
const POOL_CLEAR_ESTIMATE_CAP_SECS: i64 = 900;

/// Best-effort estimate of when the exhausted pool at `dir` might regain at
/// least one spawnable account (issue #7607): the earliest of every blocking
/// `.bad_tokens` exhaustion-cooldown clear instant
/// ([`super::bad_tokens::BlockingEntry::cooldown_remaining_secs`]) and every
/// `.ranking` hard-excluded row's `limit_reset` instant found in the pool,
/// capped at [`POOL_CLEAR_ESTIMATE_CAP_SECS`] from now (and never before
/// now). Diagnostic only — see [`POOL_CLEAR_ESTIMATE_CAP_SECS`]'s doc comment
/// for why this is never used as an actual gate.
#[must_use]
pub fn pool_clear_estimate(dir: &Path) -> chrono::DateTime<chrono::Utc> {
    let now = chrono::Utc::now();
    let cap = now + chrono::Duration::seconds(POOL_CLEAR_ESTIMATE_CAP_SECS);
    let mut best = cap;
    let ranking = RankingSnapshot::read(&dir.join(".ranking"));

    for file in list_token_files(dir) {
        let name = stem(&file);
        if let Some(entry) = blocking_entry_in_dir_with_snapshot(dir, &name, None, &ranking) {
            if let Some(remaining) = entry.cooldown_remaining_secs {
                let candidate = now + chrono::Duration::seconds(remaining.max(0));
                if candidate < best {
                    best = candidate;
                }
            }
        }
    }

    for row in &ranking.rows {
        if !is_hard_excluded(dir, &row.name, &row.status, &ranking) {
            continue;
        }
        if let Some(reset) = row.limit_reset.as_deref() {
            if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(reset, "%Y-%m-%dT%H:%M:%SZ") {
                let candidate = naive.and_utc();
                if candidate < best {
                    best = candidate;
                }
            }
        }
    }

    best.max(now)
}

/// Shared-pool hint for the *all-excluded* error path (issue #6614).
///
/// The dir-missing and no-`.token`-files error paths above both call
/// [`shared_pool_hint`], whose "also checked" wording is accurate there:
/// [`resolve_tokens_dir`] only probes the shared pool when the repo-local one
/// holds no token files, which is exactly those two cases. Reaching the
/// all-excluded path means the opposite — the resolved pool *did* hold
/// `.token` files, so the shared pool was **never consulted**, and reusing
/// "also checked" here would assert something false.
///
/// That silence is what made the #6614 incident hard to diagnose: a stale
/// repo-local `.loom/tokens/` (weeks older than the shared pool's last
/// bootstrap) shadowed a healthy shared pool, every one of its accounts
/// accumulated a `.bad_tokens` entry, and selection reported "empty pool" with
/// no mention that several healthy accounts sat one directory away.
/// [`resolve_tokens_dir`] prefers a repo-local pool merely for *having* token
/// files, regardless of their health, so this is a reachable steady state, not
/// a transient.
///
/// Returns an empty string only when the shared pool is disabled
/// (`LOOM_SHARED_TOKENS_DIR=""`) — there is genuinely nothing to point at.
///
/// Three remaining outcomes (issue #6758 added the third): the shared pool
/// holds no `.token` files at all (not an alternative); it holds files and at
/// least one is usable (a genuine shadowing — "SHADOWED POOL", recoverable by
/// retiring the repo-local copy); or it holds files but none are usable
/// (equally exhausted — retiring the repo-local pool would not help, since
/// re-auth is needed either way).
///
/// Both "at least one pool has files" branches also name each pool's
/// **spawnable account count** (`usable/total`, issue #7527) — before this,
/// the message only said "usable: yes/no", which could not distinguish "the
/// shared pool has 4 spawnable accounts" from "it has exactly 1", the
/// difference between "readmit one account and you're fine" and "you're one
/// bad probe away from the same trap on the shared pool too".
fn shadowed_shared_pool_hint(tokens_dir: &Path, ranking: &RankingSnapshot) -> String {
    let Some(shared) = shared_tokens_dir() else {
        return String::new();
    };
    if shared == tokens_dir {
        return "\n  pool identity: this IS the shared machine-level pool (no repo-local pool \
                shadowed it) — the exhaustion above is genuine, not a stale-copy artifact."
            .to_string();
    }
    if !has_token_files(&shared) {
        return format!(
            "\n  shared machine-level pool {} holds no .token files either, so it is not an \
             alternative here.",
            shared.display()
        );
    }
    let this_total = list_token_files(tokens_dir).len();
    let this_usable = usable_account_count_with_snapshot(tokens_dir, ranking);
    let shared_total = list_token_files(&shared).len();
    let shared_usable = usable_account_count(&shared);
    if shared_usable > 0 {
        return format!(
            "\n  SHADOWED POOL: a shared machine-level pool at {} also holds .token files and \
             was NOT consulted — a repo-local pool wins on merely HAVING token files, \
             regardless of health. Spawnable accounts: this pool {this_usable}/{this_total} \
             usable, shared pool {shared_usable}/{shared_total} usable. If the pool above is a \
             stale copy, re-bootstrap or remove it (`loom-daemon tokens bootstrap --force`) so \
             the shared pool is used.",
            shared.display()
        );
    }
    format!(
        "\n  shared machine-level pool {} holds .token files too, but none are currently usable \
         either (all bad-marked or .ranking-excluded) — no usable accounts anywhere \
         (this pool {this_usable}/{this_total} usable, shared pool {shared_usable}/{shared_total} \
         usable). Retiring the repo-local pool would not help; both pools need re-auth \
         (`loom-daemon tokens unblock <name>` or a fresh `loom-daemon tokens bootstrap`).",
        shared.display()
    )
}

/// Open `path` only when it is a regular file, without blocking on a FIFO or
/// device node (#18122).
fn open_regular_file(path: &Path) -> std::io::Result<std::fs::File> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(file)
}

pub(crate) fn read_token_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = open_regular_file(path)?;
    let mut raw = String::new();
    file.read_to_string(&mut raw)?;
    Ok(raw.split_whitespace().collect::<Vec<_>>().join(""))
}

fn list_token_files(tokens_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(tokens_dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(super::paths::is_token_file)
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

/// Recover an unnamed Claude account for a rotation. Use the same pool and
/// token normalization as selection, including the in-worktree refusal.
pub(crate) fn account_for_token(workspace: &Path, token: &str) -> Option<String> {
    if token.is_empty() {
        return None;
    }
    let dir = resolve_tokens_dir(workspace);
    let manifest = read_manifest_index(&dir);
    list_token_files(&dir).into_iter().find_map(|path| {
        let name = stem(&path);
        (!is_non_claude(&manifest, &name)
            && is_token_path(&path)
            && read_token_file(&path).is_ok_and(|key| key == token))
        .then_some(name)
    })
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string()
}

// ---------------------------------------------------------------------------
// Provider filtering + upstream-id lookup (issue #5609, design D8/D9)
// ---------------------------------------------------------------------------

/// `index.json` rows keyed by account name — the map this selector consults
/// both to skip a non-Claude account (D4/D8: no such row should exist once
/// #5607 lands, but this is the assertion that makes the defect
/// unrepresentable even if a stale pool directory survives an upgrade) and to
/// carry `upstream_id` through to the caller (D1/AC 6). A pool with no
/// `index.json` at all — a hand-provisioned pool, or one bootstrapped before
/// #5607 — yields an empty map, so every name below falls through the
/// fail-open default: treated as `claude`, `upstream_id = None`.
fn read_manifest_index(tokens_dir: &Path) -> HashMap<String, ManifestRow> {
    read_manifest_rows(&tokens_dir.join("index.json"))
        .into_iter()
        .map(|row| (row.name.clone(), row))
        .collect()
}

/// A name whose manifest row exists and names a provider other than Claude.
/// **Not** included: a name with no manifest row at all (fail-open, D6/D8).
fn is_non_claude(manifest: &HashMap<String, ManifestRow>, name: &str) -> bool {
    manifest
        .get(name)
        .is_some_and(|row| row.provider != AccountProvider::Claude)
}

fn upstream_id_for(manifest: &HashMap<String, ManifestRow>, name: &str) -> Option<String> {
    manifest.get(name).and_then(|row| row.upstream_id.clone())
}

fn strip_comment(line: &str) -> String {
    line.split('#').next().unwrap_or("").trim().to_string()
}

/// Parse a ranking line's optional 5h-utilization field (issue #4195). An
/// empty or unparseable field yields `None` ("unknown") — never coerced to
/// `0.0`, so an unmeasured account is never load-gated (see #4164).
fn parse_util(field: &str) -> Option<f64> {
    let field = field.trim();
    if field.is_empty() {
        return None;
    }
    field.parse::<f64>().ok()
}

/// One parsed `.ranking` row.
///
/// A struct rather than a tuple (it grew a 4th field in issue #4874): every
/// reader names the fields it wants, so adding a 5th cannot silently shift a
/// positional binding the way the #4243/#4344 drift did.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RankingRow {
    pub name: String,
    pub status: String,
    /// 5h-window utilization (issue #4195), when the row carries one.
    pub util_5h: Option<f64>,
    /// When the account's **binding** limit window resets (issue #4874), when
    /// the row carries one. Which window that is depends on the row's status —
    /// the writer already resolved it via
    /// [`crate::tokens_pool::check::limit_reset`]. Kept as the raw ISO-8601
    /// text the writer emitted; this parser does no time arithmetic.
    pub limit_reset: Option<String>,
}

/// Parse a single `.ranking` line into a [`RankingRow`].
///
/// This is the **shared** parser for the `name|status|5h_util|limit_reset`
/// format: `status` is the *second* pipe-delimited field, the third (5h
/// utilization, issue #4195) and fourth (binding-window reset instant, issue
/// #4874) are optional, so a legacy `name|status` or `name|status|5h_util` line
/// still parses with the absent fields as `None` (backward compatible). A row
/// that knows its reset but not its utilization writes an empty third field
/// (`name|status||limit_reset`), which parses back to `util_5h = None` — never
/// coerced to `0.0`. `#` comments are stripped; a blank/comment-only line, or
/// one whose name is empty, yields `None`.
///
/// Both the selector ([`read_ranking`]) and the daemon's capacity reader
/// ([`crate::capacity::read_ranking_at`]) consume the ranking through this one
/// function so the two readers can never de-sync on field positions again —
/// the #4243/#4344 drift where capacity treated the *last* field as the status
/// and mis-read every 3-field row's `5h_util` as the status word. A
/// format-drift conformance test (`capacity::tests`) pins them together.
#[must_use]
pub(crate) fn parse_ranking_line(line: &str) -> Option<RankingRow> {
    let stripped = strip_comment(line);
    if stripped.is_empty() {
        return None;
    }
    // `splitn(4, ..)` — NOT `splitn(3, ..)`: with a 3-way split a 4th segment
    // is swallowed into the utilization field and silently fails to parse as a
    // float, which is exactly how the reset instant would have been lost.
    let mut parts = stripped.splitn(4, '|');
    let name = parts.next().unwrap_or("").trim().to_string();
    let status = parts.next().unwrap_or("").trim().to_string();
    let util_5h = parts.next().and_then(parse_util);
    let limit_reset = parts.next().and_then(parse_reset);
    if name.is_empty() {
        return None;
    }
    Some(RankingRow {
        name,
        status,
        util_5h,
        limit_reset,
    })
}

/// Parse a ranking line's optional reset field (issue #4874). An empty
/// field yields `None` ("unknown") — the row is never given a fabricated
/// reset instant. The text is not date-validated here; the writer emits a
/// canonical `%Y-%m-%dT%H:%M:%SZ` instant and consumers that need a real
/// `DateTime` (the telemetry collector) parse it themselves and drop it on
/// failure.
fn parse_reset(field: &str) -> Option<String> {
    let field = field.trim();
    if field.is_empty() {
        return None;
    }
    Some(field.to_string())
}

#[cfg(test)]
std::thread_local! {
    /// Fired immediately after [`RankingSnapshot::read`] closes `.ranking`
    /// (the exact deterministic instant Linux `IN_CLOSE_NOWRITE` fires), so
    /// tests can atomically replace `.ranking` mid-selection without races.
    static AFTER_RANKING_READ_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        std::cell::RefCell::new(None);
}

/// Consistent single-read snapshot of `.ranking` (parsed rows + `fstat` age
/// and probe timestamp, #18122).
///
/// Captured from one open file descriptor and reused across ranked selection,
/// hard/stale exclusions, and `.bad_tokens` cooldown evidence so an atomic
/// `.ranking` replacement mid-selection can never mix cooldown release from a
/// new file with status rows from an earlier read.
#[derive(Debug, Clone, Default)]
pub(crate) struct RankingSnapshot {
    rows: Vec<RankingRow>,
    age_secs: Option<u64>,
    probed_at: Option<i64>,
}

impl RankingSnapshot {
    pub(crate) fn read(ranking_file: &Path) -> Self {
        use std::io::Read;
        let snapshot = (|| -> Option<Self> {
            let mut file = open_regular_file(ranking_file).ok()?;
            let meta = file.metadata().ok()?;
            let modified = meta.modified().ok();
            let age_secs = modified.map(|m| {
                std::time::SystemTime::now()
                    .duration_since(m)
                    .map_or(0, |d| d.as_secs())
            });
            let probed_at = Some(
                modified
                    .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs() as i64),
            );
            let mut text = String::new();
            file.read_to_string(&mut text).ok()?;
            let rows = text.lines().filter_map(parse_ranking_line).collect();
            Some(Self {
                rows,
                age_secs,
                probed_at,
            })
        })()
        .unwrap_or_default();

        #[cfg(test)]
        AFTER_RANKING_READ_HOOK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().as_mut() {
                hook();
            }
        });

        snapshot
    }

    fn is_fresh(&self) -> bool {
        self.age_secs.is_some_and(|age| age < RANKING_FRESH_SECONDS)
    }

    fn is_stale(&self) -> bool {
        self.age_secs
            .is_some_and(|age| age >= RANKING_FRESH_SECONDS)
    }

    pub(crate) fn local_evidence_row(&self, name: &str) -> Option<super::fleet_probe::EvidenceRow> {
        let probed_at = self.probed_at?;
        let row = self.rows.iter().find(|r| r.name == name)?;
        Some(super::fleet_probe::EvidenceRow {
            status: row.status.clone(),
            util_5h: row.util_5h,
            limit_reset: row.limit_reset.clone(),
            probed_at,
        })
    }

    pub(crate) fn hard_exclusions(&self, tokens_dir: &Path) -> HashMap<String, String> {
        self.rows
            .iter()
            .filter(|row| is_hard_excluded(tokens_dir, &row.name, &row.status, self))
            .map(|row| (row.name.clone(), row.status.clone()))
            .collect()
    }

    fn stale_exclusions(&self) -> HashSet<String> {
        if !self.is_stale() {
            return HashSet::new();
        }
        self.rows
            .iter()
            .filter(|row| !is_healthy_status(&row.status))
            .map(|row| row.name.clone())
            .collect()
    }
}

#[cfg(test)]
fn read_ranking(ranking_file: &Path) -> Vec<(String, String, Option<f64>)> {
    RankingSnapshot::read(ranking_file)
        .rows
        .into_iter()
        .map(|row| (row.name, row.status, row.util_5h))
        .collect()
}

fn read_allowlist_lines(allowlist_file: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(allowlist_file) else {
        return Vec::new();
    };
    text.lines()
        .map(strip_comment)
        .filter(|s| !s.is_empty())
        .collect()
}

/// Soft-fail read of `.loom/config.json` -> `tokens.spreadTopN` through
/// [`crate::config_resolver`] (so the `.loom-project/` tier is honored like
/// every other migrated config surface, #4058/#4241). Missing file, parse
/// error, missing key, non-int, or bool all resolve to `None`. Shape copied
/// from [`crate::token_ranking_refresh::read_token_ranking_refresh_config`].
fn read_config_spread_top_n(workspace: &Path) -> Option<i64> {
    let effective = crate::config_resolver::resolve_effective_config(workspace);
    let spread = crate::config_resolver::get_path(&effective, "tokens.spreadTopN")?;
    // Reject bool (serde_json's Value::Bool is distinct from Number, so this
    // is naturally excluded) and non-integers.
    spread.as_i64()
}

/// Resolve the rotation-window cap: env > config > default (unbounded).
/// A configured/env value `<= 0` also means unbounded. `Some(1)` restores
/// the historical greedy first-eligible behavior.
fn resolve_spread_top_n(workspace: &Path) -> Option<usize> {
    if let Ok(raw) = std::env::var("LOOM_TOKEN_SPREAD_TOP_N") {
        let n: i64 = raw.trim().parse().unwrap_or(0);
        return if n >= 1 { Some(n as usize) } else { None };
    }
    if let Some(n) = read_config_spread_top_n(workspace) {
        return if n >= 1 { Some(n as usize) } else { None };
    }
    None
}

/// How to choose among the eligible accounts in each tier (#18122).
enum SelectionOrder {
    Legacy,
    /// Step the host cursor through the sorted accounts, passing over `leaving`
    /// when there is a sibling to take instead.
    HostRotation {
        leaving: Option<String>,
    },
    ActiveWindow {
        window_size: usize,
        rotate_secs: u64,
        now_secs: u64,
        repo_slug: String,
    },
}

impl SelectionOrder {
    fn resolve(draw: Draw<'_>, now_secs: u64) -> Self {
        // An older wrapper doesn't report which accounts it has tried.
        // Affinity would hand it the saturated account on every retry, so let
        // the cursor carry it through the pool as its own release did.
        if let Some(current) = draw.unreported_from {
            return Self::HostRotation {
                leaving: Some(current.to_owned()),
            };
        }
        // With even one registered seat, spawn-claude delegates rotation to
        // the host for *every* account. A capacity fault leaves no bad mark
        // or retry history for the next dispatch, so advance the host cursor
        // even when the registered seat itself is ineligible.
        if claude_seat::seat_root().is_some_and(|root| claude_seat::has_seats(&root)) {
            return Self::HostRotation { leaving: None };
        }
        let Some(repo_slug) = repo_affinity_slug(draw.workspace) else {
            return Self::Legacy;
        };
        let (window_size, rotate_secs) = resolve_active_window_knobs(draw.workspace);
        match window_size {
            Some(window_size) => Self::ActiveWindow {
                window_size,
                rotate_secs,
                now_secs,
                repo_slug,
            },
            None => Self::Legacy,
        }
    }

    fn pick(
        &self,
        tokens_dir: &Path,
        mut eligible: Vec<SelectedToken>,
        rng: &mut Rng,
    ) -> Option<SelectedToken> {
        if eligible.is_empty() {
            return None;
        }
        // Keep legacy ranking order. The other strategies need a stable
        // account order even if the ranking or allowlist is rewritten.
        if !matches!(self, Self::Legacy) {
            eligible.sort_by(|a, b| a.name.cmp(&b.name));
            eligible.dedup_by(|a, b| a.name == b.name);
        }
        let index = match self {
            Self::ActiveWindow {
                window_size,
                rotate_secs,
                now_secs,
                repo_slug,
            } => pick_active_window_index(
                eligible.len(),
                *window_size,
                *rotate_secs,
                *now_secs,
                repo_slug,
            ),
            Self::HostRotation { leaving } => {
                let index = next_rotation_index(tokens_dir, eligible.len(), rng);
                if leaving.as_ref() == Some(&eligible[index].name) {
                    (index + 1) % eligible.len()
                } else {
                    index
                }
            }
            Self::Legacy => next_rotation_index(tokens_dir, eligible.len(), rng),
        };
        Some(eligible.swap_remove(index))
    }
}

fn parse_env_i64(var: &str) -> Option<i64> {
    std::env::var(var)
        .ok()
        .and_then(|raw| raw.trim().parse::<i64>().ok())
}

/// Resolve `(active_window_size, active_window_rotate_secs)` for `workspace`
/// (#18122).
///
/// Precedence:
/// - `LOOM_TOKEN_ACTIVE_WINDOW_SIZE` > `tokens.activeWindowSize` > `4`
///   (`<= 0` returns `None` for window size, restoring full-pool rotation).
/// - `LOOM_TOKEN_ACTIVE_WINDOW_ROTATE_SECS` > `tokens.activeWindowRotateSecs` >
///   `1800` (positive integers only, clamped `>= 60`).
fn resolve_active_window_knobs(workspace: &Path) -> (Option<usize>, u64) {
    let env_size = parse_env_i64(ACTIVE_WINDOW_SIZE_ENV);
    let env_rotate = parse_env_i64(ACTIVE_WINDOW_ROTATE_SECS_ENV).filter(|&n| n > 0);

    let effective = (env_size.is_none() || env_rotate.is_none())
        .then(|| crate::config_resolver::resolve_effective_config(workspace));

    let raw_size = env_size.or_else(|| {
        effective
            .as_ref()
            .and_then(|cfg| crate::config_resolver::get_path(cfg, "tokens.activeWindowSize"))
            .and_then(serde_json::Value::as_i64)
    });
    let window_size = match raw_size {
        Some(n) if n <= 0 => None,
        Some(n) => Some(n as usize),
        None => Some(DEFAULT_ACTIVE_WINDOW_SIZE),
    };

    let raw_rotate = env_rotate.or_else(|| {
        effective
            .as_ref()
            .and_then(|cfg| crate::config_resolver::get_path(cfg, "tokens.activeWindowRotateSecs"))
            .and_then(serde_json::Value::as_i64)
            .filter(|&n| n > 0)
    });
    let rotate_secs = raw_rotate.map_or(DEFAULT_ACTIVE_WINDOW_ROTATE_SECS, |n| {
        (n as u64).max(MIN_ACTIVE_WINDOW_ROTATE_SECS)
    });

    (window_size, rotate_secs)
}

/// Deterministic index into a name-sorted `len`-account ring using a rotating
/// active window of width `min(window_size, len)` and repository affinity hash
/// (#18122).
///
/// Every host sharing the same healthy account set sorts `eligible` by account
/// name, slices the same `W`-wide window at epoch `now_secs / rotate_secs`, and
/// maps `repo_slug` to the same slot inside that window without shared state.
/// Over `len` epochs, the window advances one slot per epoch so every account
/// serves an identical `W / len` duty cycle.
#[must_use]
pub fn pick_active_window_index(
    len: usize,
    window_size: usize,
    rotate_secs: u64,
    now_secs: u64,
    repo_slug: &str,
) -> usize {
    if len <= 1 {
        return 0;
    }
    let rotate_secs = rotate_secs.max(MIN_ACTIVE_WINDOW_ROTATE_SECS);
    let w = window_size.clamp(1, len);
    let offset = ((now_secs / rotate_secs) % (len as u64)) as usize;
    let pick_within = (repo_affinity_hash(repo_slug) % (w as u64)) as usize;
    (offset + pick_within) % len
}

fn current_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Resolve the tier-1 5h-load threshold (issue #4195): `LOOM_TOKEN_5H_LOAD_GATE`
/// env var (parsed as a float) → the constant default [`DEFAULT_5H_LOAD_GATE`].
/// An unset or unparseable env value falls back to the default. Mirrors
/// `select.py:_resolve_load_gate` so both implementations gate identically.
///
/// `pub(crate)` (rather than private) so [`super::bad_tokens`]'s ambiguous-entry
/// early-release check (#7538) reuses this exact resolution — including the env
/// override — instead of duplicating the threshold.
pub(crate) fn resolve_load_gate() -> f64 {
    if let Ok(raw) = std::env::var("LOOM_TOKEN_5H_LOAD_GATE") {
        if let Ok(v) = raw.trim().parse::<f64>() {
            return v;
        }
    }
    DEFAULT_5H_LOAD_GATE
}

/// Names tried in one pass through a launch's pool, newest last. The wrapper
/// carries these between selector calls and the proxy holds them on the host.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct RotationHistory(Vec<String>);

impl RotationHistory {
    pub fn record(&mut self, current: &str) {
        // A repeat means the previous draw exhausted the untried accounts.
        // Start a new pass with that account as the first one tried.
        if self.0.iter().any(|name| name == current) {
            self.0.clear();
        }
        self.0.push(current.to_owned());
    }
}

/// The account an unpinned draw is moving off, if any (#18122).
#[derive(Clone, Copy, Debug, Default)]
pub enum RotateFrom<'a> {
    /// A fresh launch. Repository affinity applies.
    #[default]
    Launch,
    /// A retry that reports every account its launch has tried.
    Tried(&'a RotationHistory),
    /// A retry from an installed wrapper that predates the history protocol.
    /// Only the account it is running on is known.
    Unreported(&'a str),
}

/// Eligibility shared by every tier, including fallback passes.
#[derive(Clone, Copy)]
struct Draw<'a> {
    workspace: &'a Path,
    model_class: Option<&'a str>,
    tried: &'a [String],
    /// See [`RotateFrom::Unreported`].
    unreported_from: Option<&'a str>,
}

impl Draw<'_> {
    fn is_retry(self) -> bool {
        !self.tried.is_empty() || self.unreported_from.is_some()
    }

    fn skips_in(self, tokens_dir: &Path, name: &str, ranking: &RankingSnapshot) -> bool {
        self.tried.iter().any(|tried| tried == name)
            || blocking_entry_in_dir_with_snapshot(tokens_dir, name, self.model_class, ranking)
                .is_some()
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_ranked_candidates(
    tokens_dir: &Path,
    ranking: &RankingSnapshot,
    draw: Draw<'_>,
    allowed_on_retry: Option<&HashSet<String>>,
    cap: Option<usize>,
    healthy_only: bool,
    load_gate: f64,
    manifest: &HashMap<String, ManifestRow>,
) -> Vec<SelectedToken> {
    let mut out = Vec::new();
    for row in &ranking.rows {
        let name = &row.name;
        let status = &row.status;
        if allowed_on_retry.is_some_and(|allowed| !allowed.contains(name)) {
            continue;
        }
        if is_hard_excluded(tokens_dir, name, status, ranking) {
            continue;
        }
        if healthy_only && !is_healthy_status(status) {
            continue;
        }
        // #5609: a manifest row naming a non-Claude provider is never
        // selected by the Claude selector, regardless of ranking status.
        if is_non_claude(manifest, name) {
            continue;
        }
        // Load gate (issue #4195): the preferred pass additionally excludes
        // accounts at/above the 5h-window load threshold. An unknown
        // (unmeasured) utilization is never gated. The fallback pass drops the
        // gate so a fully-loaded pool still dispatches.
        if healthy_only {
            if let Some(u) = row.util_5h {
                if u >= load_gate {
                    continue;
                }
            }
        }
        let token_file = tokens_dir.join(format!("{name}.token"));
        if !is_token_path(&token_file) {
            continue;
        }
        if draw.skips_in(tokens_dir, name, ranking) {
            continue;
        }
        let Ok(key) = read_token_file(&token_file) else {
            continue;
        };
        if key.is_empty() {
            continue;
        }
        let upstream_id = upstream_id_for(manifest, name);
        out.push(SelectedToken {
            name: name.clone(),
            file: token_file,
            key,
            mode: "ranked",
            upstream_id,
        });
        if let Some(cap) = cap {
            if out.len() >= cap {
                break;
            }
        }
    }
    out
}

/// Strategy 1: select from the single `.ranking` snapshot, using the rotating
/// active window when repo affinity is active (#18122), else rotating
/// one-per-account across eligible entries.
///
/// On a retry (`draw.is_retry()`), when `governing_allowlist` is `Some`,
/// ranked selection stays within the operator's usable pin even under
/// `spreadTopN`, while unpinned draws keep full spillover.
fn try_ranking(
    tokens_dir: &Path,
    ranking: &RankingSnapshot,
    draw: Draw<'_>,
    rng: &mut Rng,
    governing_allowlist: Option<&HashSet<String>>,
    manifest: &HashMap<String, ManifestRow>,
    order: &SelectionOrder,
) -> Option<SelectedToken> {
    if !ranking.is_fresh() {
        return None;
    }

    let cap = resolve_spread_top_n(draw.workspace);
    let load_gate = resolve_load_gate();
    let allowed_on_retry = draw.is_retry().then_some(governing_allowlist).flatten();

    let mut eligible = collect_ranked_candidates(
        tokens_dir,
        ranking,
        draw,
        allowed_on_retry,
        cap,
        true,
        load_gate,
        manifest,
    );
    if eligible.is_empty() {
        eligible = collect_ranked_candidates(
            tokens_dir,
            ranking,
            draw,
            allowed_on_retry,
            cap,
            false,
            load_gate,
            manifest,
        );
    }
    order.pick(tokens_dir, eligible, rng)
}

fn select_from_unranked_files(
    tokens_dir: &Path,
    mut files: Vec<PathBuf>,
    mode: &'static str,
    rng: &mut Rng,
    order: &SelectionOrder,
) -> Option<SelectedToken> {
    if matches!(order, SelectionOrder::Legacy) {
        rng.shuffle(&mut files);
    }
    let mut valid = files.into_iter().filter_map(|token_file| {
        let key = read_token_file(&token_file).ok()?;
        (!key.is_empty()).then(|| SelectedToken {
            name: stem(&token_file),
            file: token_file,
            key,
            mode,
            // Filled by the caller from the manifest.
            upstream_id: None,
        })
    });
    match order {
        SelectionOrder::Legacy => valid.next(),
        _ => order.pick(tokens_dir, valid.collect(), rng),
    }
}

/// Token files `allowlist_names` offers this draw.
fn allowlist_candidates_from_names(
    tokens_dir: &Path,
    ranking: &RankingSnapshot,
    allowlist_names: &[String],
    draw: Draw<'_>,
    exclude: &HashSet<String>,
) -> Vec<PathBuf> {
    allowlist_names
        .iter()
        .filter(|name| !exclude.contains(*name))
        .map(|name| tokens_dir.join(format!("{name}.token")))
        .filter(|f| is_token_path(f) && !draw.skips_in(tokens_dir, &stem(f), ranking))
        .collect()
}

/// Returns the set of pinned account names when `.allowlist` holds at least
/// one account this launch could actually run on (ignoring retry history).
/// Retry history chooses among the operator's usable pinned accounts and must
/// never widen into unpinned accounts, whereas a pin whose accounts are all
/// dead/unusable yields to the pool.
fn governing_allowlist(
    tokens_dir: &Path,
    ranking: &RankingSnapshot,
    allowlist_names: &[String],
    draw: Draw<'_>,
    hard: &HashSet<String>,
) -> Option<HashSet<String>> {
    if allowlist_names.is_empty() {
        return None;
    }
    let fresh_draw = Draw {
        tried: &[],
        unreported_from: None,
        ..draw
    };
    let has_usable =
        allowlist_candidates_from_names(tokens_dir, ranking, allowlist_names, fresh_draw, hard)
            .iter()
            .any(|file| read_token_file(file).is_ok_and(|key| !key.is_empty()));
    has_usable.then(|| allowlist_names.iter().cloned().collect())
}

/// Strategies 2 and 3: the allowlist, then the whole pool unless the
/// allowlist governs this draw.
#[allow(clippy::too_many_arguments)]
fn try_unranked(
    tokens_dir: &Path,
    ranking: &RankingSnapshot,
    allowlist_names: &[String],
    allowlist_governs: bool,
    draw: Draw<'_>,
    rng: &mut Rng,
    exclude: &HashSet<String>,
    manifest: &HashMap<String, ManifestRow>,
    order: &SelectionOrder,
) -> Option<SelectedToken> {
    let allowed =
        allowlist_candidates_from_names(tokens_dir, ranking, allowlist_names, draw, exclude);
    let mut selected = select_from_unranked_files(tokens_dir, allowed, "allowlist", rng, order);
    if selected.is_none() && !allowlist_governs {
        selected = try_random(tokens_dir, ranking, draw, rng, exclude, order);
    }
    selected.map(|mut token| {
        token.upstream_id = upstream_id_for(manifest, &token.name);
        token
    })
}

/// Strategy 3: pick from all tokens.
fn try_random(
    tokens_dir: &Path,
    ranking: &RankingSnapshot,
    draw: Draw<'_>,
    rng: &mut Rng,
    exclude: &HashSet<String>,
    order: &SelectionOrder,
) -> Option<SelectedToken> {
    let candidates: Vec<PathBuf> = list_token_files(tokens_dir)
        .into_iter()
        .filter(|p| {
            let name = stem(p);
            !exclude.contains(&name) && !draw.skips_in(tokens_dir, &name, ranking)
        })
        .collect();
    select_from_unranked_files(tokens_dir, candidates, "random", rng, order)
}

/// Select an OAuth token using the 3-tier algorithm.
///
/// `workspace` should be the canonical repo root containing `.loom/tokens/`
/// (the *main* checkout root when called from a worktree). Pass `rng: None`
/// for production use (entropy-seeded); tests inject a seeded [`Rng`] for
/// determinism.
///
/// # Errors
/// Returns [`EmptyTokenPoolError`] when `.loom/tokens/` is missing, holds no
/// `.token` files, or every token is marked bad.
pub fn select_token(
    workspace: &Path,
    rng: Option<&mut Rng>,
) -> Result<SelectedToken, EmptyTokenPoolError> {
    select_token_for_class(workspace, rng, None)
}

/// [`select_token`], skipping only accounts bad-marked **for the model class
/// `model` belongs to** (issue #8058).
///
/// `model` is a raw model alias or pinned ID — whatever reached
/// `tokens select --model` / `$LOOM_MODEL` — resolved here through
/// [`super::bad_tokens::model_class_of`], the same classifier the sweep
/// orchestrator's cost ladder uses. `None`, an empty value, **or a model the
/// classifier does not recognize** all reproduce [`select_token`] exactly:
/// every `.bad_tokens` entry blocks, whatever class it names. Selection must
/// never fail closed on a model name it does not know, so an unrecognized
/// value warns on stderr and degrades rather than erroring.
///
/// With a recognized model, an account whose only live mark is scoped to a
/// *different* class stays selectable. This is the Opus-starves-Sonnet fix: an
/// account that hit its Opus ceiling is still able to run Sonnet work.
///
/// The narrowing is confined to `.bad_tokens`. The `.ranking`-sourced hard and
/// advisory exclusion sets ([`is_hard_excluded`], [`stale_ranking_exclusions`])
/// stay account-wide, because `.ranking` carries no per-class state to narrow
/// them with (that is #8058's Phase 3) — so this can only ever readmit an
/// account on class-scoped `.bad_tokens` evidence, never on a guess.
///
/// # Errors
/// Same as [`select_token`].
pub fn select_token_for_model(
    workspace: &Path,
    rng: Option<&mut Rng>,
    model: Option<&str>,
) -> Result<SelectedToken, EmptyTokenPoolError> {
    select_token_for_model_rotating(workspace, rng, model, RotateFrom::Launch)
}

/// A rotation can move off a saturated account without writing a bad mark.
pub(crate) fn select_token_for_model_rotating(
    workspace: &Path,
    rng: Option<&mut Rng>,
    model: Option<&str>,
    rotate_from: RotateFrom<'_>,
) -> Result<SelectedToken, EmptyTokenPoolError> {
    let model_class = match model.map(str::trim).filter(|m| !m.is_empty()) {
        Some(raw) => match super::bad_tokens::model_class_of(raw) {
            Some(class) => Some(class),
            None => {
                eprintln!(
                    "warning: model '{raw}' is not a recognized Claude model class; \
                     selecting account-wide (no per-class skip)"
                );
                None
            }
        },
        None => None,
    };
    let (tried, unreported_from): (&[String], _) = match rotate_from {
        RotateFrom::Launch => (&[], None),
        RotateFrom::Tried(history) => (&history.0, None),
        RotateFrom::Unreported(current) => (&[], Some(current)),
    };
    select_inner(
        Draw {
            workspace,
            model_class: model_class.as_deref(),
            tried,
            unreported_from,
        },
        rng,
        current_unix_secs(),
    )
}

/// [`select_token_for_model`] with an **already-normalized** class
/// (`haiku`/`sonnet`/`opus`/`fable`). Callers that hold a raw model should use
/// [`select_token_for_model`] so the classification happens in exactly one
/// place; this is the seam the tests and the tiers below share.
///
/// # Errors
/// Same as [`select_token`].
pub fn select_token_for_class(
    workspace: &Path,
    rng: Option<&mut Rng>,
    model_class: Option<&str>,
) -> Result<SelectedToken, EmptyTokenPoolError> {
    select_token_for_class_at(workspace, rng, model_class, current_unix_secs())
}

/// Clock-injected [`select_token_for_class`] seam so active-window epoch
/// rotation is deterministically testable without sleeping (#18122).
pub fn select_token_for_class_at(
    workspace: &Path,
    rng: Option<&mut Rng>,
    model_class: Option<&str>,
    now_secs: u64,
) -> Result<SelectedToken, EmptyTokenPoolError> {
    select_inner(
        Draw {
            workspace,
            model_class,
            tried: &[],
            unreported_from: None,
        },
        rng,
        now_secs,
    )
}

/// The inputs of the one `tokens select` that draws a Claude launch's seat
/// (#15975): `spawn-claude.sh`'s launch-time call and the launcher's own draw
/// both build this, so the two cannot drift apart in what they ask for.
#[derive(Debug, Default, Clone, Copy)]
pub struct LaunchSeatRequest<'a> {
    /// Raw model alias or pinned ID this launch will run (`--model`, issue
    /// #8058), narrowing the `.bad_tokens` skip to that model's class.
    pub model: Option<&'a str>,
    /// `--pin-account` (issue #14981): the one Claude account a session
    /// resume may run in; `None` selects as usual.
    pub pin_account: Option<&'a str>,
    /// What an unpinned retry is moving off. Never persists a mark.
    pub rotate_from: RotateFrom<'a>,
    /// `--auto-unpin`: clear a pinned allowlist first when every pinned
    /// account has hit the failure-count threshold.
    pub auto_unpin: bool,
}

/// Select the Claude seat a launch will run on, exactly as `tokens select`
/// does for `spawn-claude.sh` (#15975): the launcher's own draw and the
/// adapter's `tokens select` both come through here, so the two cannot drift
/// apart in what they ask the pool for.
///
/// In the adapter's order:
///
/// - **`auto_unpin`** (#4228): when every account on the allowlist has reached
///   the consecutive-failure threshold, the pin is cleared and the counters
///   reset, so an operator pin cannot trap the spawner on a set of exhausted
///   accounts. Its advisory is printed to stderr, never treated as a failure.
/// - **Routine `.bad_tokens` hygiene** (#4643): best effort — a cleanup
///   failure never blocks a spawn, and `is_bad` already ignores aged-out
///   entries, so this only bounds the file.
/// - **`pin_account`** (#14981) replaces the draw with one named account and
///   fails closed when it cannot be used; it never falls back to another.
/// - Otherwise `model` (#8058) narrows the `.bad_tokens` skip to one model
///   class — `None` or an unrecognized model degrades to account-wide, never
///   an error. `None` is bit-for-bit [`select_token`].
///
/// # Errors
/// [`EmptyTokenPoolError`] when no account can be honoured — an empty pool,
/// every account bad for the requested class, or a `pin_account` that cannot
/// be used (never a fallback to another account).
pub fn select_launch_seat(
    workspace: &Path,
    request: LaunchSeatRequest<'_>,
) -> Result<SelectedToken, EmptyTokenPoolError> {
    if request.auto_unpin {
        if let Some(msg) = super::maybe_auto_unpin(workspace) {
            eprintln!("{msg}");
        }
    }
    let _ = super::bad_tokens::cleanup_bad_tokens(
        workspace,
        super::bad_tokens::DEFAULT_CLEANUP_MAX_AGE_SECS,
    );
    match request.pin_account {
        Some(pin) => {
            let class = request
                .model
                .and_then(|m| super::bad_tokens::model_class_of(m.trim()));
            select_pinned_token(workspace, pin, class.as_deref())
        }
        None => {
            select_token_for_model_rotating(workspace, None, request.model, request.rotate_from)
        }
    }
}

/// The 3-tier algorithm proper.
fn select_inner(
    draw: Draw<'_>,
    rng: Option<&mut Rng>,
    now_secs: u64,
) -> Result<SelectedToken, EmptyTokenPoolError> {
    let workspace = draw.workspace;
    let tokens_dir = &resolve_tokens_dir(workspace);
    if !tokens_dir.is_dir() {
        return Err(EmptyTokenPoolError(format!(
            "Token directory does not exist: {}{}. Run `loom-daemon tokens bootstrap` to populate \
             the shared machine-level pool.{}",
            tokens_dir.display(),
            shared_pool_hint(),
            retired_pool_notice(workspace)
        )));
    }

    let all_tokens = list_token_files(tokens_dir);
    if all_tokens.is_empty() {
        return Err(EmptyTokenPoolError(format!(
            "No .token files in {}{}. Run `loom-daemon tokens bootstrap` to populate the shared \
             machine-level pool.{}",
            tokens_dir.display(),
            shared_pool_hint(),
            retired_pool_notice(workspace)
        )));
    }

    let mut owned_rng;
    let rng: &mut Rng = match rng {
        Some(r) => r,
        None => {
            owned_rng = Rng::from_entropy();
            &mut owned_rng
        }
    };

    // Capture `.ranking`, `index.json`, and `.allowlist` once so every pass
    // (including ranked preference, stale advisory exclusions, fail-safe
    // retry, and full-pass sibling revisit) operates on one consistent
    // snapshot (#18122).
    let ranking = RankingSnapshot::read(&tokens_dir.join(".ranking"));
    let allowlist_names = read_allowlist_lines(&tokens_dir.join(".allowlist"));

    // #5609 (design D8/D9): `index.json` rows keyed by name, consulted below
    // both to skip a non-Claude account and to carry `upstream_id` through to
    // the caller. A pool with no manifest is an empty map — fail-open, D6/D8.
    let manifest = read_manifest_index(tokens_dir);

    // Three exclusion sets, folded into one `hard`/`exclude` pair (#5629,
    // #5609):
    //   hard       — `exhausted`/`blocked` at ANY ranking age; never readmitted.
    //   non_claude — a manifest row naming a provider other than Claude
    //                (D4/D8); durable and permanent like `hard`, so it is
    //                folded into `hard` rather than only `exclude` — the
    //                fail-safe retry below must never readmit it either.
    //   advisory   — other non-healthy statuses from a *stale* ranking
    //                (#3894); readmitted by the fail-safe if they would empty
    //                the pool.
    let hard_map = ranking.hard_exclusions(tokens_dir);
    let mut hard: HashSet<String> = hard_map.keys().cloned().collect();
    let non_claude: HashSet<String> = manifest
        .iter()
        .filter(|(_, row)| row.provider != AccountProvider::Claude)
        .map(|(name, _)| name.clone())
        .collect();
    hard.extend(non_claude.iter().cloned());

    let mut exclude = ranking.stale_exclusions();
    exclude.extend(hard.iter().cloned());

    let governing = governing_allowlist(tokens_dir, &ranking, &allowlist_names, draw, &hard);
    let order = SelectionOrder::resolve(draw, now_secs);

    let attempt = |pass_draw: Draw<'_>, rng: &mut Rng| -> Option<SelectedToken> {
        if let Some(selected) =
            try_ranking(tokens_dir, &ranking, pass_draw, rng, governing.as_ref(), &manifest, &order)
        {
            return Some(selected);
        }
        if let Some(selected) = try_unranked(
            tokens_dir,
            &ranking,
            &allowlist_names,
            governing.is_some(),
            pass_draw,
            rng,
            &exclude,
            &manifest,
            &order,
        ) {
            return Some(selected);
        }
        // Fail-safe: the *advisory* exclusions emptied the pool. Retry with
        // only the hard exclusions still in force, so a live pool never
        // hard-fails on stale advice — but an account the ranking positively
        // reports as exhausted/blocked, or that the manifest positively
        // reports as a non-Claude provider, is still never handed out.
        if exclude.len() > hard.len() {
            if let Some(selected) = try_unranked(
                tokens_dir,
                &ranking,
                &allowlist_names,
                governing.is_some(),
                pass_draw,
                rng,
                &hard,
                &manifest,
                &order,
            ) {
                return Some(selected);
            }
        }
        None
    };

    if let Some(selected) = attempt(draw, rng) {
        return Ok(selected);
    }

    // Only after every tier (including stale-ranking fallback) has failed
    // may we revisit a sibling. Keep the current account excluded, and reuse
    // the exact same `.ranking` / `.allowlist` snapshot.
    let mut final_draw = draw;
    if let [.., _, current] = draw.tried {
        let revisit_draw = Draw {
            tried: std::slice::from_ref(current),
            ..draw
        };
        if let Some(selected) = attempt(revisit_draw, rng) {
            return Ok(selected);
        }
        final_draw = revisit_draw;
    }

    // Per-token exclusion detail (#4643): say WHY each account was excluded and
    // WHICH binary decided, so a recurrence is diagnosable from the sweep log
    // alone instead of by reading this source file.
    let detail: String = all_tokens
        .iter()
        .map(|f| {
            let name = stem(f);
            if final_draw.tried.contains(&name) {
                format!("\n  - {name}: current account skipped for this rotation")
            } else if governing
                .as_ref()
                .is_some_and(|names| !names.contains(&name))
            {
                format!("\n  - {name}: outside the operator allowlist (`tokens pin status`)")
            } else {
                format!(
                    "\n  - {}",
                    describe_exclusion(
                        tokens_dir,
                        f,
                        draw.model_class,
                        &ranking,
                        &hard_map,
                        &manifest,
                    )
                )
            }
        })
        .collect();
    // #8058: name the class the selection was scoped to, so an operator
    // reading an empty-pool failure can tell "every account is dead" apart
    // from "every account is dead *for opus*".
    let class_note = match draw.model_class {
        Some(class) => format!(
            "\n  model class: {class} (accounts bad-marked only for another class were \
             still eligible)"
        ),
        None => String::new(),
    };
    Err(EmptyTokenPoolError(format!(
        "All {} tokens in {} are marked bad, empty, or .ranking-excluded.{detail}{class_note}\n  \
         deciding binary: {}\n  \
         exhaustion cooldown: {}s (override {EXHAUSTION_COOLDOWN_ENV}); auth entries never \
         expire — clear them with `loom-daemon tokens unblock <name>` \
         (add --all-reasons to drop non-auth entries too).\n  \
         Inspect .bad_tokens or run `loom-daemon tokens bootstrap --force`.{}",
        all_tokens.len(),
        tokens_dir.display(),
        deciding_binary_identity(),
        exhaustion_cooldown_secs(),
        shadowed_shared_pool_hint(tokens_dir, &ranking),
    )))
}

#[cfg(test)]
#[path = "select_tests.rs"]
mod tests;

/// Account-pinned selection for a session resume (#14981). A child module so
/// it reuses this file's private eligibility helpers.
#[path = "select_pin.rs"]
mod pin;
pub use pin::select_pinned_token;
