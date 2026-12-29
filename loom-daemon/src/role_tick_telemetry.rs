//! Durable `role_tick.outcome` telemetry for the role runner (Issue #8056).
//!
//! # The gap this closes
//!
//! Before this module, a role-runner tick left exactly one trace in the
//! daemon: a [`crate::types::RoleTickRecord`] — `{root, role, at, ok, detail,
//! pool_exhausted}` — appended to a process-global
//! [`ROLE_TICK_RING_CAPACITY`](crate::role_runner::ROLE_TICK_RING_CAPACITY)
//! ring that is **lost on daemon restart** and evicted past 2048 entries. It
//! carries no model, no effort, no duration, and no token counts, so the
//! ~60% of fleet token spend that role ticks represent was invisible to any
//! model- or prompt-experiment. `sweep.outcome` answers all of those
//! questions for a sweep; this module is the per-tick counterpart.
//!
//! # Design
//!
//! - **Written by the daemon, from what the daemon observed.** Nothing here
//!   reads a file an agent wrote about itself — the #4809 lesson is that
//!   skill-written stats files never materialize in headless children. The
//!   model/effort come from the value the runner actually resolved and
//!   launched with; the duration is the runner's own measurement; the token
//!   and action counts come from the Claude Code transcripts the child wrote
//!   as a side effect of running.
//! - **"Unknown != zero" throughout.** Every measured field is optional and
//!   is *omitted* when it was not observed, never coerced to `0`/`[]`. A
//!   pre-spawn skip is the sharpest case: it has no transcript because no
//!   session existed, so `tokens_by_model`/`actions` are absent — and
//!   [`RoleTickResult::spawned`] is what lets a consumer read that absence as
//!   "correctly nothing" rather than "unknown".
//! - **Its own journal.** `role-tick-telemetry.jsonl`, not the per-sweep
//!   `sweep-outcome-telemetry.jsonl` — see
//!   [`ROLE_TICK_MAX_JOURNAL_BYTES`](crate::sweep_outcomes::ROLE_TICK_MAX_JOURNAL_BYTES)
//!   for the rate derivation that forces the split.
//! - **No forge call on the tick path beyond the cached one.** The repo slug
//!   comes from a local `git remote get-url origin`; the visibility tag comes
//!   from [`crate::telemetry::visibility::derive_visibility`]'s 1h-TTL
//!   memo, which is the same one every `sweep.outcome` already pays.
//! - **Runtime-dispatched token source (Issue #8507).** The Claude-transcript
//!   scan above is the DEFAULT source, used whenever this tick's own
//!   `# LOOM_LAUNCH` record — read back off the bytes the tick appended after
//!   its own header, never the whole per-role log (Issue #16307, see
//!   [`LaunchOutput`]) — is absent or names anything but a native store. An
//!   `opencode` launch instead sources `tokens_by_model` from
//!   [`crate::opencode_usage`], keyed on the session ids the tick's own
//!   output names (#16148); a tick that named none is **not** read by
//!   workspace directory + window, because the store is host-wide and a
//!   concurrent OpenCode session at the same root would land its model on this
//!   tick's usage span — it reports `no_session_id` instead (Issue #16307).
//!   `actions` has no OpenCode-native source today, so an opencode tick
//!   **omits** `actions` entirely — unmeasured, not
//!   an observed zero (a zeroed tally would be indistinguishable from a
//!   genuinely quiet Claude tick; deriving the real per-command counts from
//!   OpenCode's event stream is tracked follow-up work).
//! - **A step reads its OWN log, not the per-role one (#14048).** A
//!   step-engine step's `# LOOM_LAUNCH` record, `# LOOM_RUNTIME_RESOLVED`
//!   marker and native session ids land in the step's per-item log
//!   (`step-<role>-<item>.log`); the per-role log a role tick reads belongs to
//!   the role runner alone. [`emit_for_step`] therefore carries the step's log
//!   path, and the emit anchors every read to the step's own `sweep_id=`
//!   dispatch header so an earlier dispatch's lines in the same reused log are
//!   never attributed to this one. The exact native session ids parsed from
//!   that region (OpenCode's event-stream `sessionID`, Codex's
//!   `session id: <uuid>` banner) narrow the token stores — more precise than
//!   directory+window, which cannot separate two concurrent same-role steps
//!   in one workspace. OpenCode's id is the whole key; Codex's ids are still
//!   ANDed with the workspace directory and window (see
//!   [`crate::usage_source::role_tick_tokens_by_model`]).
//! - **A spawned tick always says what its usage was (#15911).** The close
//!   pass journals a `loom.runtime.usage` span when the read found a row and
//!   a `loom.runtime.usage_missing` span naming the reason when it did not —
//!   including a Claude transcript that was read and held no token row
//!   (`no_usage_tokens`) and a read that found nothing attributable
//!   (`no_attributable_usage`), which before this journaled neither. With no
//!   resolvable trace there is nowhere to hang a span, so the daemon warns,
//!   naming the run. A step's outcome record carries its trace context too,
//!   so it joins the step's trace as a role tick's does. Two writers that are
//!   not a tick's own close keep the same contract: a session a tick launches
//!   beside its own invocation (the ratification lane's key reviews,
//!   [`emit_for_follow_up_session`]) gets this close on its own trace, and a
//!   run that recovery closes because its daemon exited first is marked
//!   `run_interrupted` there (`lifecycle::roll_interruption`).
//!
//! # Attribution is time-and-role scoped, and says so
//!
//! A role tick has no issue number to key on the way a sweep does, so a
//! transcript is attributed to a tick when all three hold: it lives under the
//! workspace root's Claude project directory, its first user message names
//! `/loom:<role>`, and its mtime falls inside the tick's own window widened by
//! [`ROLE_TICK_WINDOW_SLACK`]. The run guard makes two concurrent ticks of the
//! same `(root, role)` impossible, so the only realistic ambiguity is an
//! operator running the same slash command by hand in the same window on the
//! same checkout. That is documented rather than defended against: a rare
//! over-count is preferable to the alternative of reporting nothing.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::observability::runtime_usage::missing::UsageMissing;
use crate::role_runner::RoleTickOutcome;
use crate::script_helpers::sweep_experiment::ModelUsageTotals;
use crate::telemetry::trace::TraceContext;
use crate::telemetry::{
    RepoVisibility, RoleTickActions, RoleTickOutcomeRecord, RoleTickResult, TelemetryEnvelope,
    TelemetryRecord,
};
use crate::usage_source::UsageSource;

/// How far outside a tick's `[started_at, ended_at]` window a transcript's
/// mtime may fall and still be attributed to it.
///
/// Much tighter than [`crate::transcript_tokens::WINDOW_SLACK`]'s two hours,
/// and deliberately so: that constant widens a *sweep* window, where the
/// issue number in the slash command already makes misattribution impossible
/// and the slack only guards against a clock/`createdAt` skew. A role tick has
/// no such key — role + root + time IS the key — so a two-hour skirt would
/// happily fold several consecutive ticks of the same role into each other.
/// Five minutes covers a transcript flushed slightly after the child exits
/// while staying well inside the shortest role interval (300s).
pub const ROLE_TICK_WINDOW_SLACK: Duration = Duration::from_secs(5 * 60);

/// Everything the role runner knows about a just-finished tick — the input to
/// [`emit`]. Deliberately a struct rather than a long argument list: the
/// runner assembles it at one site rather than passing an eight-parameter call.
#[derive(Debug, Clone)]
pub struct RoleTickTelemetry {
    /// Workspace root the tick ran for.
    pub root: PathBuf,
    /// Role name (`champion`, `judge`, …).
    pub role: String,
    /// When the invocation began.
    pub started_at: DateTime<Utc>,
    /// When the outcome was observed.
    pub ended_at: DateTime<Utc>,
    /// How it ended.
    pub result: RoleTickResult,
    /// The model the runner resolved, when it got that far.
    pub model: Option<String>,
    /// The effort the runner resolved, when one was configured.
    pub effort: Option<String>,
    /// Failure/skip detail; `None` for a success.
    pub detail: Option<String>,
    /// Which credential pool gated a pre-spawn pool skip (Issue #8408) — see
    /// [`RoleTickOutcome::gated_pool`]. `None` for every other result.
    pub gated_pool: Option<String>,
    /// The closed-vocabulary class of a failed tick (#12028); `None` for
    /// every other result.
    pub failure_class: Option<String>,
    /// Tier of the ordered-preference list this tick launched on (Issue
    /// #8599), when a list chose its tap. `None` on the static path.
    pub preference_tier: Option<u32>,
    /// The chosen tap's `<runtime>[:<profile>]` identity (Issue #8599).
    /// Present exactly when [`Self::preference_tier`] is.
    pub preference_tap: Option<String>,
    /// The role draw's decision record when `runtimes.roleDraw` chose the
    /// tap (#11726).
    pub role_draw: Option<crate::runtime_preference::role_draw::RoleDrawRecord>,
    /// The checkout the session's prompts came from, read at launch (#11989).
    pub prompt: Option<prompt_tree::PromptTree>,
    /// The step's sweep id when a step-engine step, not a role tick, ran
    /// (#11906); the record then carries `source = "step"`.
    pub step_sweep_id: Option<String>,
    /// The step-engine stage a step ran (#14048) — the wire
    /// [`crate::step_role::StepRole`] name, finer than `role` (which folds
    /// Champion's two stages). `None` for a role tick.
    pub stage: Option<String>,
    /// The step's own per-item log (`step-<role>-<item>.log`, #14048) — where
    /// a step's `# LOOM_LAUNCH` record, resolved-runtime marker and native
    /// session ids live. A step never writes the per-role log a role tick
    /// reads, so this is the only correct source for its launch attribution.
    /// `None` for a role tick.
    pub step_log: Option<PathBuf>,
    /// The step's work item as `(number, is_pr)` (#13563); `None` for a role
    /// tick, which has no single item.
    pub step_item: Option<(u32, bool)>,
    /// The host limit that deferred this repo's tick (#12084); `Some` exactly
    /// when `result` is [`RoleTickResult::SkippedDeferred`].
    pub deferred_by: Option<String>,
    /// `<index>/<count>` of the shard that owns this repo (#12084), when the
    /// host is sharded.
    pub shard_owner: Option<String>,
    /// What a Judge tick or a step observed about its own work (#12362).
    pub extras: TickExtras,
}

