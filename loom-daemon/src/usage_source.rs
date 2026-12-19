//! Which on-disk store a launch's per-model token usage must be read from
//! (Issue #8507).
//!
//! # Why a seam exists at all
//!
//! Per-model token attribution used to be one hard-wired reader:
//! [`crate::transcript_tokens`], which sums Claude Code's own JSONL
//! transcripts under `${CLAUDE_CONFIG_DIR:-~/.claude}/projects/`. No other
//! runtime writes that file, so a sweep or role tick dispatched on OpenCode
//! produced **no** `tokens_by_model` at all — and downstream, no model badge
//! on the public fleet feed, which is what #8507 reported for the GLM-5.3
//! trial's 46 merged PRs.
//!
//! Sweep and role-tick outcomes share this mapping from launch runtime to usage store.
//!
//! # The contract every source keeps
//!
//! - **Unknown is not zero.** A source that finds nothing returns `None`, not
//!   `Some(vec![])`; the consumer then omits the field rather than publishing
//!   a fabricated zero-token breakdown.
//! - **Never guess a model name.** A source only ever reports a model id it
//!   actually read off disk (see `reconcile.ts`'s equivalent rule downstream).
//! - **The runtime comes from the launch, not from config.** Every caller
//!   resolves it from the launch's own `# LOOM_LAUNCH` record
//!   ([`crate::launch_record::RuntimeAttribution`]) — the ground truth of what
//!   ran — never from the dispatch-time configuration, which records only what
//!   was *requested*.
//! - **An unrecognised runtime falls back to the Claude reader.** That keeps
//!   every pre-#8507 payload byte-identical: a Claude/legacy spawn writes no
//!   launch record at all, so its `runtime` is `None`, which selects exactly
//!   the reader it has always used.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::script_helpers::sweep_experiment::ModelUsageTotals;

/// The `runtime` value (as written to the `# LOOM_LAUNCH` record by
/// `worker_spawn::run`) that selects the OpenCode session-store reader.
pub const OPENCODE_RUNTIME: &str = "opencode";

/// The `runtime` value that selects the Kimi Code CLI session-store reader
/// (Issue #8564). Matches `defaults/runtimes/kimi.json`'s own `runtime` key,
/// which is what `worker_spawn::run` writes into the launch record.
pub const KIMI_RUNTIME: &str = "kimi";

/// The `runtime` value that selects the Codex rollout-store reader (Issue
/// #8594).
///
/// Codex is a **legacy-adapter** runtime (`spawn-codex.sh`), not a native
/// harness, so it writes no `# LOOM_LAUNCH` record and this value never
/// appears in one. It reaches [`UsageSource::for_runtime`] through
/// [`usage_runtime_fallback`] instead — see that function for why that path
/// exists and why it cannot perturb any other runtime.
pub const CODEX_RUNTIME: &str = "codex";

/// The `runtime` value that selects the Pi event-stream reader (Issue #8594,
/// the Pi half). Pi is a native harness, so this is the value
/// `worker_spawn::run` writes into its `# LOOM_LAUNCH` record.
pub const PI_RUNTIME: &str = "pi";

/// The `runtime` value that selects the Antigravity launch-log reader (Issue
/// #16152). Matches `defaults/runtimes/agy.json`'s own `runtime` key, which
/// `worker_spawn::run` writes into the launch record — the second route of
/// the Gemini pilot (#14945), priced against the same Gemini rows the
/// OpenCode route reads.
pub const AGY_RUNTIME: &str = "agy";

/// The store a given runtime's per-model token usage is read from.
///
/// Deliberately an enum rather than a bare boolean: each runtime with a store
/// of its own gets a variant, and a new variant here is the one place that has
/// to change when the next one lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageSource {
    /// Claude Code's on-disk JSONL transcripts ([`crate::transcript_tokens`]).
    /// The default for every runtime not explicitly mapped below, including an
    /// absent runtime.
    ClaudeTranscripts,
    /// OpenCode's own SQLite session store ([`crate::opencode_usage`]).
    OpenCodeSessionDb,
    /// Kimi Code CLI's own `session_index.jsonl` + per-agent `wire.jsonl`
    /// event logs ([`crate::kimi_usage`]).
    KimiSessionStore,
    /// Codex's own rollout JSONL session store ([`crate::codex_usage`]).
    CodexSessionRollouts,
    /// Pi's `--mode json` event stream as captured in the launch's own log
    /// ([`crate::pi_usage`]) — not Pi's session store; see that module's doc.
    PiLaunchStream,
    /// Antigravity's `--output-format stream-json` events and own log lines as
    /// captured in the launch's own log ([`crate::agy_usage`]) — never the
    /// CLI's per-launch state tree. A native store so an `agy` run is never
    /// read through Claude's transcripts; its reader names why it found
    /// nothing until a capture records the counter shape (#16152).
    AgyLaunchStream,
}

impl UsageSource {
    /// Select the source for a launch's `runtime`, as read off its
    /// `# LOOM_LAUNCH` record (or, for a legacy adapter with a store of its
    /// own, off [`usage_runtime_fallback`]).
    ///
    /// `None` (a Claude or legacy-adapter spawn, which writes no launch
    /// record) and any unrecognised runtime both select
    /// [`Self::ClaudeTranscripts`] — the pre-#8507 behavior, unchanged.
    #[must_use]
    pub fn for_runtime(runtime: Option<&str>) -> Self {
        match runtime.map(str::trim) {
            Some(OPENCODE_RUNTIME) => Self::OpenCodeSessionDb,
            Some(KIMI_RUNTIME) => Self::KimiSessionStore,
            Some(CODEX_RUNTIME) => Self::CodexSessionRollouts,
            Some(PI_RUNTIME) => Self::PiLaunchStream,
            Some(AGY_RUNTIME) => Self::AgyLaunchStream,
            _ => Self::ClaudeTranscripts,
        }
    }

    /// Stable identifier for logs and tests.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeTranscripts => "claude-transcripts",
            Self::OpenCodeSessionDb => "opencode-session-db",
            Self::KimiSessionStore => "kimi-session-store",
            Self::CodexSessionRollouts => "codex-session-rollouts",
            Self::PiLaunchStream => "pi-launch-stream",
            Self::AgyLaunchStream => "agy-launch-stream",
        }
    }

    /// Whether this source is a native harness's own session store rather than
    /// Claude Code's JSONL transcripts.
    ///
    /// Callers that derive *more* than tokens from a Claude transcript (the
    /// role-tick scanner's forge-mutating `actions`, for instance) need this
    /// to decide that the extra signal is **unmeasured**, not an observed
    /// zero. Expressed as a predicate on the enum rather than as an equality
    /// test against one variant so that adding the next native store does not
    /// silently route it back onto the Claude reader — the exact bug a
    /// `== OpenCodeSessionDb` test would have introduced for Kimi (#8564).
    #[must_use]
    pub fn is_native_store(self) -> bool {
        !matches!(self, Self::ClaudeTranscripts)
    }
}

/// The runtime to read usage against, for a launch whose log wrote no
/// `# LOOM_LAUNCH` record (Issue #8594).
///
/// # The gap this closes
///
/// Only a **native harness** (`pi`, `opencode`, `kimi`) writes a
/// `# LOOM_LAUNCH` record. A legacy-adapter launch — `spawn-codex.sh`,
/// `spawn-claude.sh` — writes none, so the `runtime` every caller passes into
/// [`sweep_tokens_by_model`] is `None` for it. For Claude that is exactly
/// right (`None` already selects the Claude transcripts). For Codex it meant
/// the reader could never be reached at all: a `LOOM_RUNTIME=codex` sweep
/// published no `tokens_by_model` even with its own rollout store sitting on
/// disk, which is the second half of what #8594 reported.
///
/// # Why this cannot perturb Claude or OpenCode
///
/// Two independent guards, both asserted in this module's tests:
///
/// 1. `labelled.is_some()` short-circuits. An OpenCode/Pi launch always has a
///    launch record, so the marker is never even consulted for it.
/// 2. A marker value is returned **only** when it selects a source other than
///    [`UsageSource::ClaudeTranscripts`]. A Claude launch's marker says
///    `claude`, which maps to the Claude transcripts — the reader it was
///    already using — so this returns `None` and the caller's behavior, and
///    its payload, are byte-identical to pre-#8594.
///
/// This resolves the **usage source only**, never the published
/// `runtime`/`provider`/`profile` labels: #8507's omission contract is that a
/// launch which wrote no record publishes no label rather than a partly
/// fabricated one, and this marker carries no provider or profile to publish.
#[must_use]
pub fn usage_runtime_fallback(labelled: Option<&str>, log_contents: &str) -> Option<String> {
    if let Some(labelled) = labelled.map(str::trim).filter(|r| !r.is_empty()) {
        return Some(labelled.to_string());
    }
    resolved_usage_runtime(None, crate::launch_record::last_resolved_runtime(log_contents))
}

/// [`usage_runtime_fallback`]'s two guards over a runtime id the caller has
/// already read off its launch's own output region (Issue #16307).
///
/// A role tick never opens its per-role log for this: that log is append-only
/// across every invocation of the role, so its last marker can be an earlier
/// tick's. The runner instead reads back the bytes this invocation appended
/// after its own header (`role_tick_telemetry::LaunchOutput`), and the marker
/// is taken from there — so a Claude tick that follows an OpenCode one reads
/// `runtime=claude`, its own, and resolves to `None` exactly as before, while
/// the earlier tick's `opencode` is never inherited. Guard 2 is unchanged: a
/// value that selects no store but the Claude transcripts yields `None`.
#[must_use]
pub fn resolved_usage_runtime(labelled: Option<&str>, resolved: Option<String>) -> Option<String> {
    if let Some(labelled) = labelled.map(str::trim).filter(|r| !r.is_empty()) {
        return Some(labelled.to_string());
    }
    let resolved = resolved?;
    (UsageSource::for_runtime(Some(&resolved)) != UsageSource::ClaudeTranscripts)
        .then_some(resolved)
}

/// [`usage_runtime_fallback`] for a **sweep**, reading the marker out of the
/// sweep's own per-issue log (`crate::launch_record::sweep_log_path`).
///
/// `labelled` is what the caller already resolved from the launch record, so a
/// native-harness sweep costs no extra read at all (guard 1 short-circuits
/// before the log is opened).
#[must_use]
pub fn sweep_usage_runtime(
    labelled: Option<&str>,
    workspace_root: &Path,
    issue: u32,
) -> Option<String> {
    if let Some(labelled) = labelled.map(str::trim).filter(|r| !r.is_empty()) {
        return Some(labelled.to_string());
    }
    let contents =
        std::fs::read_to_string(crate::launch_record::sweep_log_path(workspace_root, issue))
            .ok()?;
    usage_runtime_fallback(None, &contents)
}