/// The #12362 additions to a `role_tick.outcome` record, all optional and
/// additive: a Judge tick's found-work split and verdicts, and a step's
/// `LOOM_STEP_OUTCOME` class and reason.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickExtras {
    pub found_work: Option<bool>,
    pub noop_reason: Option<String>,
    pub verdicts: Option<Vec<crate::telemetry::JudgeVerdictRecord>>,
    pub step_class: Option<String>,
    pub step_reason: Option<String>,
}

impl TickExtras {
    fn of(
        trace: Option<&crate::observability::lifecycle::RoleTrace>,
        step: Option<(String, String)>,
    ) -> Self {
        let judge = trace.and_then(|t| t.judge.as_ref());
        let (step_class, step_reason) = step.unzip();
        Self {
            found_work: judge.map(|j| j.found_work),
            noop_reason: judge.and_then(|j| j.noop_reason.clone()),
            verdicts: judge.map(|j| j.verdicts.clone()).filter(|v| !v.is_empty()),
            step_class,
            step_reason,
        }
    }
}

/// What one role invocation actually resolved before it spawned — the input
/// the runner hands to [`emit_for_tick`].
///
/// A struct rather than the `(model, effort)` tuple #8056 started with: the
/// runner's accessor lives in `role_runner.rs`; a struct lets #8599's
/// preference tier add a field here without widening the tuple there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedLaunch {
    /// The model the invocation resolved (empty ⇒ reported as absent).
    pub model: String,
    /// The reasoning effort it resolved (empty ⇒ reported as absent).
    pub effort: String,
    /// The ordered-preference stamp of the runtime it launched on, when a
    /// preference list chose it (#8599).
    pub preference: Option<crate::runtime_preference::PreferenceStamp>,
    /// The checkout the session's prompts are read from, as it stood
    /// immediately before the spawn (#11989).
    pub prompt: Option<prompt_tree::PromptTree>,
    /// What the invocation's own output said about its model session (#14664,
    /// #16148): the native session ids it named, and whether it started one.
    pub(crate) output: LaunchOutput,
}

/// What a role invocation's own output said about its model session and its
/// launch.
///
/// The runner hands back the bytes its child appended to the per-role log
/// after the tick's own header; this is the one reading of them the telemetry
/// close needs, so a Codex banner (#14664), an OpenCode `sessionID` (#16148),
/// the launch record and the resolved-runtime marker (Issue #16307) and the
/// metered-backstop preference marker (Issue #16403) are parsed once, here,
/// and the evidence of a session at all is taken from the same lines.
/// `Default` is "nothing was read".
///
/// The launch facts come from here, not from the per-role log, because that
/// log is append-only across every invocation of the role: "the last
/// `# LOOM_LAUNCH` record in the file" is this tick's only when the tick wrote
/// one. A Claude or Codex tick writes none (legacy adapters), and used to
/// inherit the last native tick's — `runtime=opencode`, its profile — and
/// then read the host-wide OpenCode store by workspace directory and window,
/// landing a concurrent OpenCode session's model on the tick's usage span (the
/// Champion "on GLM" artifact, Issue #16307). The invocation's own lines are
/// the only region that cannot hold another invocation's record: a Claude
/// tick's say `runtime=claude` and carry no launch record, so its attribution
/// is absent, as it always should have been.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchOutput {
    /// The Codex banner captured from this invocation's own output.
    pub codex_session_id: Option<String>,
    /// The OpenCode `sessionID`s its event stream named.
    pub opencode_session_ids: Vec<String>,
    /// Whether a model session started, as far as the output shows.
    pub evidence: crate::usage_source::SessionEvidence,
    /// The invocation's own `# LOOM_LAUNCH` record (Issue #16307): `Some`
    /// exactly when this invocation is a native-harness launch. A legacy
    /// adapter (Claude, Codex) writes none, and an earlier invocation's is
    /// never borrowed.
    pub(crate) launch: Option<crate::launch_record::RuntimeAttribution>,
    /// The runtime the invocation's own `# LOOM_RUNTIME_RESOLVED` marker
    /// named (Issue #16307) — written by every runtime, native or legacy.
    pub(crate) resolved_runtime: Option<String>,
    /// Whether the invocation's own lines recorded a metered-backstop
    /// preference marker (`# LOOM_RUNTIME_PREFERENCE … backstop=`, #8555):
    /// this launch fell through to a governed metered tap (#16403). Read off
    /// the invocation's region only — a launch on the static path writes no
    /// marker, so the whole per-role log's last one was an earlier tick's.
    pub(crate) metered_backstop: bool,
    /// Only Agy and Pi use the launch stream itself as their usage store.
    stream_usage: Option<InvocationUsage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InvocationUsage {
    Agy(Option<Vec<ModelUsageTotals>>),
    Pi(Vec<crate::pi_usage::PiMessageUsage>),
}

impl InvocationUsage {
    fn rows(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<ModelUsageTotals>, UsageMissing> {
        match self {
            Self::Agy(rows) => rows.clone(),
            Self::Pi(messages) => crate::pi_usage::fold_messages(
                messages
                    .iter()
                    .filter(|msg| start <= msg.at && msg.at <= end)
                    .cloned(),
            ),
        }
        .ok_or(UsageMissing::NoAttributableUsage)
    }
}

impl LaunchOutput {
    /// Read the invocation's own output: `None` when the log was unreadable,
    /// rotated, or nothing was appended.
    #[must_use]
    pub fn read(output: Option<&str>) -> Self {
        let Some(output) = output else {
            return Self::default();
        };
        let region = crate::usage_source::invocation_region(output)
            .collect::<Vec<_>>()
            .join("\n");
        let launch = crate::launch_record::last_launch_runtime(&region);
        let resolved_runtime = crate::launch_record::last_resolved_runtime(&region);
        let runtime = crate::usage_source::resolved_usage_runtime(
            launch.as_ref().map(|record| record.runtime.as_str()),
            resolved_runtime.clone(),
        );
        let stream_usage = match UsageSource::for_runtime(runtime.as_deref()) {
            UsageSource::AgyLaunchStream => Some(InvocationUsage::Agy(
                crate::agy_usage::results_in_stream(output)
                    .and_then(crate::agy_usage::fold_launches),
            )),
            UsageSource::PiLaunchStream => {
                Some(InvocationUsage::Pi(crate::pi_usage::messages_in_stream(output, None)))
            }
            _ => None,
        };
        Self {
            codex_session_id: crate::usage_source::role_tick_codex_session_id(output),
            opencode_session_ids: crate::usage_source::native_session_ids(&region).opencode,
            evidence: crate::usage_source::SessionEvidence::of(Some(&region)),
            launch,
            resolved_runtime,
            stream_usage,
            metered_backstop: region_records_metered_backstop(&region),
        }
    }

    /// The native session ids the output names, in the shape the usage
    /// readers key on.
    #[must_use]
    pub fn session_ids(&self) -> crate::usage_source::NativeSessionIds {
        crate::usage_source::NativeSessionIds {
            opencode: self.opencode_session_ids.clone(),
            codex: self.codex_session_id.iter().cloned().collect(),
        }
    }
}

impl ResolvedLaunch {
    /// The `(model, effort)` pair every invocation resolves, with no
    /// preference stamp — the shape a launch on the static path has.
    #[must_use]
    pub fn new(model: &str, effort: &str) -> Self {
        Self {
            model: model.to_string(),
            effort: effort.to_string(),
            preference: None,
            prompt: None,
            output: LaunchOutput::default(),
        }
    }

    /// Record the prompt tree of `root` (#11989): a role session's
    /// `/loom:<role>` prompt is read from that checkout's working tree. The
    /// remote facts come from the tip the daemon last heard (#12509), never
    /// from a remote question.
    #[must_use]
    pub fn with_prompt_tree(mut self, root: &Path) -> Self {
        self.prompt = prompt_tree::remote::read_with_heard(root);
        self
    }

    /// Attach the ordered-preference stamp carried by the admitted runtime
    /// ([`crate::runtime_admission::ResolvedRuntime::preference`]).
    #[must_use]
    pub fn with_preference(
        mut self,
        preference: Option<crate::runtime_preference::PreferenceStamp>,
    ) -> Self {
        self.preference = preference;
        self
    }
}

/// Stable prefix of a `RoleTickOutcome::Failure` reason for a tick refused
/// because the account's Codex session container was down (#10455).
pub const SESSION_DOWN_REASON_PREFIX: &str = "session-down";

/// Whether a failure reason carries [`SESSION_DOWN_REASON_PREFIX`].
#[must_use]
pub fn is_session_down_reason(reason: &str) -> bool {
    reason.starts_with(SESSION_DOWN_REASON_PREFIX)
}

/// Stable prefix of a `RoleTickOutcome::Failure` reason for a tick refused
/// because the account's Codex session container did not mount its working
/// directory (#10364).
pub const SESSION_MOUNT_STALE_REASON_PREFIX: &str = "session-mount-stale";

/// Whether a failure reason carries [`SESSION_MOUNT_STALE_REASON_PREFIX`].
#[must_use]
pub fn is_session_mount_stale_reason(reason: &str) -> bool {
    reason.starts_with(SESSION_MOUNT_STALE_REASON_PREFIX)
}

/// The seat a Codex session refusal names (#15291): the account in a
/// `session-down` / `session-mount-stale` reason's `for account <name> ` clause.
/// `None` when the reason names no account or one that is not a valid account
/// name, so no raw text is ever exported.
#[must_use]
pub fn session_refusal_account(reason: &str) -> Option<&str> {
    const MARKER: &str = "Codex session container for account ";
    let rest = &reason[reason.find(MARKER)? + MARKER.len()..];
    // Exactly the token after the marker: an empty name must not borrow the next word.
    let name = rest.split(' ').next()?;
    crate::worker_spawn::egress_proxy::rotation::is_account_name(name).then_some(name)
}

/// Project one [`crate::role_runner::RoleTickOutcome`] onto the
/// `(result, detail)` pair the record carries.
///
/// A **total** match, one arm per variant, deliberately not a catch-all: a
/// future outcome variant must be classified explicitly rather than silently
/// becoming `failure` (which is exactly the mis-read #7607 documents — a
/// fleet-wide exhausted pool's identical skips reading as broken roles).
///
/// The `detail` strings mirror what
/// [`crate::role_runner::record_role_tick_at`] puts in the in-memory ring, so
/// the durable record and the `loom-daemon status` view describe a tick the
/// same way.
#[must_use]
pub fn classify(outcome: &RoleTickOutcome) -> (RoleTickResult, Option<String>) {
    match outcome {
        RoleTickOutcome::Success => (RoleTickResult::Success, None),
        RoleTickOutcome::Failure(reason) => (RoleTickResult::Failure, Some(reason.clone())),
        RoleTickOutcome::RuntimeRejected(rejection) => (
            RoleTickResult::RuntimeRejected,
            Some(format!("runtime-rejected[{}]: {}", rejection.runtime, rejection.reason)),
        ),
        RoleTickOutcome::NoTokenPool => {
            (RoleTickResult::SkippedNoTokenPool, Some("no-token-pool".to_string()))
        }
        // #8408: the tag names the pool that was read (`pool-exhausted` is the
        // Claude pool's pre-#8408 literal); the machine-readable form is the
        // record's `gated_pool` key, projected by `RoleTickOutcome::gated_pool`.
        // #8444: a permanent hold (nothing provisioned, unreadable pool
        // state) carries the same stable, timestamp-free tail the in-memory
        // ring uses, so a consumer reading the durable records sees the same
        // "identical every tick" shape the stuck-role streak is built on.
        RoleTickOutcome::PoolExhausted {
            total,
            next_clear_at,
            pool,
            hold,
        } => (
            RoleTickResult::SkippedPoolExhausted,
            Some(if hold.is_self_healing() {
                format!(
                    "{}: 0/{total} spawnable; next check ~{}",
                    pool.detail_tag(),
                    next_clear_at.to_rfc3339()
                )
            } else {
                format!("{}: {}", pool.detail_tag(), hold.detail_suffix())
            }),
        ),
        RoleTickOutcome::ModelRuntimeMismatch(mismatch) => {
            (RoleTickResult::SkippedModelRuntimeMismatch, Some(mismatch.detail()))
        }
        RoleTickOutcome::LoadSkipped {
            load_per_core,
            detail,
        } => (
            RoleTickResult::SkippedLoad,
            Some(format!("load-skipped[{load_per_core:.2}]: {detail}")),
        ),
        // #9391: the queue gate found nothing to do — never spawned.
        RoleTickOutcome::QueueEmpty => {
            (RoleTickResult::SkippedQueueEmpty, Some("queue-empty".to_string()))
        }
        // #18026: another host's pass of the same queue — never spawned.
        RoleTickOutcome::QueueUnchanged(skip) => {
            (RoleTickResult::SkippedQueueUnchanged, Some(skip.detail().to_string()))
        }
    }
}

/// Emit the `role_tick.outcome` record for one just-finished tick.
///
/// The role runner's whole entry point: it owns only the four facts it has in
/// scope (root, role, start instant, outcome) plus the runner's own
/// [`ResolvedLaunch`]; every projection, attribution, and write decision lives
/// here. Keeping the mapping on this side is what lets `role_runner.rs` carry
/// a single call.
///
/// **Blocking**; best-effort. See [`emit`].
pub fn emit_for_tick(
    root: &Path,
    role: &str,
    started_at: DateTime<Utc>,
    outcome: &RoleTickOutcome,
    resolved: Option<ResolvedLaunch>,
) {
    emit_for_tick_correlated(root, role, started_at, outcome, resolved, None, None);
}

pub fn emit_for_tick_correlated(
    root: &Path,
    role: &str,
    started_at: DateTime<Utc>,
    outcome: &RoleTickOutcome,
    resolved: Option<ResolvedLaunch>,
    trace: Option<crate::observability::lifecycle::RoleTrace>,
    unlaunched: Option<crate::observability::lifecycle::RoleFailure>,
) {
    emit_tick(
        root,
        role,
        started_at,
        outcome,
        resolved,
        trace,
        unlaunched,
        None,
        None,
        PickInputs::Take,
    );
}

/// The close of a session a tick ran beside its own invocation (#15911): the
/// ratification lane's key reviews, which reuse the tick's runner on the
/// tick's own thread. Everything [`emit_for_tick_correlated`] writes for a
/// tick — the durable `role_tick.outcome` record and the usage or
/// `usage_missing` span on the session's own trace — but no `pick.decision`:
/// that is read off the gate listings, lane plan and pick journal staged on
/// the thread, which are the tick's own and still wait for its close.
pub fn emit_for_follow_up_session(
    root: &Path,
    role: &str,
    started_at: DateTime<Utc>,
    outcome: &RoleTickOutcome,
    resolved: Option<ResolvedLaunch>,
    trace: Option<crate::observability::lifecycle::RoleTrace>,
    unlaunched: Option<crate::observability::lifecycle::RoleFailure>,
) {
    emit_tick(
        root,
        role,
        started_at,
        outcome,
        resolved,
        trace,
        unlaunched,
        None,
        None,
        PickInputs::Leave,
    );
}

/// The step-specific inputs of [`emit_for_step`], bundled so the emit stays
/// under clippy's argument limit.
pub struct StepTelemetry<'a> {
    /// The class the step's end derived (#12480); `None` on a failure falls
    /// back to `unclassified:step`.
    pub failure: Option<crate::observability::lifecycle::RoleFailure>,
    pub sweep_id: &'a str,
    /// Root context returned by the step close, before backfill can retire its journal.
    pub trace_context: Option<&'a TraceContext>,
    /// The advisory `LOOM_STEP_OUTCOME` class and reason (#12362).
    pub step_outcome: Option<(String, String)>,
    /// The step's work item and whether it is a PR (#13563).
    pub item: (u32, bool),
    /// The step-engine stage, the wire [`crate::step_role::StepRole`] name
    /// (#14048) — finer than the role name, which folds Champion's two
    /// stages to `champion`.
    pub stage: &'a str,
    /// The step's own per-item log (#14048): the one file its `# LOOM_LAUNCH`
    /// record, `# LOOM_RUNTIME_RESOLVED` marker and native session ids land
    /// in. The per-role log a role tick reads is wrong for a step — a judge
    /// step reading `role-judge.log` would attribute the last judge ROLE
    /// TICK's launch to itself.
    pub log_path: &'a Path,
    /// The runtime selected by the registry at step launch.
    pub runtime: Option<&'a str>,
}

/// [`emit_for_tick`] for a step-engine step (#11906): the same capture, its
/// record marked `source = "step"` with the step's sweep id, so it is never
/// counted as a role-runner tick.
pub fn emit_for_step(
    root: &Path,
    role: &str,
    started_at: DateTime<Utc>,
    outcome: &RoleTickOutcome,
    resolved: Option<ResolvedLaunch>,
    step: StepTelemetry<'_>,
) {
    emit_for_step_with_usage(root, role, started_at, outcome, resolved, step, None);
}

/// [`emit_for_step`] with the usage the step's close already read
/// ([`read_step_usage`], #16734): the per-model usage spans reuse it rather
/// than read the stores a second time. `None` reads as [`emit_for_step`]
/// does.
pub(crate) fn emit_for_step_with_usage(
    root: &Path,
    role: &str,
    started_at: DateTime<Utc>,
    outcome: &RoleTickOutcome,
    resolved: Option<ResolvedLaunch>,
    step: StepTelemetry<'_>,
    usage: Option<StepUsageRead>,
) {
    emit_tick(
        root,
        role,
        started_at,
        outcome,
        resolved,
        None,
        None,
        Some(step),
        usage,
        PickInputs::Take,
    );
}