/// [`sweep_usage_runtime`] for a sweep whose **registry entry names its own
/// log** (Issue #14166).
///
/// A step-dispatched run (`SweepKind::Step`) logs to
/// `step-<role>-<item>.log` (`SweepRegistry::compute_step_log_path`), never to
/// the per-issue `sweep-issue-<issue>.log` that [`sweep_usage_runtime`] reads,
/// so on that path the `# LOOM_RUNTIME_RESOLVED` marker was never found, the
/// runtime resolved to `None`, and a Codex/OpenCode run was read through the
/// Claude transcripts reader (no usage span at all). `dispatch_log` — the
/// entry's own `log_path` — is consulted first; the per-issue log stays as the
/// fallback, so a legacy whole-issue sweep resolves exactly as before. The
/// same marker contract applies (Claude yields `None`), and only the log read
/// differs, so this adds no new resolver — it points the existing one at the
/// right file.
#[must_use]
pub fn sweep_usage_runtime_from_log(
    labelled: Option<&str>,
    dispatch_log: Option<&Path>,
    workspace_root: &Path,
    issue: u32,
) -> Option<String> {
    if let Some(labelled) = labelled.map(str::trim).filter(|r| !r.is_empty()) {
        return Some(labelled.to_string());
    }
    let per_issue = crate::launch_record::sweep_log_path(workspace_root, issue);
    dispatch_log
        .filter(|log| *log != per_issue.as_path())
        .and_then(|log| role_tick_usage_runtime(None, log))
        .or_else(|| sweep_usage_runtime(None, workspace_root, issue))
}

/// [`usage_runtime_fallback`] against one log file's whole contents — the
/// marker read for a dispatch log a caller names by path (Issue #14166).
///
/// Not a role tick's path (Issue #16307): a tick's marker is read off its own
/// invocation's output via [`resolved_usage_runtime`], never off the whole
/// per-role log, whose last marker can be an earlier invocation's.
#[must_use]
pub fn role_tick_usage_runtime(labelled: Option<&str>, log_path: &Path) -> Option<String> {
    if let Some(labelled) = labelled.map(str::trim).filter(|r| !r.is_empty()) {
        return Some(labelled.to_string());
    }
    let contents = std::fs::read_to_string(log_path).ok()?;
    usage_runtime_fallback(None, &contents)
}

/// The working directories a **sweep's** OpenCode sessions can legitimately
/// have been opened in: the workspace root itself (the Curator/Judge/Champion
/// phases and the orchestrator run there) plus this issue's own worktree (where
/// the Builder and Doctor phases run).
///
/// A *sibling* issue's worktree is deliberately excluded, so two concurrent
/// sweeps in one workspace never fold each other's tokens in — the window
/// filter alone could not separate them, because concurrent sweeps overlap in
/// time by construction.
#[must_use]
pub fn sweep_directories(workspace_root: &Path, issue: u32) -> Vec<PathBuf> {
    vec![
        workspace_root.to_path_buf(),
        crate::worktree_root::worktree_root(workspace_root).join(format!("issue-{issue}")),
    ]
}

/// The working directories a **role tick's** directory-keyed sessions can have
/// been opened in: the workspace root alone. A scheduled role tick runs in the
/// main checkout and never gets a worktree of its own.
///
/// The directory + window key is per-launch only where the store is: it cannot
/// tell two sessions the same root opened in the same window apart, so an
/// OpenCode tick is never read through it (Issue #16307 — the store is
/// host-wide, and a concurrent session's model would land on the tick's usage
/// span). Codex and Kimi ticks still are, and a PR-keyed step reuses this set
/// ([`step_tokens_by_model`]).
#[must_use]
pub fn role_tick_directories(root: &Path) -> Vec<PathBuf> {
    vec![root.to_path_buf()]
}

/// The exact native session ids one launch's own log names (#14048) — the
/// strictly-more-precise attribution key for the stores that can hold it:
/// OpenCode's event stream carries `sessionID` on every event, and Codex
/// prints a `session id: <uuid>` banner. A step's log holds that stream, so
/// [`crate::role_tick_telemetry::emit_for_step`] parses this out of the
/// step's own dispatch region and keys the token stores by id instead of the
/// directory+window pair, which cannot separate two concurrent same-role
/// steps in one workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeSessionIds {
    /// OpenCode `sessionID` values (`ses_…`), sorted and deduped.
    pub opencode: Vec<String>,
    /// Codex `session id:` banner uuids, sorted and deduped.
    pub codex: Vec<String>,
}

impl NativeSessionIds {
    /// Whether the region named no native session id at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.opencode.is_empty() && self.codex.is_empty()
    }
}

/// Parse the native session ids a log region names (#14048). Pure: every
/// unrecognized line is skipped, never guessed at. A JSON line contributes
/// its `sessionID` when it carries a non-empty string one (OpenCode's
/// `--format json` event stream); a line that IS Codex's `session id: <token>`
/// banner ([`codex_session_banner`]) contributes the token — the same
/// line-anchored, ≥8 hex/dash shape `spawn-codex.sh`'s own transcript join
/// greps for.
#[must_use]
pub fn native_session_ids(log_region: &str) -> NativeSessionIds {
    let mut ids = NativeSessionIds::default();
    for line in log_region.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(event) = serde_json::from_str::<serde_json::Value>(line) {
            if let Some(id) = event
                .get("sessionID")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
            {
                ids.opencode.push(id.to_string());
                continue;
            }
        }
        if let Some(token) = codex_session_banner(line) {
            ids.codex.push(token);
        }
    }
    for list in [&mut ids.opencode, &mut ids.codex] {
        list.sort_unstable();
        list.dedup();
    }
    ids
}

/// What a launch's own output says about whether a model session started
/// (#16148).
///
/// The two reasons a native-store close gives for finding nothing looked
/// alike: `no_session_id` covered both a run that never started a model
/// session and one whose session ran but left no id to read by. The launch's
/// own output tells them apart when it can be read:
///
/// - [`Named`](Self::Named): it names a native session id, so the by-id read
///   gives exact evidence (`session_not_found`, `no_usage_tokens`, …);
/// - [`StreamWithoutSession`](Self::StreamWithoutSession): it was read, the
///   harness's event stream was legible, and no event named a session — the
///   harness ran and started no model session;
/// - [`Unknown`](Self::Unknown): no output, or none the classifier could
///   read. A gap in Loom's own observation, never evidence about the launch —
///   the same discipline `worker_spawn::launch_outcome` keeps for a toolless
///   verdict, and for the same reason: a stream format this code cannot parse
///   must degrade to "no opinion", not to "no session".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SessionEvidence {
    /// The output names at least one native session id.
    Named,
    /// The output was read, its event stream was legible, and no event named
    /// a session: no model session started.
    StreamWithoutSession,
    /// No output, or none legible: no opinion.
    #[default]
    Unknown,
}

impl SessionEvidence {
    /// The evidence of one launch's own output (`None`: none was captured).
    #[must_use]
    pub fn of(output: Option<&str>) -> Self {
        let Some(output) = output else {
            return Self::Unknown;
        };
        let ids = native_session_ids(output);
        if !ids.is_empty() {
            return Self::Named;
        }
        if crate::worker_spawn::launch_outcome::classify_native_stream(output).events > 0 {
            Self::StreamWithoutSession
        } else {
            Self::Unknown
        }
    }
}

/// The first Codex banner from the bytes this role invocation appended (#14664).
/// Pre-launch notes have no invocation header and contribute no session id.
pub(crate) fn role_tick_codex_session_id(output: &str) -> Option<String> {
    invocation_region(output).find_map(codex_session_banner)
}

/// The lines of one role invocation's own output: after the runner's first
/// header, up to the next one — a later quoted header and its body cannot
/// displace the launch's own lines. Empty when the output opens no header
/// (pre-launch notes only).
pub(crate) fn invocation_region(output: &str) -> impl Iterator<Item = &str> {
    const HEADER: &str = "==== loom-daemon role_runner:";
    output
        .lines()
        .skip_while(|line| !line.starts_with(HEADER))
        .skip(1)
        .take_while(|line| !line.contains(HEADER))
}

/// The token of a Codex `session id: <token>` banner **line** (#15023): the
/// line, after leading whitespace, must *start* with the prefix. A banner
/// quoted mid-line — an agent's text, a runner's echo, an event string — is
/// data about a launch, not evidence of one. The one anchoring rule every
/// Codex banner reader shares ([`native_session_ids`],
/// [`role_tick_codex_session_id`], and the roll-pause capture).
/// `spawn-codex.sh`'s transcript join greps for the same
/// `^[[:space:]]*session id:` line.
pub(crate) fn codex_session_banner(line: &str) -> Option<String> {
    line.trim_start()
        .strip_prefix("session id:")
        .and_then(codex_session_token)
}

/// The uuid-shaped token of a Codex `session id:` banner: the run of
/// hex/dash characters after the prefix, when it is at least 8 characters —
/// the same shape `spawn-codex.sh`'s own transcript join greps for. Reached
/// through [`codex_session_banner`], so every Codex banner reader shares it
/// and the vocabulary cannot drift between them.
pub(crate) fn codex_session_token(after_prefix: &str) -> Option<String> {
    let token: String = after_prefix
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_hexdigit() || *c == '-')
        .collect();
    (token.len() >= 8).then_some(token)
}