/// Whether a close takes the `pick.decision` inputs staged on its thread.
#[derive(Clone, Copy)]
enum PickInputs {
    /// They are this invocation's: its gate listings, lane plan and pick
    /// journal.
    Take,
    /// They belong to the tick this session ran inside, whose own close is
    /// still to come.
    Leave,
}

/// The `loom.failure_class` of a failed tick (#12028), `None` for any other
/// result. A launched tick reuses the class its `role_attempt` span closed
/// with (`trace.failure`, no second classifier); a tick refused before launch
/// uses the class its site noted; a failure with neither falls back to an
/// explicit `unclassified:*` label, never an absent attribute.
///
/// Derived once per tick in [`emit_tick`] for both of its records, so the
/// tick's `pick.decision` (#16179) carries the same value its
/// `role_tick.outcome` does.
pub(crate) fn failure_class_of(
    outcome: &RoleTickOutcome,
    trace: Option<&crate::observability::lifecycle::RoleTrace>,
    unlaunched: Option<&crate::observability::lifecycle::RoleFailure>,
    is_step: bool,
) -> Option<String> {
    use crate::observability::lifecycle::{UNCLASSIFIED_PRE_LAUNCH, UNCLASSIFIED_STEP};
    if !matches!(outcome, RoleTickOutcome::Failure(_)) {
        return None;
    }
    let class = trace
        .and_then(|t| t.failure.as_ref())
        .or(unlaunched)
        .map(|f| f.class().to_string());
    Some(class.unwrap_or_else(|| {
        if is_step {
            UNCLASSIFIED_STEP
        } else {
            UNCLASSIFIED_PRE_LAUNCH
        }
        .to_string()
    }))
}

#[allow(clippy::too_many_arguments)]
fn emit_tick(
    root: &Path,
    role: &str,
    started_at: DateTime<Utc>,
    outcome: &RoleTickOutcome,
    resolved: Option<ResolvedLaunch>,
    trace: Option<crate::observability::lifecycle::RoleTrace>,
    unlaunched: Option<crate::observability::lifecycle::RoleFailure>,
    step: Option<StepTelemetry<'_>>,
    usage: Option<StepUsageRead>,
    pick: PickInputs,
) {
    // #12028: the one class both records of a failed tick carry.
    let failure_class = failure_class_of(
        outcome,
        trace.as_ref(),
        step.as_ref()
            .and_then(|s| s.failure.as_ref())
            .or(unlaunched.as_ref()),
        step.is_some(),
    );
    // #10212: the gate listing this tick read, as a ranked `pick.decision`.
    if matches!(pick, PickInputs::Take) {
        crate::observability::pick_decision::emit_role_tick(
            root,
            role,
            started_at,
            outcome,
            trace.as_ref(),
            failure_class.clone(),
        );
    }
    let (result, detail) = classify(outcome);
    let (model, effort) = match &resolved {
        Some(resolved) => (Some(resolved.model.clone()), Some(resolved.effort.clone())),
        None => (None, None),
    };
    // #8599: a tick that never resolved a launch has no tier to report, and a
    // launch the preference list did not decide has none either — absent, not
    // a fabricated `0`, which would read as "chose the top tap".
    let prompt = resolved
        .as_ref()
        .and_then(|resolved| resolved.prompt.clone());
    // #14664/#16148: what the launch's own output said, when it launched one.
    let output = resolved
        .as_ref()
        .map_or_else(LaunchOutput::default, |resolved| resolved.output.clone());
    let preference = resolved.and_then(|resolved| resolved.preference);
    let role_draw = preference
        .as_ref()
        .and_then(|stamp| stamp.draw.as_deref().cloned());
    let step_context = step.as_ref().and_then(|s| s.trace_context);
    let step_runtime = step.as_ref().and_then(|s| s.runtime);
    emit_correlated(
        &RoleTickTelemetry {
            root: root.to_path_buf(),
            role: role.to_string(),
            started_at,
            ended_at: Utc::now(),
            result,
            model,
            effort,
            detail,
            gated_pool: outcome.gated_pool().map(str::to_string),
            failure_class,
            preference_tier: preference
                .as_ref()
                .and_then(|stamp| u32::try_from(stamp.tier).ok()),
            preference_tap: preference.map(|stamp| stamp.tap),
            role_draw,
            prompt,
            step_sweep_id: step.as_ref().map(|s| s.sweep_id.to_string()),
            stage: step.as_ref().map(|s| s.stage.to_string()),
            step_log: step.as_ref().map(|s| s.log_path.to_path_buf()),
            step_item: step.as_ref().map(|s| s.item),
            deferred_by: None,
            shard_owner: None,
            extras: TickExtras::of(trace.as_ref(), step.and_then(|s| s.step_outcome)),
        },
        trace,
        step_context,
        step_runtime,
        output,
        usage,
    );
}

/// Whether `head` — the leading bytes of a Claude Code session transcript —
/// shows that session being launched as `/loom:<role>`.
///
/// Matches the same `<command-name>` marker
/// [`crate::transcript_tokens::head_names_sweep_issue`] and
/// [`crate::activity::transcript_parse::attribute_role`] key on, so all three
/// agree about what a role session's transcript looks like. The comparison is
/// exact (after ASCII-lowercasing): `/loom:judge` must not match a
/// `/loom:judgement` command that does not exist today but might.
#[must_use]
pub fn head_names_role(head: &str, role: &str) -> bool {
    crate::transcript_tokens::extract_loom_invocation(head)
        .is_some_and(|(name, _)| name.eq_ignore_ascii_case(role))
}

/// Whether `path`'s mtime falls inside `[started_at - slack, ended_at + slack]`.
///
/// Unlike the sweep-side equivalent this is **fail-closed**: a file whose
/// mtime cannot be read is *rejected*. The sweep path can afford to fail open
/// because the issue number still gates the match; here the window is half
/// the key, so keeping an untimestampable file would let an arbitrarily old
/// session of the same role contribute to this tick's totals.
fn mtime_in_tick_window(path: &Path, started_at: DateTime<Utc>, ended_at: DateTime<Utc>) -> bool {
    let Ok(mtime) = std::fs::metadata(path).and_then(|m| m.modified()) else {
        return false;
    };
    let lo = std::time::SystemTime::from(started_at).checked_sub(ROLE_TICK_WINDOW_SLACK);
    let hi = std::time::SystemTime::from(ended_at).checked_add(ROLE_TICK_WINDOW_SLACK);
    lo.is_none_or(|lo| mtime >= lo) && hi.is_none_or(|hi| mtime <= hi)
}

/// Every transcript attributable to one tick: each `<uuid>.jsonl` session
/// under `projects_dir/<project slug>` whose head names `/loom:<role>` and
/// whose mtime is in the tick window, plus that session's subagent
/// transcripts (which carry no slash command of their own).
///
/// A step (#14406) also passes its `(number, is_pr)` item: several steps of one
/// role run concurrently on a busy host, so a role-and-window match alone would
/// fold a sibling step's session into this one. With an item, the session's
/// command must also name that item — an issue (`/loom:builder N`,
/// `champion --issue N`) or a PR (`/loom:judge N`, `champion --pr N`).
#[must_use]
fn attributed_transcripts(
    projects_dir: &Path,
    root: &Path,
    role: &str,
    item: Option<(u32, bool)>,
    started_at: DateTime<Utc>,
    ended_at: DateTime<Utc>,
) -> Vec<PathBuf> {
    let project = projects_dir.join(crate::transcript_tokens::project_slug(root));
    let Ok(entries) = std::fs::read_dir(&project) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "jsonl") {
            continue;
        }
        if !mtime_in_tick_window(&path, started_at, ended_at) {
            continue;
        }
        let Some(head) = crate::transcript_tokens::read_head(&path) else {
            continue;
        };
        if !head_names_role(&head, role) {
            continue;
        }
        let names_item = |(number, is_pr): (u32, bool)| {
            if is_pr {
                crate::transcript_tokens::head_names_pr_session(&head, number)
            } else {
                crate::transcript_tokens::head_names_issue_session(&head, number)
            }
        };
        if !item.is_none_or(names_item) {
            continue;
        }
        out.extend(crate::transcript_tokens::session_transcripts(&path));
    }
    out.sort();
    out.dedup();
    out
}

/// What one pass over a tick's transcripts measured.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TranscriptScan {
    /// Per-`(model, speed, service_tier)` token totals, in the deterministic
    /// tuple order [`ModelUsageTotals`] callers already expect.
    pub tokens_by_model: Vec<ModelUsageTotals>,
    /// Forge-mutating commands observed — `None` when this scan had no
    /// transcript to read them from at all.
    ///
    /// Optional for the same reason [`RoleTickActions`] is optional on the
    /// record itself: absent means "no scanner ran over an attributable
    /// transcript", a present zero means "a transcript was read and no such
    /// command appeared". A token source that answers `tokens_by_model`
    /// *without* a transcript — every source for which
    /// [`crate::usage_source::UsageSource::is_native_store`] is true
    /// — must leave this `None` rather than synthesize
    /// `RoleTickActions::default()`, which would publish an unmeasured tick as
    /// a genuine zero.
    pub actions: Option<RoleTickActions>,
}

/// Classify one shell command into the [`RoleTickActions`] buckets it
/// increments. A single command increments each bucket **at most once** even
/// if it chains several such invocations with `&&` — the counts are a lower
/// bound by construction (see [`RoleTickActions`]) and over-counting a
/// compound command would be a worse error than under-counting it.
fn tally_command(command: &str, actions: &mut RoleTickActions) {
    let has_label_flag = command.contains("--add-label") || command.contains("--remove-label");
    if has_label_flag && (command.contains("gh issue edit") || command.contains("gh pr edit")) {
        actions.issues_labeled = actions.issues_labeled.saturating_add(1);
    }
    if command.contains("gh issue comment")
        || command.contains("gh pr comment")
        || (command.contains("gh api") && command.contains("/comments"))
    {
        actions.comments_posted = actions.comments_posted.saturating_add(1);
    }
}

/// Whether `command` attempts a PR merge. An attempt is not a merge: it is
/// counted into `prs_merged` only once its `tool_result` confirms success
/// (see [`merge_result_confirms`]).
fn is_merge_command(command: &str) -> bool {
    command.contains("merge-pr.sh")
        || command.contains("gh pr merge")
        || (command.contains("gh api") && command.contains("/merge"))
}

/// Whether a merge command's `tool_result` shows a completed merge.
///
/// Keyed on a stable success line, never on exit status alone: `merge-pr.sh`
/// exits 0 for `--dry-run` and for "already merged" paths too. The lines are
/// `merge-pr.sh`'s terminal `success "PR #N merged successfully"`, `gh pr
/// merge`'s `Merged pull request`, and the merge API's `"merged": true`.
fn merge_result_confirms(block: &Value) -> bool {
    if block.get("is_error").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    let text = match block.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return false,
    };
    let text = text.to_ascii_lowercase();
    text.contains("merged successfully")
        || text.contains("merged pull request")
        || text.replace(' ', "").contains("\"merged\":true")
}

/// Whether a record's top-level `timestamp` falls in `[start, end)`. A record
/// with no parseable timestamp is **outside** (excluded: counting it would
/// re-count it in every later tick).
fn in_window(obj: &Value, window: (DateTime<Utc>, DateTime<Utc>)) -> bool {
    obj.get("timestamp")
        .and_then(Value::as_str)
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .is_some_and(|t| {
            let t = t.with_timezone(&Utc);
            t >= window.0 && t < window.1
        })
}