/// Per-`(model, speed, service_tier)` token totals for one sweep, read from
/// whichever store `runtime` selects.
///
/// `runtime` is the launch's own `# LOOM_LAUNCH` `runtime` value (see the
/// module doc), or — for a legacy adapter that writes no record but keeps a
/// usage store anyway — whatever [`sweep_usage_runtime`] resolved; `window` is
/// the sweep's wall-clock span. `None` — never `Some(vec![])` — when the
/// selected source found nothing attributable.
///
/// Pi reads the sweep's own per-issue log ([`crate::launch_record::sweep_log_path`]),
/// where its `--mode json` stream is captured; `window` then selects this
/// dispatch's messages out of every earlier one appended to the same file.
#[must_use]
pub fn sweep_tokens_by_model(
    runtime: Option<&str>,
    workspace_root: &Path,
    issue: u32,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> Option<Vec<ModelUsageTotals>> {
    match UsageSource::for_runtime(runtime) {
        UsageSource::OpenCodeSessionDb => crate::opencode_usage::tokens_by_model(
            &sweep_directories(workspace_root, issue),
            window,
            None,
        ),
        UsageSource::KimiSessionStore => crate::kimi_usage::tokens_by_model(
            &sweep_directories(workspace_root, issue),
            // No consumer captures a launch's Kimi session id yet (it rides on
            // the `session.resume_hint` stdout line — see
            // `crate::kimi_usage`'s module doc), so attribution uses the same
            // directory+window key every other reader behind this seam uses.
            None,
            window,
            None,
        ),
        UsageSource::CodexSessionRollouts => crate::codex_usage::tokens_by_model(
            &crate::codex_usage::SessionFilter::directories(&sweep_directories(
                workspace_root,
                issue,
            )),
            window,
            None,
        ),
        UsageSource::PiLaunchStream => crate::pi_usage::tokens_by_model(
            &crate::launch_record::sweep_log_path(workspace_root, issue),
            window,
        ),
        // No window: the stream's events carry no timestamp to select a
        // dispatch's records by, and a sweep log is one sweep — every launch
        // in it is summed (#16152).
        UsageSource::AgyLaunchStream => {
            crate::agy_usage::close(&crate::launch_record::sweep_log_path(workspace_root, issue))
                .ok()
        }
        UsageSource::ClaudeTranscripts => {
            let projects_dir = crate::transcript_tokens::claude_projects_dir()?;
            crate::transcript_tokens::sum_sweep_tokens_by_model(
                &projects_dir,
                workspace_root,
                issue,
                window,
            )
        }
    }
}

/// Per-`(model, speed, service_tier)` token totals for one sweep, split across
/// `slices` — the per-phase-attempt attribution `sweep.outcome`'s
/// `phase_durations` carries (Issue #9443).
///
/// Returns one entry per slice, in the same order; `None` where nothing
/// attributable fell in that slice (absent, never a fabricated zero). `window`
/// is the whole sweep's span, as for [`sweep_tokens_by_model`].
///
/// Two arms, because the stores differ in what a window *means*:
///
/// - **Claude transcripts** — `window` there is a file-mtime prefilter, so a
///   per-slice call would attribute a whole session file to one phase. The
///   dedicated per-record reader
///   ([`crate::transcript_tokens::sum_sweep_tokens_by_window`]) partitions by
///   each record's own `timestamp` in one pass instead.
/// - **Every native store** (OpenCode, Kimi, Codex, Pi) — those readers already
///   filter per record/session timestamp, so one call per slice needs no second
///   reader. Records those readers drop as unattributable are simply absent
///   from every slice and land in the caller's `tokens_unattributed`, same as
///   for Claude. Note those stores key on a **session**'s instant rather than
///   each message's, so a session spanning a phase boundary is attributed whole
///   to the phase it started in — coarser than the Claude arm, but still a
///   partition, which is what the reconciliation invariant needs.
///
/// # Half-open slices
///
/// The native readers' own windows are **inclusive** on both ends, while the
/// sampler produces *contiguous* slices — each phase ends exactly where the
/// next begins. Passing them through unchanged would count a record landing on
/// a shared boundary instant in **both** adjacent phases, so Σ phases could
/// exceed the sweep total and `tokens_unattributed` (a saturating remainder)
/// would silently read `0` on a broken partition. Every slice but the last is
/// therefore shortened by one nanosecond, which is exactly half-open for any
/// store whose timestamps are coarser than 1 ns — all of them are (Codex and
/// OpenCode are second/millisecond). The final slice stays closed, so a record
/// at the very last phase boundary is attributed rather than dropped into the
/// remainder — the same rule [`crate::transcript_tokens::sum_sweep_tokens_by_window`]
/// applies on the Claude arm.
#[must_use]
pub fn sweep_tokens_by_window(
    runtime: Option<&str>,
    workspace_root: &Path,
    issue: u32,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    slices: &[(DateTime<Utc>, DateTime<Utc>)],
) -> Vec<Option<Vec<ModelUsageTotals>>> {
    if slices.is_empty() {
        return Vec::new();
    }
    if UsageSource::for_runtime(runtime) == UsageSource::ClaudeTranscripts {
        let Some(projects_dir) = crate::transcript_tokens::claude_projects_dir() else {
            return vec![None; slices.len()];
        };
        return crate::transcript_tokens::sum_sweep_tokens_by_window(
            &projects_dir,
            workspace_root,
            issue,
            window,
            slices,
        );
    }
    let last = slices.len() - 1;
    slices
        .iter()
        .enumerate()
        .map(|(index, (start, end))| {
            let end = if index == last {
                *end
            } else {
                // `checked_sub` rather than `-`: a slice already at the minimum
                // representable instant is degenerate, and clamping to it keeps
                // the window non-inverted instead of panicking.
                end.checked_sub_signed(chrono::Duration::nanoseconds(1))
                    .unwrap_or(*end)
            };
            sweep_tokens_by_model(runtime, workspace_root, issue, Some((*start, end.max(*start))))
        })
        .collect()
}

/// Per-`(model, speed, service_tier)` token totals for one **role tick**, read
/// from whichever store `runtime` selects.
///
/// The role-tick counterpart of [`sweep_tokens_by_model`], and the reason it
/// exists separately: a tick runs in the main checkout with no worktree of its
/// own ([`role_tick_directories`]), and the Claude arm of the decision is not
/// reachable from here at all — a Claude tick's tokens come from a transcript
/// SCAN that also derives forge-mutating `actions`, which the caller keeps.
/// So this returns `None` for [`UsageSource::ClaudeTranscripts`] and the
/// caller uses [`UsageSource::is_native_store`] to pick between the two paths.
///
/// `log_path` is the launch's own log — a role tick's per-role log
/// (`role_runner::role_log_path`), a step's per-item log (#14048): the one
/// store keyed by where the output was captured rather than by directory is
/// Pi's ([`crate::pi_usage`]), and a step's event stream is captured in the
/// step's own log, not the per-role one.
///
/// `session_ids` (#14048) are the exact native session ids parsed from the
/// launch's own output — a step's dispatch region, or a role tick's
/// invocation-owned banner (#14664). The arms are NOT symmetric:
///
/// - **OpenCode**: the id is the whole key — no directory, no window — because
///   the id cannot name another launch's session. A **tick** that named no id
///   is not read at all (Issue #16307): the session store is host-wide and
///   the directory + window key is not the tick's, so a concurrent OpenCode
///   session at the same workspace root — another role's tick, a sweep phase —
///   would land its model and tokens on this tick's usage span. `None` here
///   lets the close name the miss (`no_session_id`, or `no_model_session` on a
///   legible stream that started none) instead of guessing. A step without
///   ids keeps the directory key ([`step_tokens_by_model`]).
/// - **Codex**: a run with captured ids and a bounded window — a step
///   ([`step_tokens_by_model`], #14540) or a role tick (#14664) — reads by
///   id + window only, since a private-clone seat's rollout reports the
///   container path as `cwd` and never equals a host workspace directory;
///   that directory mismatch is what left Guide and Hermit at 0-of-10 usage
///   on 0.20.0. Without ids (or without a bounded window) the
///   directory + window key applies, ANDing any ids with the workspace
///   directory (`SessionFilter::matches` in `codex_usage`). The window is
///   kept deliberately in every arm: it bounds the rollout scan to the
///   window's date directories and the rollout's `session_meta.timestamp`,
///   where dropping it would read every rollout in the store.
///
/// The Kimi arm has no id source yet (see `crate::kimi_usage`'s module doc)
/// and keeps the directory+window key.
#[must_use]
pub fn role_tick_tokens_by_model(
    runtime: Option<&str>,
    root: &Path,
    log_path: &Path,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    session_ids: &NativeSessionIds,
) -> Option<Vec<ModelUsageTotals>> {
    // #14664: a role tick with captured Codex ids and a bounded window reads
    // by id + window, exactly as a step does after #14540 — its rollout's
    // `cwd` is the container path in a private-clone seat, so the directory
    // clause would reject the tick's own id-named rollout. No directory retry
    // on an id miss: it could fold a sibling's spend in.
    if UsageSource::for_runtime(runtime) == UsageSource::CodexSessionRollouts
        && !session_ids.codex.is_empty()
    {
        let window = window?;
        return crate::codex_usage::tokens_by_model(
            &crate::codex_usage::SessionFilter {
                directories: Vec::new(),
                ids: session_ids.codex.clone(),
            },
            Some(window),
            None,
        );
    }
    // #16307: no directory + window read for an OpenCode tick without its own
    // id — unknown, never a neighbour's session.
    if UsageSource::for_runtime(runtime) == UsageSource::OpenCodeSessionDb
        && session_ids.opencode.is_empty()
    {
        return None;
    }
    // #16152: a per-role log is append-only across every tick, and an `agy`
    // stream carries no timestamp to window by — so the tick reads its own
    // invocation of the log, the last one, and never an earlier tick's usage
    // too.
    if UsageSource::for_runtime(runtime) == UsageSource::AgyLaunchStream {
        return crate::agy_usage::close_last_invocation(log_path).ok();
    }
    native_tokens_by_model(runtime, &role_tick_directories(root), log_path, window, session_ids)
}

/// [`role_tick_tokens_by_model`] for a **step-dispatched** run (#14406).
///
/// A step is a role session keyed by one work item, so an issue-keyed step
/// (Curator, Builder, `champion_promote`) is read over the same directories a
/// sweep on that issue is — the workspace root plus the issue's worktree
/// ([`sweep_directories`]), where its Builder runs. A PR-keyed step
/// (Judge, Doctor, `champion_merge`) carries a PR number that cannot name an
/// issue worktree here, so it is read over the workspace root alone, as a
/// role tick is. `log_path` is the step's own `step-<role>-<item>.log`.
///
/// The directory + window key cannot tell two steps that ran in the same
/// directory at the same time apart; only the Claude arm (which matches on
/// the transcript's own command) and Pi (which reads the step's own log) are
/// exact per step. `None` for [`UsageSource::ClaudeTranscripts`], like the
/// tick reader.
///
/// **Codex is the exception (#14540).** A step that captured exact Codex
/// session ids from its own dispatch region AND has a bounded window reads
/// Codex by those ids alone, with no directory constraint: a step in a
/// private-clone seat runs inside the session container, so its rollout's
/// `session_meta.cwd` is the container path (`/workspace/work/…`) and never
/// equals the host workspace root. The id names this step's own session, and
/// the window still bounds the date-directory scan and the rollout's
/// `session_meta.timestamp`. An exact-id miss stays unknown: attribution is
/// NOT retried by directory, which could fold a sibling's spend in.
#[must_use]
pub fn step_tokens_by_model(
    runtime: Option<&str>,
    root: &Path,
    item: (u32, bool),
    log_path: &Path,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    session_ids: &NativeSessionIds,
) -> Option<Vec<ModelUsageTotals>> {
    if UsageSource::for_runtime(runtime) == UsageSource::CodexSessionRollouts
        && !session_ids.codex.is_empty()
        && window.is_some()
    {
        return crate::codex_usage::tokens_by_model(
            &crate::codex_usage::SessionFilter {
                directories: Vec::new(),
                ids: session_ids.codex.clone(),
            },
            window,
            None,
        );
    }
    let (number, acts_on_pr) = item;
    let directories = if acts_on_pr {
        role_tick_directories(root)
    } else {
        sweep_directories(root, number)
    };
    native_tokens_by_model(runtime, &directories, log_path, window, session_ids)
}

/// Resolve native usage for one close with its missing reason. OpenCode's and
/// Codex's (#14664) keyed lookups return rows and absence evidence from the
/// same read.
///
/// `evidence` is what the run's own output says about a session
/// ([`SessionEvidence`], #16148): when no id was captured and the directory +
/// window read found nothing, a legible stream that named no session is
/// `NoModelSession`, and anything else stays `NoSessionId`. For an OpenCode
/// **tick** with no id there is no directory + window read at all (Issue
/// #16307, see [`role_tick_tokens_by_model`]) — the same two reasons name that
/// miss, so a concurrent session at the same root is never folded in.
pub(crate) fn native_close_usage(
    runtime: Option<&str>,
    root: &Path,
    step_item: Option<(u32, bool)>,
    log_path: &Path,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    session_ids: &NativeSessionIds,
    evidence: SessionEvidence,
) -> Result<Vec<ModelUsageTotals>, crate::observability::runtime_usage::missing::UsageMissing> {
    use crate::observability::runtime_usage::missing::UsageMissing;
    use crate::opencode_usage::IdLookup;
    let opencode = UsageSource::for_runtime(runtime) == UsageSource::OpenCodeSessionDb;
    if opencode && !session_ids.opencode.is_empty() {
        return match crate::opencode_usage::lookup_ids(&session_ids.opencode, None) {
            IdLookup::Found(rows) => Ok(rows),
            IdLookup::NoStore => Err(UsageMissing::StoreUnreadable),
            IdLookup::NotFound => Err(UsageMissing::SessionNotFound),
            IdLookup::NoUsage => Err(UsageMissing::NoUsageTokens),
            IdLookup::Unattributable => Err(UsageMissing::NoAttributableUsage),
        };
    }
    // #14664: Codex ids get the same evidence the OpenCode arm returns — no
    // store, an id no rollout holds, or a rollout with no tokens — instead of
    // one undifferentiated `no_attributable_usage` for every miss. The key is
    // id + window (no directory retry; see `codex_usage::lookup_ids`).
    let codex = UsageSource::for_runtime(runtime) == UsageSource::CodexSessionRollouts;
    if codex && !session_ids.codex.is_empty() {
        let window = window.ok_or(UsageMissing::NoWindow)?;
        return match crate::codex_usage::lookup_ids(&session_ids.codex, window, None) {
            crate::codex_usage::IdLookup::Found(rows) => Ok(rows),
            crate::codex_usage::IdLookup::NoStore => Err(UsageMissing::StoreUnreadable),
            crate::codex_usage::IdLookup::NotFound => Err(UsageMissing::SessionNotFound),
            crate::codex_usage::IdLookup::NoUsage => Err(UsageMissing::NoUsageTokens),
        };
    }
    // #16152: an `agy` close reads its own log and names the miss itself —
    // a refused or unreadable log is `StoreUnreadable`, a read one that
    // decoded no counter is `NoAttributableUsage` — so the run is never
    // silent and never reads as a measured zero. A role tick (`step_item` is
    // `None`) reads only its own invocation of the append-only per-role log,
    // the last one; a step reads its own log whole.
    if UsageSource::for_runtime(runtime) == UsageSource::AgyLaunchStream {
        return if step_item.is_none() {
            crate::agy_usage::close_last_invocation(log_path)
        } else {
            crate::agy_usage::close(log_path)
        };
    }
    let rows = match step_item {
        Some(item) => step_tokens_by_model(runtime, root, item, log_path, window, session_ids),
        None => role_tick_tokens_by_model(runtime, root, log_path, window, session_ids),
    };
    rows.ok_or(if opencode || codex {
        // #16148: a run whose own legible stream named no session started
        // none; only a run Loom could not read keeps the unknown.
        if evidence == SessionEvidence::StreamWithoutSession {
            UsageMissing::NoModelSession
        } else {
            UsageMissing::NoSessionId
        }
    } else {
        UsageMissing::NoAttributableUsage
    })
}

fn native_tokens_by_model(
    runtime: Option<&str>,
    directories: &[PathBuf],
    log_path: &Path,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    session_ids: &NativeSessionIds,
) -> Option<Vec<ModelUsageTotals>> {
    match UsageSource::for_runtime(runtime) {
        UsageSource::OpenCodeSessionDb => {
            if session_ids.opencode.is_empty() {
                crate::opencode_usage::tokens_by_model(directories, window, None)
            } else {
                crate::opencode_usage::tokens_by_model_for_ids(&session_ids.opencode, None)
            }
        }
        UsageSource::KimiSessionStore => {
            crate::kimi_usage::tokens_by_model(directories, None, window, None)
        }
        UsageSource::CodexSessionRollouts => crate::codex_usage::tokens_by_model(
            &crate::codex_usage::SessionFilter {
                directories: directories.to_vec(),
                ids: session_ids.codex.clone(),
            },
            window,
            None,
        ),
        UsageSource::PiLaunchStream => crate::pi_usage::tokens_by_model(log_path, window),
        UsageSource::AgyLaunchStream => crate::agy_usage::close(log_path).ok(),
        UsageSource::ClaudeTranscripts => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// #14566: a step whose OpenCode read found nothing is told apart by why:
    /// no session id in its log, no store, an id no store holds, or an id whose
    /// session recorded no tokens. Another native runtime can only say nothing
    /// was attributable.
    #[test]
    #[serial_test::serial(opencode_db_env)]
    fn a_native_read_that_found_nothing_says_why() {
        use crate::observability::runtime_usage::missing::UsageMissing as M;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("opencode.db");
        let ids = |id: &str| NativeSessionIds {
            opencode: vec![id.to_string()],
            codex: Vec::new(),
        };
        // Crate-wide `LOOM_OPENCODE_DB` lock (#15204), held for the whole pin.
        let _db = crate::tokens_pool::opencode_db_env::OpencodeDbEnv::set(&db);
        let close = |runtime, ids: &NativeSessionIds| {
            native_close_usage(
                Some(runtime),
                tmp.path(),
                Some((42, false)),
                &db,
                None,
                ids,
                SessionEvidence::Unknown,
            )
        };

        // No session id in the log: nothing to look up, whatever the store holds.
        assert_eq!(close("opencode", &NativeSessionIds::default()), Err(M::NoSessionId));
        // #16148: the same miss on a run whose own legible stream named no
        // session is "no model session started", not an unknown.
        assert_eq!(
            native_close_usage(
                Some("opencode"),
                tmp.path(),
                Some((42, false)),
                &db,
                None,
                &NativeSessionIds::default(),
                SessionEvidence::StreamWithoutSession,
            ),
            Err(M::NoModelSession)
        );

        // The override names a store that does not exist: nothing is readable.
        assert_eq!(close("opencode", &ids("ses_a")), Err(M::StoreUnreadable));

        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY, model TEXT, tokens_input INTEGER, \
             tokens_output INTEGER, tokens_reasoning INTEGER, tokens_cache_read INTEGER, \
             tokens_cache_write INTEGER, directory TEXT NOT NULL, time_created INTEGER NOT NULL);
             INSERT INTO session VALUES ('ses_zero', '{\"id\":\"m\",\"providerID\":\"p\"}', \
             0, 0, 0, 0, 0, '/repo', 1);",
        )
        .unwrap();
        drop(conn);
        assert_eq!(close("opencode", &ids("ses_absent")), Err(M::SessionNotFound));
        assert_eq!(close("opencode", &ids("ses_zero")), Err(M::NoUsageTokens));
        // A later close sees the committed tokens through the same lookup
        // that classifies absence. It hands those rows back to the emitter.
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("UPDATE session SET tokens_input = 10 WHERE id = 'ses_zero'", [])
            .unwrap();
        let rows = close("opencode", &ids("ses_zero")).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].input, 10);
    }

    /// Issue #16307: an OpenCode **tick** that named no session id is never
    /// read through the directory + window key, however well a session at the
    /// workspace root matches — the store is host-wide and the key is not the
    /// tick's, so that session is as likely a neighbour's. The close names the
    /// miss instead; a step without ids keeps the directory key (#14048).
    #[test]
    #[serial_test::serial(opencode_db_env)]
    fn an_opencode_tick_without_ids_never_reads_the_directory_window_key() {
        use crate::observability::runtime_usage::missing::UsageMissing as M;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let db = tmp.path().join("opencode.db");
        let now = Utc::now();
        let window = Some((now - chrono::Duration::seconds(30), now));
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE session (
                     id TEXT, model TEXT, tokens_input INTEGER, tokens_output INTEGER,
                     tokens_reasoning INTEGER, tokens_cache_read INTEGER,
                     tokens_cache_write INTEGER, directory TEXT, time_created INTEGER
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session VALUES ('ses_neighbour', ?1, 500, 40, 0, 10, 2, ?2, ?3)",
                rusqlite::params![
                    serde_json::json!({"id": "glm-5.4", "providerID": "zai"}).to_string(),
                    root.to_string_lossy().into_owned(),
                    now.timestamp_millis(),
                ],
            )
            .unwrap();
        }
        let _db = crate::tokens_pool::opencode_db_env::OpencodeDbEnv::set(&db);
        let log = tmp.path().join("role-champion.log");
        let none = NativeSessionIds::default();

        // The key the tick must not use does find the neighbour: this is the
        // row that used to land on a Claude Champion tick's usage span.
        assert_eq!(
            crate::opencode_usage::tokens_by_model(&role_tick_directories(&root), window, None)
                .map(|rows| rows.len()),
            Some(1)
        );
        // The tick reader: unknown, never the neighbour's row.
        assert_eq!(role_tick_tokens_by_model(Some("opencode"), &root, &log, window, &none), None);
        assert_eq!(
            native_close_usage(
                Some("opencode"),
                &root,
                None,
                &log,
                window,
                &none,
                SessionEvidence::Unknown,
            ),
            Err(M::NoSessionId)
        );
        assert_eq!(
            native_close_usage(
                Some("opencode"),
                &root,
                None,
                &log,
                window,
                &none,
                SessionEvidence::StreamWithoutSession,
            ),
            Err(M::NoModelSession)
        );
        // A step without ids is unchanged: the directory + window key applies.
        let rows = step_tokens_by_model(Some("opencode"), &root, (42, true), &log, window, &none)
            .expect("a step still reads by directory + window");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].model, "glm-5.4");
    }

    /// Issue #16307: the marker guards over a runtime the caller already read
    /// off its launch's own region — the same two `usage_runtime_fallback`
    /// applies, with no log to open.
    #[test]
    fn resolved_usage_runtime_applies_both_guards_without_a_log() {
        // Guard 1: a labelled runtime wins, trimmed, whatever the marker says.
        assert_eq!(resolved_usage_runtime(Some("pi"), Some("codex".into())).as_deref(), Some("pi"));
        assert_eq!(
            resolved_usage_runtime(Some("  "), Some("codex".into())).as_deref(),
            Some("codex"),
            "a blank label is no label"
        );
        // Guard 2: only a runtime that selects another store is returned.
        assert_eq!(resolved_usage_runtime(None, Some("codex".into())).as_deref(), Some("codex"));
        assert_eq!(resolved_usage_runtime(None, Some("claude".into())), None);
        assert_eq!(resolved_usage_runtime(None, None), None);
        // The two entry points agree on the same marker.
        assert_eq!(
            resolved_usage_runtime(
                None,
                crate::launch_record::last_resolved_runtime(&resolved_log("codex"))
            ),
            usage_runtime_fallback(None, &resolved_log("codex"))
        );
    }

    /// #16152: an `agy` close is never silent. A step whose own log is
    /// missing, refused or unreadable says `store_unreadable`; one whose log
    /// was read but decoded no counter — a log with no `result` event in it —
    /// says `no_attributable_usage`. Neither is a measured zero.
    #[test]
    fn an_agy_close_says_why_it_found_nothing() {
        use crate::observability::runtime_usage::missing::UsageMissing as M;
        let tmp = tempfile::tempdir().unwrap();
        let logs = tmp.path().join(".loom").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let ids = NativeSessionIds::default();
        let step = logs.join("step-builder-16152.log");
        let step_item = Some((16152, false));
        let window = Some((at("2026-11-27T00:00:00Z"), at("2026-11-27T01:00:00Z")));

        // Nothing on disk yet.
        assert_eq!(
            native_close_usage(
                Some("agy"),
                tmp.path(),
                step_item,
                &step,
                window,
                &ids,
                SessionEvidence::Unknown,
            ),
            Err(M::StoreUnreadable)
        );
        // The step's own log, read, with no counter decoded.
        std::fs::write(
            &step,
            "# LOOM_LAUNCH {\"runtime\":\"agy\",\"model\":\"gemini-4-neon\"}\nmodel alias \"gemini-4-neon\" resolved to \"gemini-4-neon-medium\"\n",
        )
        .unwrap();
        assert_eq!(
            native_close_usage(
                Some("agy"),
                tmp.path(),
                step_item,
                &step,
                window,
                &ids,
                SessionEvidence::Unknown,
            ),
            Err(M::NoAttributableUsage)
        );
        assert_eq!(
            step_tokens_by_model(Some("agy"), tmp.path(), (16152, false), &step, window, &ids),
            None
        );
        // A role tick's log: the same answer, through the tick reader.
        let role_log = logs.join("role-curator.log");
        std::fs::write(&role_log, "").unwrap();
        assert_eq!(
            native_close_usage(
                Some("agy"),
                tmp.path(),
                None,
                &role_log,
                window,
                &ids,
                SessionEvidence::Unknown,
            ),
            Err(M::NoAttributableUsage)
        );
        assert_eq!(
            role_tick_tokens_by_model(Some("agy"), tmp.path(), &role_log, window, &ids),
            None
        );
        // A path outside `.loom/logs/` is refused before any open, whatever it holds.
        let outside = tmp.path().join("settings.json");
        std::fs::write(&outside, "model alias \"a\" resolved to \"b\"\n").unwrap();
        assert_eq!(
            native_close_usage(
                Some("agy"),
                tmp.path(),
                None,
                &outside,
                window,
                &ids,
                SessionEvidence::Unknown,
            ),
            Err(M::StoreUnreadable)
        );
        // The sweep-level reader agrees: unknown, never an empty row set.
        assert_eq!(sweep_tokens_by_model(Some("agy"), tmp.path(), 16152, None), None);
        std::fs::write(logs.join("sweep-issue-16152.log"), "{}\n").unwrap();
        assert_eq!(sweep_tokens_by_model(Some("agy"), tmp.path(), 16152, None), None);
        assert_eq!(
            sweep_tokens_by_window(
                Some("agy"),
                tmp.path(),
                16152,
                window,
                &[(at("2026-11-27T00:00:00Z"), at("2026-11-27T00:30:00Z"))]
            ),
            vec![None]
        );
    }

    /// #16152: the recorded `agy` stream, in a log, is a row through every
    /// reader — a step's own log, a sweep's, and a role tick's, which reads
    /// its own invocation of the append-only per-role log and no earlier
    /// tick's.
    #[test]
    fn an_agy_log_holding_the_recorded_stream_is_counted_through_every_reader() {
        const STREAM: &str =
            include_str!("../tests/fixtures/agy/stream-json-1.5.18-6386224290725888.jsonl");
        let row = ModelUsageTotals {
            model: "gemini-4-neon".to_string(),
            speed: "standard".to_string(),
            service_tier: "standard".to_string(),
            input: 11_850,
            cache_read: 7_502,
            cache_write_5m: 0,
            cache_write_1h: 0,
            output: 237,
            ..ModelUsageTotals::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        let logs = tmp.path().join(".loom").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let ids = NativeSessionIds::default();
        let window = Some((at("2026-12-02T02:12:00Z"), at("2026-12-02T02:13:00Z")));
        let launch = format!("# LOOM_LAUNCH {{\"runtime\":\"agy\"}}\n{STREAM}");

        // A step's own log, whole.
        let step = logs.join("step-builder-16152.log");
        std::fs::write(&step, &launch).unwrap();
        assert_eq!(
            native_close_usage(
                Some("agy"),
                tmp.path(),
                Some((16152, false)),
                &step,
                window,
                &ids,
                SessionEvidence::Unknown,
            ),
            Ok(vec![row.clone()])
        );
        assert_eq!(
            step_tokens_by_model(Some("agy"), tmp.path(), (16152, false), &step, window, &ids),
            Some(vec![row.clone()])
        );

        // A sweep's log: every launch in it.
        std::fs::write(logs.join("sweep-issue-16152.log"), &launch).unwrap();
        assert_eq!(
            sweep_tokens_by_model(Some("agy"), tmp.path(), 16152, None),
            Some(vec![row.clone()])
        );

        // A role tick: the per-role log holds an earlier tick's launch too,
        // and only its last invocation — this tick's — is read.
        let role_log = logs.join("role-guide.log");
        std::fs::write(
            &role_log,
            format!(
                "\n==== loom-daemon role_runner: role-guide-1-1 role=guide ====\n{launch}\
                 \n==== loom-daemon role_runner: role-guide-1-2 role=guide ====\n{launch}"
            ),
        )
        .unwrap();
        assert_eq!(
            native_close_usage(
                Some("agy"),
                tmp.path(),
                None,
                &role_log,
                window,
                &ids,
                SessionEvidence::Unknown,
            ),
            Ok(vec![row.clone()])
        );
        assert_eq!(
            role_tick_tokens_by_model(Some("agy"), tmp.path(), &role_log, window, &ids),
            Some(vec![row])
        );
    }

    /// Seed one rollout into a fixture `$CODEX_HOME` — the minimal live-shape
    /// fixture for the dispatch seam (`codex_usage::tests` keeps the full
    /// poisoned-sibling fixture; this only drives the seam).
    fn seed_rollout(home: &Path, date_dir: &str, name: &str, lines: &[String]) {
        use std::io::Write as _;
        let dir = home.join(crate::codex_usage::SESSIONS_DIR).join(date_dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut file = std::fs::File::create(dir.join(name)).unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
    }

    /// A single-model Codex rollout: meta, turn context, and one cumulative
    /// `token_count` event per `(input, cached, output)` triple.
    fn codex_rollout(
        cwd: &str,
        created: &str,
        id: &str,
        model: &str,
        tokens: &[(i64, i64, i64)],
    ) -> Vec<String> {
        let mut lines = vec![
            serde_json::json!({
                "timestamp": created,
                "type": "session_meta",
                "payload": {"session_id": id, "id": id, "timestamp": created, "cwd": cwd},
            })
            .to_string(),
            serde_json::json!({
                "type": "turn_context",
                "payload": {"cwd": cwd, "model": model},
            })
            .to_string(),
        ];
        for (input, cached, output) in tokens {
            lines.push(
                serde_json::json!({
                    "type": "event_msg",
                    "payload": {"type": "token_count", "info": {"total_token_usage": {
                        "input_tokens": input, "cached_input_tokens": cached, "output_tokens": output,
                   }}},
                })
                .to_string(),
            );
        }
        lines
    }

    fn at(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .unwrap()
            .with_timezone(&Utc)
    }

    /// #14664: a Codex close that found nothing says why — no id in the tick's
    /// log, no readable store, an id no rollout holds, a named rollout with no
    /// tokens — and an id-named rollout whose `cwd` is a private-clone
    /// container path is attributed by id, the miss that left Guide and Hermit
    /// at 0-of-10 usage on 0.20.0.
    #[test]
    #[serial_test::serial(codex_home_env)]
    fn a_codex_read_that_found_nothing_says_why() {
        use crate::observability::runtime_usage::missing::UsageMissing as M;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".codex");
        seed_rollout(
            &home,
            "2026/09/20",
            "rollout-real.jsonl",
            &codex_rollout(
                "/workspace/work/repo-clone",
                "2026-09-21T02:06:31Z",
                "11111111-2222-3333-4444-555555555555",
                "gpt-5",
                &[(1_000, 400, 100)],
            ),
        );
        seed_rollout(
            &home,
            "2026/09/20",
            "rollout-zero.jsonl",
            &codex_rollout(
                "/w",
                "2026-09-21T02:06:31Z",
                "99999999-8888-7777-6666-555555555555",
                "gpt-5",
                &[],
            ),
        );
        let ids = |id: &str| NativeSessionIds {
            opencode: Vec::new(),
            codex: vec![id.to_string()],
        };
        let window = Some((at("2026-09-21T01:00:00Z"), at("2026-09-21T03:00:00Z")));
        let log = tmp.path().join("role-guide.log");
        let close = |ids: &NativeSessionIds| {
            native_close_usage(
                Some("codex"),
                tmp.path(),
                None,
                &log,
                window,
                ids,
                SessionEvidence::Unknown,
            )
        };
        let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
        let _guard =
            crate::env_test_support::EnvGuard::set(crate::codex_usage::CODEX_HOME_ENV, &home);

        // No id captured and the directory + window read of the workspace
        // root finds nothing (the rollout's cwd is a container path): the
        // miss is named, not folded into `no_attributable_usage`.
        assert_eq!(close(&NativeSessionIds::default()), Err(M::NoSessionId));

        // An id no rollout in the store holds.
        assert_eq!(close(&ids("00000000-0000-0000-0000-000000000000")), Err(M::SessionNotFound));

        // A named rollout selected by the id + window key with no tokens.
        assert_eq!(close(&ids("99999999-8888-7777-6666-555555555555")), Err(M::NoUsageTokens));

        // The id-named rollout is attributed across the directory mismatch.
        let selected = ids("11111111-2222-3333-4444-555555555555");
        assert_eq!(
            native_close_usage(
                Some("codex"),
                tmp.path(),
                Some((42, false)),
                &log,
                None,
                &selected,
                SessionEvidence::Unknown,
            ),
            Err(M::NoWindow),
        );
        let rows = close(&selected).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].model, "gpt-5");
        assert_eq!(rows[0].input, 600);
        assert_eq!(rows[0].cache_read, 400);
        assert_eq!(rows[0].output, 100);

        // A readable prefix cannot confirm an absent session or zero tokens.
        let file = home.join("sessions/2026/09/20/rollout-real.jsonl");
        let complete = std::fs::read(&file).unwrap();
        let line_end = complete.iter().position(|&byte| byte == b'\n').unwrap() + 1;
        let interrupted = [&complete[..line_end], &[0xff, b'\n'], &complete[line_end..]].concat();
        std::fs::write(file, interrupted).unwrap();
        assert_eq!(close(&selected), Err(M::StoreUnreadable));
        assert_eq!(close(&ids("00000000-0000-0000-0000-000000000000")), Err(M::StoreUnreadable));

        // A store that does not exist at all.
        let absent = tmp.path().join("no-such-codex-home");
        let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
        let _absent =
            crate::env_test_support::EnvGuard::set(crate::codex_usage::CODEX_HOME_ENV, &absent);
        assert_eq!(close(&ids("11111111-2222-3333-4444-555555555555")), Err(M::StoreUnreadable));
    }

    /// #14664: a role tick with captured Codex ids and a bounded window is
    /// keyed on id + window, not on the workspace directory — a private-clone
    /// seat's rollout reports its container path as `cwd`.
    #[test]
    #[serial_test::serial(codex_home_env)]
    fn a_role_tick_keys_codex_on_ids_and_window_not_the_workspace_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".codex");
        seed_rollout(
            &home,
            "2026/09/20",
            "rollout-guide.jsonl",
            &codex_rollout(
                "/workspace/work/repo-clone",
                "2026-09-21T02:06:31Z",
                "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
                "gpt-5",
                &[(500, 0, 50)],
            ),
        );
        let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
        let _guard =
            crate::env_test_support::EnvGuard::set(crate::codex_usage::CODEX_HOME_ENV, &home);
        let window = Some((at("2026-09-21T01:00:00Z"), at("2026-09-21T03:00:00Z")));
        let log = tmp.path().join("role-guide.log");
        let ids = NativeSessionIds {
            opencode: Vec::new(),
            codex: vec!["aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string()],
        };

        // The id key attributes the rollout although its cwd is not the
        // workspace root.
        let rows = role_tick_tokens_by_model(Some("codex"), tmp.path(), &log, window, &ids);
        assert!(role_tick_tokens_by_model(Some("codex"), tmp.path(), &log, None, &ids).is_none());
        assert_eq!(rows.as_ref().map(|r| r.len()), Some(1));
        assert_eq!(rows.unwrap()[0].output, 50);

        // The directory key (no ids) does not — the pre-#14664 role-tick miss.
        assert_eq!(
            role_tick_tokens_by_model(
                Some("codex"),
                tmp.path(),
                &log,
                window,
                &NativeSessionIds::default()
            ),
            None
        );
    }

    #[test]
    fn each_mapped_runtime_selects_its_own_store_and_everything_else_stays_on_transcripts() {
        assert_eq!(UsageSource::for_runtime(Some("opencode")), UsageSource::OpenCodeSessionDb);
        assert_eq!(UsageSource::for_runtime(Some("codex")), UsageSource::CodexSessionRollouts);
        assert_eq!(UsageSource::for_runtime(Some("pi")), UsageSource::PiLaunchStream);
        // #16152: `agy` is a native store of its own — never Claude's
        // transcripts, which it would otherwise be read through by default.
        assert_eq!(UsageSource::for_runtime(Some("agy")), UsageSource::AgyLaunchStream);
        assert_eq!(UsageSource::for_runtime(Some(AGY_RUNTIME)), UsageSource::AgyLaunchStream);
        for (runtime, expected) in [
            (" opencode ", UsageSource::OpenCodeSessionDb),
            (" codex ", UsageSource::CodexSessionRollouts),
            (" pi ", UsageSource::PiLaunchStream),
            (" agy ", UsageSource::AgyLaunchStream),
        ] {
            assert_eq!(
                UsageSource::for_runtime(Some(runtime)),
                expected,
                "the launch record's value is trimmed before matching"
            );
        }
        // Matching is exact: `pi-coding-agent` (the npm package) is not a runtime.
        for other in [
            None,
            Some("claude"),
            Some("pi-coding-agent"),
            Some("antigravity"),
            Some(""),
        ] {
            assert_eq!(
                UsageSource::for_runtime(other),
                UsageSource::ClaudeTranscripts,
                "an unmapped runtime ({other:?}) must keep the pre-#8507 reader"
            );
        }
    }

    /// The `# LOOM_RUNTIME_RESOLVED` line `worker_spawn::run` writes for every
    /// runtime, native or legacy adapter.
    fn resolved_log(runtime: &str) -> String {
        format!(
            "==== dispatch sweep_id=s1 ====\nspawn-worker: runtime={runtime} (from config)\n\
             {}{runtime}\n# LOOM_CLI_START runtime={runtime}\n",
            crate::launch_record::RUNTIME_RESOLVED_MARKER
        )
    }

    #[test]
    fn a_labelled_runtime_always_wins_and_never_reads_the_log() {
        // Guard 1: a native-harness launch has a record, so the marker is
        // irrelevant even when the log disagrees.
        assert_eq!(
            usage_runtime_fallback(Some("opencode"), &resolved_log("codex")).as_deref(),
            Some("opencode")
        );
        assert_eq!(
            usage_runtime_fallback(Some("  pi  "), "").as_deref(),
            Some("pi"),
            "trimmed, like `for_runtime`"
        );
    }

    #[test]
    fn the_marker_fallback_reaches_codex_and_leaves_every_other_runtime_alone() {
        // The whole point: a legacy-adapter Codex launch writes no
        // `# LOOM_LAUNCH` record, so this marker is the only place its runtime
        // is recorded.
        assert_eq!(usage_runtime_fallback(None, &resolved_log("codex")).as_deref(), Some("codex"));
        // A Pi launch normally has a record (guard 1); one that lost it — a
        // pre-#8401 binary — still reaches its own reader through the marker.
        assert_eq!(usage_runtime_fallback(None, &resolved_log("pi")).as_deref(), Some("pi"));
        // #16152: same for an `agy` launch that lost its record.
        assert_eq!(usage_runtime_fallback(None, &resolved_log("agy")).as_deref(), Some("agy"));
        // Guard 2: every runtime whose store is the Claude transcripts anyway
        // yields `None`, so the caller's behavior — and its payload — is
        // byte-identical to pre-#8594. `claude` is the one that matters: its
        // marker IS present in every Claude sweep log.
        for unchanged in ["claude", "something-new"] {
            assert_eq!(
                usage_runtime_fallback(None, &resolved_log(unchanged)),
                None,
                "{unchanged}'s marker must not become a usage-source decision"
            );
        }
        // A log with no marker at all (a pre-#8594 binary, a rotated log).
        assert_eq!(usage_runtime_fallback(None, "nothing here\n"), None);
    }

    #[test]
    fn a_blank_label_falls_through_to_the_marker_rather_than_selecting_nothing() {
        for blank in [Some(""), Some("  ")] {
            assert_eq!(
                usage_runtime_fallback(blank, &resolved_log("codex")).as_deref(),
                Some("codex")
            );
        }
    }

    /// #14048: the native session ids a launch's own log region names —
    /// OpenCode's `--format json` event stream (`sessionID`) and Codex's
    /// `session id: <uuid>` stderr banner — parse out exactly, with every
    /// unrecognized line skipped and both lists deduped.
    #[test]
    fn native_session_ids_parse_each_runtimes_own_shape() {
        let region = concat!(
            "==== loom-daemon dispatch: 2026-11-18 sweep_id=step-builder-42-1 item=42 step=builder ====\n",
            "# LOOM_RUNTIME_RESOLVED runtime=opencode\n",
            "{\"type\":\"session.start\",\"timestamp\":1791767321693,\"sessionID\":\"ses_b\",\"part\":{\"type\":\"text\"}}\n",
            "{\"type\":\"tool_use\",\"timestamp\":1791767321700,\"sessionID\":\"ses_b\",\"part\":{\"type\":\"tool\"}}\n",
            "{\"type\":\"tool_use\",\"timestamp\":1791767321710,\"sessionID\":\"ses_a\",\"part\":{\"type\":\"tool\"}}\n",
            "plain transcript prose, no id at all\n",
        );
        assert_eq!(
            native_session_ids(region),
            NativeSessionIds {
                opencode: vec!["ses_a".to_string(), "ses_b".to_string()],
                codex: Vec::new(),
            }
        );

        let codex = concat!(
            "==== loom-daemon dispatch: 2026-11-18 sweep_id=step-judge-7-1 item=7 step=judge ====\n",
            "# LOOM_RUNTIME_RESOLVED runtime=codex\n",
            "spawn-codex: waiting for session\n",
            "session id: 3f2a9c1e-77b2-4d0a-9c1e-2f6a8b4d5e01\n",
            "tokens used: 1,234 input (1,000 cached)\n",
        );
        assert_eq!(
            native_session_ids(codex),
            NativeSessionIds {
                opencode: Vec::new(),
                codex: vec!["3f2a9c1e-77b2-4d0a-9c1e-2f6a8b4d5e01".to_string()],
            }
        );
    }

    /// #14048: a JSON line whose `sessionID` is not a non-empty string, a
    /// `session id:` tail shorter than the 8-character floor, and an empty
    /// region all contribute nothing — never a guessed id.
    #[test]
    fn native_session_ids_never_guess_at_unrecognized_lines() {
        assert_eq!(
            native_session_ids(
                "{\"sessionID\":\"\"}\n{\"sessionID\":null}\n{\nbroken json\n                 session id: abc\ncosession id: no\n"
            ),
            NativeSessionIds::default()
        );
        assert_eq!(native_session_ids(""), NativeSessionIds::default());
    }

    /// #15023: a `session id:` banner quoted mid-line — in prose, or inside an
    /// event string — is data about a launch, not evidence of one. Only a line
    /// that IS a banner contributes, the rule every Codex banner reader shares.
    #[test]
    fn native_session_ids_refuse_a_banner_quoted_mid_line() {
        let quoted = concat!(
            "the runner echoed: session id: 11111111-2222-3333-4444-555555555555\n",
            r#"{"type":"text","part":{"text":"session id: deadbeef-aaaa-bbbb-cccc-dddddddddddd"}}"#,
            "\n",
        );
        assert_eq!(native_session_ids(quoted).codex, Vec::<String>::new());
    }

    /// #15023: the one anchoring rule every Codex banner reader shares. A line
    /// that IS the banner yields its token, leading whitespace and all; a
    /// banner quoted mid-line, a look-alike prefix, and a too-short token are
    /// data, not launches.
    #[test]
    fn codex_session_banner_is_line_anchored() {
        const ID: &str = "3f2a9c1e-77b2-4d0a-9c1e-2f6a8b4d5e01";
        let banner = format!("session id: {ID}");
        assert_eq!(codex_session_banner(&banner).as_deref(), Some(ID));
        assert_eq!(codex_session_banner(&format!(" \t session id: {ID}")).as_deref(), Some(ID));
        assert_eq!(codex_session_banner(&format!("the runner echoed: session id: {ID}")), None);
        assert_eq!(codex_session_banner(&format!("cosession id: {ID}")), None);
        assert_eq!(codex_session_banner("session id: abc"), None);
    }

    /// #15023: the edge shapes a real capture can have — a CRLF line ending,
    /// and a banner that is the last line of an unterminated capture — still
    /// read as the banner they are.
    #[test]
    fn native_session_ids_read_a_crlf_or_unterminated_banner() {
        const ID: &str = "3f2a9c1e-77b2-4d0a-9c1e-2f6a8b4d5e01";
        let expected = NativeSessionIds {
            opencode: Vec::new(),
            codex: vec![ID.to_string()],
        };
        assert_eq!(
            native_session_ids(&format!("OpenAI Codex v0.160\r\nsession id: {ID}\r\n")),
            expected
        );
        assert_eq!(native_session_ids(&format!("tokens used\nsession id: {ID}")), expected);
    }

    /// #16148: a launch's own output says whether a model session started —
    /// but only when it can be read. A named id is `Named`; a legible event
    /// stream naming none is `StreamWithoutSession`; no output, a blank one,
    /// prose alone (a Codex adapter's banner-less output), or a stream this
    /// code cannot parse is `Unknown`, never "no session".
    #[test]
    fn session_evidence_never_concludes_from_output_it_could_not_read() {
        const ID: &str = "3f2a9c1e-77b2-4d0a-9c1e-2f6a8b4d5e01";
        assert_eq!(SessionEvidence::of(None), SessionEvidence::Unknown);
        assert_eq!(SessionEvidence::of(Some("")), SessionEvidence::Unknown);
        assert_eq!(
            SessionEvidence::of(Some("spawn-worker: runtime=codex (from role)\n")),
            SessionEvidence::Unknown
        );
        assert_eq!(
            SessionEvidence::of(Some(
                "# LOOM_RUNTIME_RESOLVED runtime=opencode\nOpenAI Codex v0.160\nsession id: abc\n"
            )),
            SessionEvidence::Unknown,
            "a too-short banner is not a session, and no legible event either"
        );

        let stream = concat!(
            "# LOOM_LAUNCH {\"schema\":1,\"runtime\":\"opencode\"}\n",
            "{\"type\":\"server_connected\",\"version\":\"2.0.10\"}\n",
            "{\"type\":\"error\",\"error\":{\"message\":\"model not found\"}}\n",
        );
        assert_eq!(SessionEvidence::of(Some(stream)), SessionEvidence::StreamWithoutSession);

        let named = format!("{stream}{}", r#"{"type":"message","sessionID":"ses_1"}"#);
        assert_eq!(SessionEvidence::of(Some(&named)), SessionEvidence::Named);
        assert_eq!(
            SessionEvidence::of(Some(&format!("session id: {ID}\n"))),
            SessionEvidence::Named,
            "a Codex banner names a session"
        );
    }

    #[test]
    fn source_names_cover_every_variant_and_stay_stable_for_logs() {
        for (source, name) in [
            (UsageSource::ClaudeTranscripts, "claude-transcripts"),
            (UsageSource::OpenCodeSessionDb, "opencode-session-db"),
            (UsageSource::KimiSessionStore, "kimi-session-store"),
            (UsageSource::CodexSessionRollouts, "codex-session-rollouts"),
            (UsageSource::PiLaunchStream, "pi-launch-stream"),
            (UsageSource::AgyLaunchStream, "agy-launch-stream"),
        ] {
            assert_eq!(source.as_str(), name);
        }
    }

    #[test]
    fn kimi_selects_its_own_session_store_and_nothing_else_moves() {
        // Issue #8564: `defaults/runtimes/kimi.json`'s `runtime` value is what
        // `worker_spawn::run` writes into the `# LOOM_LAUNCH` record.
        assert_eq!(UsageSource::for_runtime(Some("kimi")), UsageSource::KimiSessionStore);
        assert_eq!(
            UsageSource::for_runtime(Some(" kimi ")),
            UsageSource::KimiSessionStore,
            "the launch record's value is trimmed before matching"
        );
        assert_eq!(
            UsageSource::for_runtime(Some("kimi-code")),
            UsageSource::ClaudeTranscripts,
            "matching is exact: the CLI's package name is not the runtime value"
        );
        // The pre-#8564 mappings are untouched.
        assert_eq!(UsageSource::for_runtime(Some("opencode")), UsageSource::OpenCodeSessionDb);
        assert_eq!(UsageSource::for_runtime(None), UsageSource::ClaudeTranscripts);
    }

    /// Scope step 3 of #8564, which asks for *verification* rather than new
    /// code: `runtime`/`provider`/`profile` must reach the outcome records
    /// from a Kimi launch with nothing Kimi-specific in the path. Pinned as a
    /// test because "nothing Kimi-specific is needed" is only true while
    /// `parse_launch_runtime` stays runtime-agnostic — a future `match` on
    /// known runtimes there would break Kimi silently, with no other failure.
    #[test]
    fn a_kimi_launch_record_yields_its_labels_and_its_store_with_no_special_casing() {
        let record = serde_json::json!({
            "schema": 1,
            "runtime": "kimi",
            "provider": "moonshot",
            "model": "kimi-k2.7-code",
            "profile": "example-kimi-subscription",
        })
        .to_string();
        let attribution = crate::launch_record::parse_launch_runtime(&record).unwrap();
        assert_eq!(attribution.runtime, "kimi");
        assert_eq!(attribution.provider.as_deref(), Some("moonshot"));
        assert_eq!(attribution.profile.as_deref(), Some("example-kimi-subscription"));
        // The outcome's runtime label also selects its token store.
        assert_eq!(
            UsageSource::for_runtime(Some(attribution.runtime.as_str())),
            UsageSource::KimiSessionStore
        );
    }

    #[test]
    fn every_native_store_is_distinguished_from_the_claude_transcript_reader() {
        // `is_native_store` exists so a caller that derives MORE than tokens
        // from a Claude transcript cannot silently route a new native runtime
        // back onto the Claude reader (the bug an `== OpenCodeSessionDb` test
        // would have shipped for Kimi).
        assert!(UsageSource::OpenCodeSessionDb.is_native_store());
        assert!(UsageSource::KimiSessionStore.is_native_store());
        assert!(UsageSource::CodexSessionRollouts.is_native_store());
        assert!(UsageSource::PiLaunchStream.is_native_store());
        assert!(UsageSource::AgyLaunchStream.is_native_store());
        assert!(!UsageSource::ClaudeTranscripts.is_native_store());
    }

    #[test]
    fn a_role_ticks_claude_arm_is_the_callers_transcript_scan_not_this_dispatch() {
        // The Claude arm returns None on purpose: a Claude tick's tokens come
        // from a transcript scan that ALSO derives forge-mutating `actions`,
        // which only the caller keeps. See `role_tick_tokens_by_model`'s doc.
        let log = Path::new("/w/loom/.loom/logs/role-curator.log");
        assert!(role_tick_tokens_by_model(
            None,
            Path::new("/w/loom"),
            log,
            None,
            &NativeSessionIds::default()
        )
        .is_none());
        assert!(role_tick_tokens_by_model(
            Some("claude"),
            Path::new("/w/loom"),
            log,
            None,
            &NativeSessionIds::default()
        )
        .is_none());
    }

    #[test]
    fn a_sweeps_directory_set_is_the_root_plus_its_own_worktree_only() {
        let root = Path::new("/w/loom");
        let dirs = sweep_directories(root, 8507);
        // Exactly two entries, and the second is resolved through
        // `worktree_root` so an operator's external-volume override is honored
        // (hence a name assertion rather than a hardcoded default path).
        assert_eq!(dirs.len(), 2, "{dirs:?}");
        assert_eq!(dirs[0], PathBuf::from("/w/loom"));
        assert_eq!(dirs[1].file_name().unwrap(), "issue-8507");
        assert!(
            !dirs
                .iter()
                .any(|d| d.file_name().is_some_and(|n| n == "issue-8508")),
            "a concurrent sibling sweep's worktree must never be attributed here"
        );
    }

    #[test]
    fn a_role_ticks_directory_set_is_the_root_alone() {
        assert_eq!(role_tick_directories(Path::new("/w/loom")), vec![PathBuf::from("/w/loom")]);
    }

    #[test]
    fn sweep_usage_runtime_reads_the_sweeps_own_log_only_when_unlabelled() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let log = crate::launch_record::sweep_log_path(root, 8594);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, resolved_log("codex")).unwrap();
        assert_eq!(sweep_usage_runtime(None, root, 8594).as_deref(), Some("codex"));
        assert_eq!(sweep_usage_runtime(Some("opencode"), root, 8594).as_deref(), Some("opencode"));
        // A Claude sweep's log carries `runtime=claude`; nothing changes.
        std::fs::write(&log, resolved_log("claude")).unwrap();
        assert_eq!(sweep_usage_runtime(None, root, 8594), None);
        // A missing log is `None`, never a panic.
        assert_eq!(sweep_usage_runtime(None, root, 9999), None);
    }

    /// Issue #14166: a step-dispatched run logs to `step-<role>-<item>.log`,
    /// so the marker must be read from the entry's own log, not only from the
    /// per-issue log (which a step dispatch never writes).
    #[test]
    fn sweep_usage_runtime_from_log_reads_the_step_log_and_falls_back_to_the_issue_log() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let logs = root.join(".loom").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let step_log = logs.join("step-builder-14166.log");
        std::fs::write(&step_log, resolved_log("codex")).unwrap();
        // The per-issue log does not exist: only the step log can answer.
        assert_eq!(
            sweep_usage_runtime_from_log(None, Some(&step_log), root, 14166).as_deref(),
            Some("codex")
        );
        // A launch-record label still wins without any read.
        assert_eq!(
            sweep_usage_runtime_from_log(Some("opencode"), Some(&step_log), root, 14166).as_deref(),
            Some("opencode")
        );
        // A Claude step log resolves to `None` (payload-preserving), and the
        // per-issue log is then the fallback.
        std::fs::write(&step_log, resolved_log("claude")).unwrap();
        assert_eq!(sweep_usage_runtime_from_log(None, Some(&step_log), root, 14166), None);
        let issue_log = crate::launch_record::sweep_log_path(root, 14166);
        std::fs::write(&issue_log, resolved_log("codex")).unwrap();
        assert_eq!(
            sweep_usage_runtime_from_log(None, Some(&step_log), root, 14166).as_deref(),
            Some("codex")
        );
        // No dispatch log at all behaves exactly like `sweep_usage_runtime`.
        assert_eq!(
            sweep_usage_runtime_from_log(None, None, root, 14166),
            sweep_usage_runtime(None, root, 14166)
        );
    }

    #[test]
    fn role_tick_usage_runtime_reads_the_per_role_log_only_when_unlabelled() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("role-curator.log");
        std::fs::write(&log, resolved_log("codex")).unwrap();
        assert_eq!(role_tick_usage_runtime(None, &log).as_deref(), Some("codex"));
        assert_eq!(role_tick_usage_runtime(Some("pi"), &log).as_deref(), Some("pi"));
        assert_eq!(role_tick_usage_runtime(None, &tmp.path().join("absent.log")), None);
    }

    /// Issue #8594 (review of PR #8641): a pool-selected Codex sweep runs with
    /// `CODEX_HOME=<~/.loom/codex-profiles/<name>>` in the CHILD's env only, so
    /// its rollouts are not under the daemon's own ambient home. The sweep's
    /// `tokens_by_model` must still find them through the profile root.
    #[serial_test::serial(codex_home_env)]
    #[test]
    fn a_codex_sweep_finds_rollouts_under_a_pooled_profile_home() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("repo");
        let profiles = tmp.path().join("codex-profiles");
        // The daemon's ambient home: exists, holds nothing for this sweep.
        let ambient = tmp.path().join("ambient-codex");
        std::fs::create_dir_all(ambient.join("sessions")).unwrap();
        let day = profiles.join("work-2").join("sessions/2026/09/20");
        std::fs::create_dir_all(&day).unwrap();
        let cwd = workspace.to_str().unwrap();
        let lines = [
            serde_json::json!({"type": "session_meta", "payload": {
                "session_id": "s-1", "timestamp": "2026-09-21T02:00:00Z",
                "cwd": cwd, "model_provider": "openai"}}),
            serde_json::json!({"type": "turn_context", "payload": {"cwd": cwd, "model": "gpt-5"}}),
            serde_json::json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
                "total_token_usage": {"input_tokens": 1_000, "cached_input_tokens": 400,
                    "output_tokens": 100, "reasoning_output_tokens": 10}}}}),
        ];
        std::fs::write(
            day.join("rollout-2026-09-20T19-00-00-s-1.jsonl"),
            lines.map(|l| l.to_string()).join("\n"),
        )
        .unwrap();

        let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
        std::env::remove_var(crate::codex_usage::CODEX_HOME_ENV);
        std::env::set_var(crate::codex_usage::CODEX_NATIVE_HOME_ENV, &ambient);
        let _profile_root = crate::tokens_pool::profile_root_env::ProfileRootEnv::set(&profiles);
        let window = Some((
            "2026-09-21T01:00:00Z".parse().unwrap(),
            "2026-09-21T03:00:00Z".parse().unwrap(),
        ));
        let found = sweep_tokens_by_model(Some("codex"), &workspace, 8594, window);
        // Without the profile root the ambient home alone finds nothing.
        let _profile_root = crate::tokens_pool::profile_root_env::ProfileRootEnv::set("");
        let ambient_only = sweep_tokens_by_model(Some("codex"), &workspace, 8594, window);
        std::env::remove_var(crate::codex_usage::CODEX_NATIVE_HOME_ENV);

        let totals = found.expect("the pooled profile's rollout must be found");
        assert_eq!(totals.len(), 1, "{totals:?}");
        assert_eq!(totals[0].model, "gpt-5");
        assert_eq!(totals[0].input, 600);
        assert_eq!(totals[0].cache_read, 400);
        assert_eq!(totals[0].output, 100);
        assert_eq!(ambient_only, None);
    }

    /// One Pi 0.85.1 assistant `message_end` event (shape: see
    /// `crate::pi_usage`'s "Schema provenance").
    fn pi_message_end(model: &str, input: i64, output: i64, at: &str) -> String {
        let ms = at.parse::<DateTime<Utc>>().unwrap().timestamp_millis();
        serde_json::json!({"type": "message_end", "message": {
            "role": "assistant", "api": "openai-completions", "provider": "friendli",
            "model": model, "stopReason": "stop", "timestamp": ms,
            "usage": {"input": input, "output": output, "cacheRead": 10, "cacheWrite": 0,
                "totalTokens": input + output + 10,
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}}}})
        .to_string()
    }

    /// Issue #8594's Pi half, end to end through the seam: a `pi` sweep reads
    /// its OWN per-issue log, and only this dispatch's window of it.
    #[test]
    fn a_pi_sweep_reads_its_own_logs_stream_within_its_window() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let log = crate::launch_record::sweep_log_path(root, 8594);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let contents = [
            "==== dispatch sweep_id=old ====".to_string(),
            pi_message_end("zai-org/GLM-5.3", 9_000, 900, "2026-09-24T02:00:00Z"),
            "==== dispatch sweep_id=new ====".to_string(),
            r#"# LOOM_LAUNCH {"schema":1,"runtime":"pi","provider":"friendli"}"#.to_string(),
            r#"{"type":"session","version":3,"id":"s-new","timestamp":"2026-09-25T02:00:00.000Z","cwd":"/w"}"#.to_string(),
            pi_message_end("zai-org/GLM-5.3", 1_000, 100, "2026-09-25T02:01:00Z"),
            pi_message_end("zai-org/GLM-5.3", 500, 50, "2026-09-25T02:02:00Z"),
        ]
        .join("\n");
        std::fs::write(&log, contents).unwrap();
        // A sibling issue's log is never read.
        std::fs::write(
            crate::launch_record::sweep_log_path(root, 8595),
            pi_message_end("other", 7, 7, "2026-09-25T02:01:00Z"),
        )
        .unwrap();
        let window = Some((
            "2026-09-25T02:00:00Z".parse().unwrap(),
            "2026-09-25T03:00:00Z".parse().unwrap(),
        ));
        let totals = sweep_tokens_by_model(Some("pi"), root, 8594, window).unwrap();
        assert_eq!(totals.len(), 1, "{totals:?}");
        assert_eq!(totals[0].model, "zai-org/GLM-5.3");
        assert_eq!((totals[0].input, totals[0].output, totals[0].cache_read), (1_500, 150, 20));
        // No log for the issue at all: unknown, not zero.
        assert_eq!(sweep_tokens_by_model(Some("pi"), root, 1, window), None);
    }

    /// Issue #9443: a native store's window is INCLUSIVE on both ends, and the
    /// sampler's phase slices are contiguous — so a record landing exactly on a
    /// shared boundary must be attributed to ONE phase, not both. Double-counting
    /// there would make Σ phases exceed the sweep total and leave
    /// `tokens_unattributed` (a saturating remainder) reading a false `0`.
    #[test]
    fn contiguous_native_slices_never_double_count_a_record_on_a_shared_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let log = crate::launch_record::sweep_log_path(root, 9443);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(
            &log,
            [
                r#"# LOOM_LAUNCH {"schema":1,"runtime":"pi","provider":"friendli"}"#.to_string(),
                pi_message_end("m", 100, 10, "2026-09-29T00:00:30Z"),
                // Exactly on the builder→judge boundary.
                pi_message_end("m", 200, 20, "2026-09-29T00:01:00Z"),
                // Exactly on the LAST slice's closing edge: attributed, not
                // dropped into the remainder.
                pi_message_end("m", 400, 40, "2026-09-29T00:02:00Z"),
            ]
            .join("\n"),
        )
        .unwrap();
        let at = |s: &str| -> DateTime<Utc> { s.parse().unwrap() };
        let slices = [
            (at("2026-09-29T00:00:00Z"), at("2026-09-29T00:01:00Z")),
            (at("2026-09-29T00:01:00Z"), at("2026-09-29T00:02:00Z")),
        ];
        let window = Some((at("2026-09-29T00:00:00Z"), at("2026-09-29T00:02:00Z")));
        let per_phase = sweep_tokens_by_window(Some("pi"), root, 9443, window, &slices);
        let input_of = |rows: &Option<Vec<ModelUsageTotals>>| -> i64 {
            rows.as_ref()
                .map_or(0, |rows| rows.iter().map(|r| r.input).sum())
        };
        assert_eq!(per_phase.len(), 2);
        assert_eq!(input_of(&per_phase[0]), 100, "the boundary record is NOT in the first slice");
        assert_eq!(
            input_of(&per_phase[1]),
            600,
            "the boundary record and the closing-edge record both land in the second slice"
        );
        // The partition invariant against the same store's flat total.
        let total: i64 = sweep_tokens_by_model(Some("pi"), root, 9443, window)
            .unwrap()
            .iter()
            .map(|r| r.input)
            .sum();
        assert_eq!(
            input_of(&per_phase[0]) + input_of(&per_phase[1]),
            total,
            "Sigma slices must equal the flat total exactly - no record counted twice or dropped"
        );
        // Degenerate inputs behave as on the Claude arm.
        assert!(sweep_tokens_by_window(Some("pi"), root, 9443, window, &[]).is_empty());
        assert_eq!(
            sweep_tokens_by_window(Some("pi"), root, 4242, window, &slices),
            vec![None, None],
            "an unreadable store is unknown for every slice, never a fabricated zero"
        );
    }

    #[test]
    fn a_pi_role_tick_reads_its_own_role_log() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let log = crate::role_runner::role_log_path(&root.join(".loom").join("logs"), "curator");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, pi_message_end("m", 30, 3, "2026-09-25T02:01:00Z")).unwrap();
        let window = Some((
            "2026-09-25T02:00:00Z".parse().unwrap(),
            "2026-09-25T02:05:00Z".parse().unwrap(),
        ));
        let totals =
            role_tick_tokens_by_model(Some("pi"), root, &log, window, &NativeSessionIds::default())
                .unwrap();
        assert_eq!((totals[0].input, totals[0].output), (30, 3));
    }
}