/// Fold one transcript record's `tool_use` blocks into `actions`.
///
/// A merge `tool_use` only registers its id in `pending_merges` (regardless of
/// window, since its result may land in a later one); `prs_merged` is
/// incremented when the matching `tool_result` confirms success, and only if
/// that result record is in the window (`in_win`).
fn tally_record_actions(
    obj: &Value,
    in_win: bool,
    pending_merges: &mut std::collections::HashSet<String>,
    actions: &mut RoleTickActions,
) {
    let container = obj.get("message").filter(|m| m.is_object()).unwrap_or(obj);
    let Some(content) = container.get("content").and_then(Value::as_array) else {
        return;
    };
    for block in content {
        if block.get("type").and_then(Value::as_str) == Some("tool_result") {
            let id = block.get("tool_use_id").and_then(Value::as_str);
            if id.is_some_and(|id| pending_merges.remove(id))
                && in_win
                && merge_result_confirms(block)
            {
                actions.prs_merged = actions.prs_merged.saturating_add(1);
            }
            continue;
        }
        if block.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }
        let Some(command) = block
            .get("input")
            .and_then(|i| i.get("command"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if is_merge_command(command) {
            if let Some(id) = block.get("id").and_then(Value::as_str) {
                pending_merges.insert(id.to_string());
            }
        }
        if in_win {
            tally_command(command, actions);
        }
    }
}

/// One pass over `transcripts`, folding both token usage and forge actions.
///
/// Deliberately a single pass: the role-tick emit path runs on every tick
/// (~59/hour per registered root), so reading each file twice — once for
/// tokens, once for actions — would double a per-tick I/O cost that is
/// already the most expensive thing this module does. Both folds reuse the
/// exact record decoders their single-purpose counterparts use
/// ([`crate::script_helpers::transcript_usage::usage_from_record`]), so the
/// token numbers here cannot drift from `sweep.outcome`'s.
///
/// Only records whose top-level `timestamp` lies in `[started_at, ended_at)`
/// contribute (actions and tokens alike): a transcript still being appended to
/// is selected by mtime in the next tick's window too, and without this filter
/// it would be re-counted from line 1. Records with no parseable timestamp
/// are excluded from both.
#[must_use]
pub fn scan_transcripts(
    transcripts: &[PathBuf],
    started_at: DateTime<Utc>,
    ended_at: DateTime<Utc>,
) -> Option<TranscriptScan> {
    use std::collections::BTreeMap;

    let mut totals: BTreeMap<(String, String, String), ModelUsageTotals> = BTreeMap::new();
    let mut actions = RoleTickActions::default();
    let mut read_any = false;
    // One fold across every transcript: deduped on `message.id` per scan, not
    // per file (#8186, #9303, #9315).
    let mut fold = crate::script_helpers::transcript_usage::UsageFold::default();
    let window = (started_at, ended_at);
    let mut pending_merges = std::collections::HashSet::new();

    for path in transcripts {
        if std::fs::metadata(path)
            .is_ok_and(|m| m.len() > crate::transcript_tokens::MAX_TRANSCRIPT_BYTES)
        {
            log::warn!("role_tick_telemetry: skipping oversized transcript {}", path.display());
            continue;
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        read_any = true;
        for raw in text.lines() {
            let raw = raw.trim();
            if raw.is_empty() {
                continue;
            }
            let Ok(obj) = serde_json::from_str::<Value>(raw) else {
                continue;
            };
            let in_win = in_window(&obj, window);
            tally_record_actions(&obj, in_win, &mut pending_merges, &mut actions);
            if !in_win {
                continue;
            }
            if let Some(rec) = crate::script_helpers::transcript_usage::usage_from_record(&obj) {
                fold.add(rec);
            }
        }
    }
    crate::script_helpers::transcript_usage::merge_rows(&mut totals, fold.rows());

    // `None` — never a zeroed scan — when no transcript was readable at all.
    // That is the difference between "this tick did nothing observable" and
    // "nothing about this tick was observable", which the record's optional
    // fields exist to preserve.
    // `actions` is `Some` on this path by construction: reaching here means at
    // least one transcript was read, so a zero count is an *observation*.
    read_any.then_some(TranscriptScan {
        tokens_by_model: totals.into_values().collect(),
        actions: Some(actions),
    })
}

/// The distinct model ids in a token breakdown, sorted and deduped — the same
/// derivation `sweep.outcome`'s `models_used` uses
/// (`sweep_registry::outcome_journal::models_used_from`), kept independent
/// only because that one is `pub(crate)` to its own module tree.
#[must_use]
fn models_used_from(rows: &[ModelUsageTotals]) -> Option<Vec<String>> {
    let mut models: Vec<String> = rows.iter().map(|r| r.model.clone()).collect();
    models.sort_unstable();
    models.dedup();
    (!models.is_empty()).then_some(models)
}

/// Resolve `(repo, visibility)` for a workspace root.
///
/// The slug comes from the checkout's own `origin` remote — a local `git`
/// call, never a forge round trip — falling back to the root's path exactly
/// the way `sweep.outcome`'s own construction site falls back. The visibility
/// tag is the 1h-TTL memoized probe, so a busy host pays at most one `gh`
/// call (a conditional read, usually a free `304`) per repo per hour for it
/// regardless of tick rate, and any
/// probe failure resolves to [`RepoVisibility::Private`].
#[must_use]
fn resolve_repo(root: &Path) -> (String, RepoVisibility) {
    match crate::release_resolve::host::repo_slug(root) {
        Some(slug) => {
            let visibility = crate::telemetry::visibility::derive_visibility(&slug);
            (slug, visibility)
        }
        None => (root.display().to_string(), RepoVisibility::Private),
    }
}

/// Build the `role_tick.outcome` record for one tick, given an already-run
/// transcript `scan` (`None` when nothing was attributable).
///
/// Split out from [`emit`] so every field-population rule — above all the
/// omit-rather-than-zero ones — is testable without a filesystem, a git
/// checkout, or a forge probe.
#[must_use]
pub fn build_record(
    tick: &RoleTickTelemetry,
    repo: String,
    visibility: RepoVisibility,
    scan: Option<TranscriptScan>,
) -> RoleTickOutcomeRecord {
    // A pre-spawn skip never launched a session, so it has no transcript to
    // find. Refusing to even look keeps a *neighbouring* tick's transcript
    // (same role, same root, overlapping slack window) from being attributed
    // to a tick that provably consumed nothing.
    let scan = if tick.result.spawned() { scan } else { None };
    let (tokens_by_model, actions) = match scan {
        Some(scan) => {
            let tokens = (!scan.tokens_by_model.is_empty()).then_some(scan.tokens_by_model);
            // A scan that measured tokens without reading a transcript carries
            // `actions: None`, and that absence propagates verbatim — never
            // rewritten into a zeroed `RoleTickActions` (see the field's doc
            // comment and [`RoleTickActions`]'s own).
            (tokens, scan.actions)
        }
        None => (None, None),
    };
    let models_used = tokens_by_model.as_deref().and_then(models_used_from);
    RoleTickOutcomeRecord {
        repo,
        visibility,
        role: tick.role.clone(),
        started_at: tick.started_at,
        duration_sec: (tick.ended_at - tick.started_at).num_seconds().max(0),
        result: tick.result,
        model: tick.model.clone().filter(|m| !m.is_empty()),
        effort: tick.effort.clone().filter(|e| !e.is_empty()),
        detail: tick.detail.clone().filter(|d| !d.is_empty()),
        gated_pool: tick.gated_pool.clone().filter(|p| !p.is_empty()),
        failure_class: tick
            .failure_class
            .clone()
            .filter(|c| !c.is_empty() && matches!(tick.result, RoleTickResult::Failure)),
        preference_tier: tick.preference_tier,
        preference_tap: tick.preference_tap.clone().filter(|t| !t.is_empty()),
        role_draw: tick.role_draw.clone(),
        prompt: tick.prompt.clone(),
        // Populated by `emit` via `apply_runtime_attribution` (Issue #8507):
        // that resolution needs a filesystem read this function deliberately
        // stays free of (see the doc comment above).
        runtime: None,
        provider: None,
        profile: None,
        tokens_by_model,
        models_used,
        actions,
        source: tick
            .step_sweep_id
            .as_ref()
            .map(|_| crate::telemetry::ROLE_TICK_SOURCE_STEP.to_string()),
        sweep_id: tick.step_sweep_id.clone(),
        stage: tick.stage.clone().filter(|s| !s.is_empty()),
        issue: tick.step_item.filter(|(_, is_pr)| !is_pr).map(|(n, _)| n),
        pr_number: tick.step_item.filter(|(_, is_pr)| *is_pr).map(|(n, _)| n),
        deferred_by: tick.deferred_by.clone().filter(|d| !d.is_empty()),
        shard_owner: tick.shard_owner.clone().filter(|s| !s.is_empty()),
        found_work: tick.extras.found_work,
        noop_reason: tick.extras.noop_reason.clone().filter(|s| !s.is_empty()),
        verdicts: tick.extras.verdicts.clone(),
        step_class: tick.extras.step_class.clone().filter(|s| !s.is_empty()),
        step_reason: tick.extras.step_reason.clone().filter(|s| !s.is_empty()),
    }
}

/// Copy a resolved [`crate::launch_record::RuntimeAttribution`] onto an
/// already-built record (Issue #8507). Split out of [`build_record`] so that
/// function stays filesystem-free and independently testable — see its doc
/// comment.
fn apply_runtime_attribution(
    mut record: RoleTickOutcomeRecord,
    attribution: Option<crate::launch_record::RuntimeAttribution>,
) -> RoleTickOutcomeRecord {
    if let Some(attribution) = attribution {
        record.runtime = Some(attribution.runtime);
        record.provider = attribution.provider;
        record.profile = attribution.profile;
    }
    record
}

/// Why a spawned tick's usage read produced no row, when the reader itself
/// named no reason (#15911).
///
/// Before this the close pass journalled a `usage_missing` span only for a
/// reason the reader volunteered, so a Claude transcript that was read and
/// held no token row in the window, and a read that found nothing attributable
/// at all, both left neither a `loom.runtime.usage` nor a
/// `loom.runtime.usage_missing` span — a run whose usage was unknown looked
/// exactly like one that was never read. A reader's own reason (a store that
/// could not be opened, a session the store does not hold) always wins over
/// these; they only name what it left unnamed. `None` when `scan` holds a row.
fn unnamed_missing(scan: Option<&TranscriptScan>, no_step_log: bool) -> Option<UsageMissing> {
    match scan {
        Some(scan) if !scan.tokens_by_model.is_empty() => None,
        // Something was read, and it recorded no tokens.
        Some(_) => Some(UsageMissing::NoUsageTokens),
        None if no_step_log => Some(UsageMissing::NoStepLog),
        // Nothing attributable was read at all.
        None => Some(UsageMissing::NoAttributableUsage),
    }
}

/// The execution a no-trace warning names (#15911): a step's sweep id, else
/// the tick's own start instant — a role tick that opened no span has no
/// execution id to offer, so this line is its only record.
fn untraced_label(tick: &RoleTickTelemetry) -> String {
    match tick.step_sweep_id.as_deref() {
        Some(sweep_id) => format!("sweep_id={sweep_id}"),
        None => format!("started_at={}", tick.started_at.to_rfc3339()),
    }
}

/// What a step's local usage read found (#16734), shared by the `loom.sweep`
/// failure close and the step capture's per-model usage spans: the close
/// reads it once and hands it to the detached capture, which reuses it
/// rather than reading the stores a second time.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct StepUsageRead {
    pub(crate) runtime_name: Option<String>,
    pub(crate) rows: Option<Vec<ModelUsageTotals>>,
    pub(crate) missing_reason: Option<UsageMissing>,
}

impl StepUsageRead {
    fn missing(runtime_name: Option<String>, reason: UsageMissing) -> Self {
        Self {
            runtime_name,
            rows: None,
            missing_reason: Some(reason),
        }
    }

    fn of(
        runtime_name: Option<String>,
        usage: Result<Vec<ModelUsageTotals>, UsageMissing>,
    ) -> Self {
        match usage {
            Ok(rows) if !rows.is_empty() => Self {
                runtime_name,
                rows: Some(rows),
                missing_reason: None,
            },
            Ok(_) => Self::missing(runtime_name, UsageMissing::NoUsageTokens),
            Err(reason) => Self::missing(runtime_name, reason),
        }
    }

    /// The `(scan, missing_reason)` pair the role-tick emit journals usage
    /// spans from.
    fn into_scan(self) -> (Option<TranscriptScan>, Option<UsageMissing>) {
        (
            self.rows.map(|tokens_by_model| TranscriptScan {
                tokens_by_model,
                actions: None,
            }),
            self.missing_reason,
        )
    }
}

/// Read one finished step's token usage (#16734) from its own dispatch
/// `section` — the step log from this dispatch's header to the next one,
/// `None` when the log or the header could not be read — so a per-item log
/// reused across retries never lends one attempt's runtime, session ids or
/// counters to another. Launch-stream runtimes (Agy, Pi) are counted off the
/// section itself; id-keyed native stores (OpenCode, Codex) are looked up
/// by the section's own session ids.
///
/// `None` for a Claude step: its usage needs a walk of the transcript store,
/// which never runs under the registry lock (see `step_spawn::capture`), so
/// the detached capture reads it, once, as it always has.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub(crate) fn read_step_usage(
    root: &Path,
    item: (u32, bool),
    sweep_id: &str,
    log_path: &Path,
    section: Option<&str>,
    window: (DateTime<Utc>, DateTime<Utc>),
    step_runtime: Option<&str>,
) -> Option<StepUsageRead> {
    let runtime_attribution = section.and_then(|section| {
        crate::launch_record::parse_launch_runtime_after(section, &format!("sweep_id={sweep_id}"))
    });
    let runtime_name = match section {
        Some(section) => crate::usage_source::usage_runtime_fallback(
            runtime_attribution.as_ref().map(|r| r.runtime.as_str()),
            section,
        )
        .or_else(|| step_runtime.map(str::to_owned)),
        None => step_runtime.map(str::to_owned),
    };
    let source = crate::usage_source::UsageSource::for_runtime(runtime_name.as_deref());
    if !source.is_native_store() {
        return None;
    }
    let Some(section) = section else {
        return Some(StepUsageRead::missing(runtime_name, UsageMissing::NoStepLog));
    };
    let usage = match source {
        crate::usage_source::UsageSource::AgyLaunchStream => {
            crate::agy_usage::results_in_stream(section)
                .and_then(crate::agy_usage::fold_launches)
                .ok_or(UsageMissing::NoAttributableUsage)
        }
        crate::usage_source::UsageSource::PiLaunchStream => crate::pi_usage::fold_messages(
            crate::pi_usage::messages_in_stream(section, Some(window)),
        )
        .ok_or(UsageMissing::NoAttributableUsage),
        _ => crate::usage_source::native_close_usage(
            runtime_name.as_deref(),
            root,
            Some(item),
            log_path,
            Some(window),
            &crate::usage_source::native_session_ids(section),
            crate::usage_source::SessionEvidence::of(Some(section)),
        ),
    };
    Some(StepUsageRead::of(runtime_name, usage))
}

/// #16938: one `loom.runtime.finish` span per OpenCode session a step's own
/// dispatch region names — its final assistant message's finish reason and
/// reasoning tokens, and what its text said about the outcome line — under
/// the step's root, so a `no-outcome-line` close splits by cause from the
/// trace alone. A step on any other runtime, a role tick (which reads its own
/// invocation, not a dispatch region) or a step whose own log could not be
/// read journals nothing. With no resolvable trace there is nowhere to hang
/// the spans, so the daemon warns, naming the run.
fn journal_step_finish(
    tick: &RoleTickTelemetry,
    step_log: Option<&(String, String)>,
    source: crate::usage_source::UsageSource,
    runtime: Option<&str>,
    trace: Option<&crate::observability::lifecycle::RoleTrace>,
) {
    if source != crate::usage_source::UsageSource::OpenCodeSessionDb {
        return;
    }
    let Some((_, region)) = step_log else {
        return;
    };
    // The step's own outcome-line test: its role name and item, as
    // `capture::read_outcome_line` matches a line against them. A Champion
    // step writes `CHAMPION-STEP` and never a `LOOM_STEP_OUTCOME` line, so
    // it is asked nothing about one.
    let outcome = tick
        .step_item
        .filter(|_| tick.role != "champion")
        .map(|(item, _)| (tick.role.as_str(), item));
    let attempts = crate::opencode_finish::attempts(region, outcome);
    if attempts.is_empty() {
        return;
    }
    match trace {
        Some(trace) => crate::opencode_finish::journal_step(
            &tick.root,
            trace,
            &tick.role,
            tick.ended_at,
            runtime,
            &attempts,
        ),
        None => log::warn!(
            "role_tick_telemetry: {} {} named {} OpenCode session(s) and the run has no \
             resolvable trace to journal their finish spans on (#16938)",
            tick.role,
            untraced_label(tick),
            attempts.len()
        ),
    }
}

/// Append one `role_tick.outcome` envelope for `tick` to the role-tick
/// journal under its workspace root.
///
/// **Blocking** (filesystem reads, one local `git`, possibly one memoized
/// `gh`) — call it from a blocking context, never from the async tick loop
/// directly. Best-effort by contract, exactly like
/// `append_outcome_telemetry_journal`: any failure is logged and swallowed,
/// because a telemetry write must never change whether a role keeps ticking.
pub fn emit(tick: &RoleTickTelemetry) {
    emit_correlated(tick, None, None, None, LaunchOutput::default(), None);
}

fn emit_correlated(
    tick: &RoleTickTelemetry,
    trace: Option<crate::observability::lifecycle::RoleTrace>,
    step_context: Option<&TraceContext>,
    step_runtime: Option<&str>,
    output: LaunchOutput,
    usage: Option<StepUsageRead>,
) {
    let (repo, visibility) = resolve_repo(&tick.root);
    // #14048: a step's launch facts live in ITS OWN per-item log
    // (`step-<role>-<item>.log`), never in the per-role log a role tick reads
    // — a step does not write the latter, so reading it would either find
    // nothing (a builder step; no role tick of that role exists) or, worse,
    // attribute the last role tick's launch of the same role to this step (a
    // judge step). Read the step log once here — whole contents for the
    // anchored launch parser, and the region after this dispatch's
    // `sweep_id=<id>` header for the resolved-runtime marker and the native
    // session ids (a per-item log is reused across dispatches; an unanchored
    // "last line" read would attribute an earlier run's). `None` on an
    // unreadable log or a missing header. The registry's launch runtime is
    // still available as a fallback, but session ids require the dispatch log.
    let step_log = tick
        .result
        .spawned()
        .then(|| {
            let log_path = tick.step_log.as_deref()?;
            let contents = std::fs::read_to_string(log_path).ok()?;
            let sweep_id = tick.step_sweep_id.as_deref()?;
            let region = crate::api_keys_pool::ingest::region_after(
                &contents,
                &format!("sweep_id={sweep_id}"),
            )?
            .to_string();
            Some((contents, region))
        })
        .flatten();
    // Issue #8507: the tick's own runtime/provider/profile, read once and
    // reused both for the record's top-level fields (below, via
    // `apply_runtime_attribution`) and to pick the token-usage SOURCE for a
    // non-Claude runtime — never looked up on a tick that did not spawn.
    let runtime_attribution = tick
        .result
        .spawned()
        .then(|| match &step_log {
            // #14048: a step's `# LOOM_LAUNCH` record, anchored to its own
            // dispatch header the same way `sweep_registry`'s outcome journal
            // anchors a sweep's.
            Some((contents, _)) => crate::launch_record::parse_launch_runtime_after(
                contents,
                &format!("sweep_id={}", tick.step_sweep_id.as_deref().unwrap_or_default()),
            ),
            // A step whose own log is unreadable stays ABSENT (AC2): the
            // per-role log belongs to a different launch.
            None if tick.step_log.is_some() => None,
            // Issue #16307: a role tick's record is its OWN invocation's — the
            // one `LaunchOutput` read back off the bytes the tick appended
            // after its header — never the per-role log's last record. That
            // log is append-only across the role's every invocation, and a
            // Claude/Codex tick (a legacy adapter, no record of its own) used
            // to inherit the last native tick's `runtime=opencode` and profile.
            None => output.launch.clone(),
        })
        .flatten();
    // Issue #8594: a legacy-adapter runtime that keeps a usage store of its own
    // (Codex) writes no `# LOOM_LAUNCH` record, so its runtime id comes from
    // the `# LOOM_RUNTIME_RESOLVED` marker every runtime writes. Resolves to
    // `None` for `claude`, so a Claude tick's record stays byte-identical; the
    // record's own `runtime`/`provider`/`profile` fields are unaffected either
    // way (they stay launch-record-sourced, via `apply_runtime_attribution`).
    // #14048: a step reads the marker out of its own log's dispatch region,
    // never the per-role log. #16307: so does a role tick — out of its own
    // invocation's lines, for the same reason its launch record does.
    let role_log =
        crate::role_runner::role_log_path(&tick.root.join(".loom").join("logs"), &tick.role);
    let usage_runtime_name = tick
        .result
        .spawned()
        .then(|| match &step_log {
            Some((_, region)) => crate::usage_source::usage_runtime_fallback(
                runtime_attribution.as_ref().map(|r| r.runtime.as_str()),
                region,
            )
            .or_else(|| step_runtime.map(str::to_owned)),
            // A step never reads the role runner's log.
            None if tick.step_log.is_some() => step_runtime.map(str::to_owned),
            None => crate::usage_source::resolved_usage_runtime(
                runtime_attribution.as_ref().map(|r| r.runtime.as_str()),
                output.resolved_runtime.clone(),
            ),
        })
        .flatten();
    let source = crate::usage_source::UsageSource::for_runtime(usage_runtime_name.as_deref());
    // Steps retain their dispatch-region parser. Role ticks have a single
    // launch whose own output the runner read back (#14664's Codex banner,
    // #16148's OpenCode ids and the evidence of a session at all).
    let (session_ids, evidence) = match step_log.as_ref() {
        Some((_, region)) => (
            crate::usage_source::native_session_ids(region),
            crate::usage_source::SessionEvidence::of(Some(region)),
        ),
        None if tick.step_log.is_none() => (output.session_ids(), output.evidence),
        None => (
            crate::usage_source::NativeSessionIds::default(),
            crate::usage_source::SessionEvidence::Unknown,
        ),
    };
    let no_step_log = tick.step_log.is_some() && step_log.is_none();
    let capture_usage = || {
        // #16734: the step's close already read this dispatch's usage; the
        // usage spans carry that one read.
        if let Some(read) = usage {
            return read.into_scan();
        }
        if source.is_native_store() {
            if no_step_log {
                return (None, Some(UsageMissing::NoStepLog));
            }
            let log = tick.step_log.as_deref().unwrap_or(&role_log);
            let usage = match (tick.step_log.as_ref(), source) {
                (None, UsageSource::AgyLaunchStream | UsageSource::PiLaunchStream) => output
                    .stream_usage
                    .as_ref()
                    .ok_or(UsageMissing::StoreUnreadable)
                    .and_then(|stream| stream.rows(tick.started_at, tick.ended_at)),
                _ => crate::usage_source::native_close_usage(
                    usage_runtime_name.as_deref(),
                    &tick.root,
                    tick.step_item,
                    log,
                    Some((tick.started_at, tick.ended_at)),
                    &session_ids,
                    evidence,
                ),
            };
            return match usage {
                // Native stores expose model totals, not Claude actions. No
                // reader returns an empty row set (#15911), but a spawned run
                // that read one still says so rather than journal nothing.
                Ok(tokens_by_model) if !tokens_by_model.is_empty() => (
                    Some(TranscriptScan {
                        tokens_by_model,
                        actions: None,
                    }),
                    None,
                ),
                Ok(_) => (None, Some(UsageMissing::NoUsageTokens)),
                Err(reason) => (None, Some(reason)),
            };
        }
        let scan = crate::transcript_tokens::claude_projects_dir().and_then(|projects_dir| {
            let transcripts = attributed_transcripts(
                &projects_dir,
                &tick.root,
                &tick.role,
                tick.step_item,
                tick.started_at,
                tick.ended_at,
            );
            scan_transcripts(&transcripts, tick.started_at, tick.ended_at)
        });
        let missing = unnamed_missing(scan.as_ref(), no_step_log);
        (scan, missing)
    };
    let (scan, missing_reason) = tick
        .result
        .spawned()
        .then(capture_usage)
        .unwrap_or_default();
    // #10749: how the tick was billed — read once, stamped on the usage spans. A launch record's own class wins; otherwise a
    // Claude/Codex tick is classified by runtime (and a metered backstop tap).
    // #16403: that tap is the launch's OWN — read off the same region its
    // launch record and resolved-runtime marker are, never the per-role log's
    // last marker, which a static-path launch that followed a metered-backstop
    // tick would otherwise inherit. A step whose own log is unreadable is not
    // metered as far as its own lines say; the per-role log is not consulted.
    let llm_billing = tick.result.spawned().then(|| {
        tick_llm_billing(
            runtime_attribution.as_ref(),
            usage_runtime_name.as_deref(),
            tick.preference_tap.as_deref(),
            match &step_log {
                Some((_, region)) => region_records_metered_backstop(region),
                None if tick.step_log.is_some() => false,
                None => output.metered_backstop,
            },
        )
    });
    // #9303: the tick's per-model usage, kept for its usage spans below.
    let tokens_by_model = scan
        .as_ref()
        .map(|scan| scan.tokens_by_model.clone())
        .filter(|rows| !rows.is_empty());
    // #14406: a step has no `RoleTrace` of a tick's kind — its root is the
    // `loom.sweep` span the spawn opened under its own sweep id — but its usage
    // belongs on that root exactly as a tick's does. Without this every
    // step-dispatched Builder/Judge/Curator/Doctor spent tokens and journalled
    // no `loom.runtime.usage` span.
    let usage_trace = trace.clone().or_else(|| step_trace(tick, step_context));
    let record = build_record(tick, repo, visibility, scan);
    let record = apply_runtime_attribution(record, runtime_attribution);
    let path = crate::sweep_outcomes::default_role_tick_telemetry_path(&tick.root);
    let mut envelope = TelemetryEnvelope::new(
        crate::sweep_registry::host_identity(),
        TelemetryRecord::RoleTickOutcome(record),
    );
    // #15911: a step's record joins its own trace too. The context rides the
    // envelope whether or not usage was measured, so an exported
    // `role_tick.outcome` with tokens is never an orphan a trace-first reader
    // cannot see.
    envelope.trace_context = usage_trace.as_ref().map(|t| t.context.clone());
    if let Err(e) = crate::sweep_outcomes::append_role_tick_telemetry(&path, &envelope) {
        log::warn!(
            "role_tick_telemetry: failed to append {} tick record for {} at {}: {e} — \
             best-effort, never fatal to the tick (#8056)",
            tick.role,
            tick.root.display(),
            path.display()
        );
    }
    // #11858: the record also goes to SigNoz, joined to the tick's trace, so
    // a tick that never spawned (pool exhausted, runtime rejected, queue
    // empty) is visible there. The journal above stays the local copy.
    export(&envelope);
    match (&usage_trace, &tokens_by_model, missing_reason) {
        (Some(trace), Some(rows), _) => {
            usage::journal_execution(
                &tick.root,
                trace,
                &tick.role,
                tick.ended_at,
                usage::span_runtime(usage_runtime_name.as_deref(), source),
                llm_billing.as_ref(),
                rows,
            );
        }
        // #14566: say why the same usage read found nothing. An absent log
        // keeps the runtime known at launch without guessing a Claude runtime.
        (Some(trace), None, Some(reason)) => {
            let runtime = if reason == UsageMissing::NoStepLog {
                usage_runtime_name.as_deref()
            } else {
                usage::span_runtime(usage_runtime_name.as_deref(), source)
            };
            usage::journal_missing(&tick.root, trace, &tick.role, tick.ended_at, runtime, reason);
        }
        // #15911: with no resolvable trace there is nowhere to hang a span,
        // so the daemon says what it could not write, naming the run.
        (None, _, Some(reason)) => log::warn!(
            "role_tick_telemetry: {} {} usage is missing ({}) and the run has no resolvable \
             trace to say so on (#14566, #15911)",
            tick.role,
            untraced_label(tick),
            reason.as_str()
        ),
        (None, Some(rows), None) => log::warn!(
            "role_tick_telemetry: {} {} measured usage for {} model(s) and the run has no \
             resolvable trace to journal it on (#15911); the outcome record still carries it",
            tick.role,
            untraced_label(tick),
            rows.len()
        ),
        (_, None, None) => {}
    }
    // #16938: an OpenCode step's sessions, each with its final assistant
    // message, under the step's root — independent of whether usage was read.
    journal_step_finish(
        tick,
        step_log.as_ref(),
        source,
        usage_runtime_name.as_deref(),
        usage_trace.as_ref(),
    );
    // #9231: the tick's terminal transition, mirroring
    // `runtime_usage::finish_sweep` — the usage spans above, then the close of
    // the join entry `lifecycle::role_invocation` opened at dispatch.
    // Unconditional on usage being known: an entry left open because the tick
    // spent nothing would keep matching every later session of this role for
    // the full `RETAIN_OPEN_HOURS` window, which is exactly the ambiguity
    // #9013 item 3 bounded for sweeps.
    if let Some(trace) = &trace {
        crate::observability::runtime_usage::join::close(
            &tick.root,
            &trace.execution,
            tick.ended_at,
        );
    }
}

/// Use the context retained at close even if backfill has since retired the
/// sidecar. A close without a context can still use a surviving sidecar.
fn step_trace(
    tick: &RoleTickTelemetry,
    closed_context: Option<&TraceContext>,
) -> Option<crate::observability::lifecycle::RoleTrace> {
    let execution = tick.step_sweep_id.as_deref()?;
    let context = closed_context.cloned().or_else(|| {
        use crate::telemetry::trace::store::TraceStore;
        let store = TraceStore::new(&tick.root);
        TraceStore::load(&store.path(&tick.root, execution))
            .ok()
            .map(|saved| saved.context)
    })?;
    Some(crate::observability::lifecycle::RoleTrace {
        context,
        execution: execution.to_string(),
        started_at: tick.started_at,
        failure: None,
        judge: None,
    })
}

/// Offer a `role_tick.outcome` envelope to the OTLP exporters (#11858). A
/// no-op with no OTLP exporter; the record's mapping exports no free-form
/// `detail`.
fn export(envelope: &TelemetryEnvelope) {
    if crate::observability::ops::records_exported() {
        crate::observability::ops::emit_record_in(
            exportable(envelope.record.clone()),
            envelope.trace_context.clone(),
        );
    }
}

/// The exported copy of a record: a repo that is not a forge `owner/repo`
/// (the local journal's path fallback) reads `repo_unresolved`, so no local
/// path reaches the wire (#9442).
fn exportable(mut record: TelemetryRecord) -> TelemetryRecord {
    if let TelemetryRecord::RoleTickOutcome(r) = &mut record {
        if !crate::forge_slug::valid_slug(&r.repo) {
            r.repo = crate::observability::pick_decision::REPO_UNRESOLVED.to_string();
        }
    }
    record
}

/// Whether one launch's own lines record a metered-backstop slot
/// (`backstop=`, #8555) — the launch fell through to a governed metered tap.
///
/// `region` is the launch's own lines and nothing else: the bytes a role
/// invocation appended after its header ([`LaunchOutput`]), or a step's own
/// dispatch region (#14048). Never the per-role log, which is append-only
/// across every invocation of the role — its last marker is this launch's
/// only when the launch wrote one, and a static-path launch writes none, so
/// the whole log's was an earlier tick's (#16403).
///
/// The marker is matched anchored at the start of a line (leading whitespace
/// tolerated), like the sibling readers in `sweep_registry/crash_signals.rs`:
/// a transcript line that merely *quotes* the marker mid-line (an agent
/// echoing it, a `grep` result) is not one the launch wrote, and must not bill
/// the tick `api` (#16422).
fn region_records_metered_backstop(region: &str) -> bool {
    let marker = crate::runtime_preference::PREFERENCE_LOG_MARKER.trim_end();
    region
        .lines()
        .rev()
        .find(|line| line.trim_start().starts_with(marker))
        .is_some_and(|line| line.contains(" backstop="))
}

/// The billing class of one spawned role tick (#10749). Never a guess: a
/// runtime this cannot classify is reported `unknown`.
///
/// `metered_backstop` is whether the launch's OWN lines recorded a
/// `backstop=` preference marker ([`region_records_metered_backstop`]) —
/// decided by the caller, which alone knows whether the launch is a role
/// tick's invocation or a step's dispatch, and so which region is its own.
fn tick_llm_billing(
    attribution: Option<&crate::launch_record::RuntimeAttribution>,
    usage_runtime: Option<&str>,
    preference_tap: Option<&str>,
    metered_backstop: bool,
) -> crate::observability::llm_billing::LlmBilling {
    use crate::observability::llm_billing::LlmBilling;
    if let Some(attribution) = attribution {
        if let Some(billing) = attribution.llm_billing.as_deref().and_then(|b| {
            LlmBilling::parse(
                b,
                attribution.llm_credential_kind.as_deref(),
                attribution.profile.as_deref(),
            )
        }) {
            return billing;
        }
    }
    let profile = attribution.and_then(|a| a.profile.clone()).or_else(|| {
        preference_tap
            .and_then(|tap| tap.split_once(':'))
            .map(|(_, p)| p.to_string())
    });
    // No launch record and no resolved-runtime marker is a Claude tick.
    let runtime = attribution
        .map(|a| a.runtime.as_str())
        .or(usage_runtime)
        .unwrap_or("claude");
    LlmBilling::for_runtime(runtime, profile.as_deref(), metered_backstop)
}

/// A [`RoleTickResult`]'s serialized name (`success`, `failure`, …) — the
/// `loom.result` the tick's own root span carries.
#[must_use]
pub fn result_label(result: RoleTickResult) -> String {
    serde_json::to_value(result)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

pub mod deferred;
pub mod prompt_tree;
pub mod usage;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
