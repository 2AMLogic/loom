use super::{SpanId, TraceContext};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub type TraceAttributes = BTreeMap<String, String>;

/// Fixed names prevent payload text or issue numbers becoming operation names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpanName {
    #[serde(rename = "loom.sweep")]
    Sweep,
    #[serde(rename = "loom.phase")]
    Phase,
    #[serde(rename = "loom.role_attempt")]
    RoleAttempt,
    #[serde(rename = "loom.runtime.preflight")]
    RuntimePreflight,
    #[serde(rename = "loom.runtime.run")]
    RuntimeRun,
    #[serde(rename = "loom.tool")]
    Tool,
    /// One GitHub Actions workflow run (Issue #8824) — the root of a CI trace.
    #[serde(rename = "loom.ci.run")]
    CiRun,
    /// One job of a GitHub Actions run, parented to its [`Self::CiRun`] span.
    #[serde(rename = "loom.ci.job")]
    CiJob,
    /// One step of a GitHub Actions job (Issue #9089), parented to its
    /// [`Self::CiJob`] span. Derived from the `steps[]` array of the jobs
    /// listing the poller already fetches — no extra API call.
    #[serde(rename = "loom.ci.step")]
    CiStep,
    /// One shell test suite of a sharded job (Issue #9089), parented to its
    /// [`Self::CiJob`] span. Built from the timings artifact
    /// `run-ci-suites.sh` uploads — the only surface that carries per-suite
    /// durations out of a finished runner.
    #[serde(rename = "loom.ci.suite")]
    CiSuite,
    /// One test of a `nextest-partition` leg (Issue #9456), parented to its
    /// [`Self::CiJob`] span. Built from the JUnit XML
    /// `.config/nextest.toml`'s `ci` profile writes and `ci.yml` uploads —
    /// the only surface that carries per-test durations out of a finished
    /// runner. Emitted for the leg's slow tail only, never one span per test.
    /// Retired with the CI telemetry poller (#17199): no in-repo producer
    /// emits it; the variant stays so older journals still deserialize.
    #[serde(rename = "loom.ci.test")]
    CiTest,
    /// One work-finder tick (Issue #8860) — its own root trace per tick.
    #[serde(rename = "loom.dispatch.tick")]
    DispatchTick,
    /// One execution's exact token usage (Issue #8908): a late child of its
    /// `loom.runtime.run` span, journalled once usage is known.
    #[serde(rename = "loom.runtime.usage")]
    RuntimeUsage,
    /// A run whose usage could not be read (Issue #14566): no counters, only
    /// `loom.usage.missing_reason`, so the gap is countable.
    #[serde(rename = "loom.runtime.usage_missing")]
    RuntimeUsageMissing,
    /// One OpenCode session's final assistant message in a step (Issue
    /// #16938): its finish reason and reasoning tokens, one span per session
    /// the launch named, a late child of the step's `loom.sweep` root.
    #[serde(rename = "loom.runtime.finish")]
    RuntimeFinish,
    /// One pool dispatch hold, from arming to clearing (Issue #8931) — its own
    /// root trace.
    #[serde(rename = "loom.pool.hold")]
    PoolHold,
    /// One work-finder `dispatch()` attempt (Issue #8907), parented to its
    /// tick's [`Self::DispatchTick`] span.
    #[serde(rename = "loom.dispatch.admission")]
    DispatchAdmission,
    /// One ready-queue row's disposition, emitted on a transition, a periodic
    /// refresh, or the row leaving the queue (Issue #9222), parented to its
    /// tick's [`Self::DispatchTick`] span when the tick is still known.
    #[serde(rename = "loom.dispatch.disposition")]
    DispatchDisposition,
    /// One step spawn attempt by the step engine (Issue #11906): repo, item,
    /// role, admission result and reason, draw attempt, `age_source` and
    /// whether it resumed. Its own root trace.
    #[serde(rename = "loom.dispatch.step")]
    DispatchStep,
    /// One `gh` invocation through the `gh_invocation` facade (Issue #9985):
    /// the client-side "caller operation" span of the forge egress trace
    /// tree. A child of the caller's execution when it has one, else its own
    /// root (`context_source=missing`).
    #[serde(rename = "invoke github")]
    GithubInvoke,
    /// One GitHub rate-limit breaker trip (Issue #10022): an instant span,
    /// its own root trace, carrying the tripping job and the trip-time
    /// own/external attribution.
    #[serde(rename = "loom.ratelimit.trip")]
    RateLimitTrip,
    /// One reader App withdrawal (W4-A): an instant span, its own root
    /// trace, naming the App, owner, resource, end and reset source.
    #[serde(rename = "forge.reader.withdrawn")]
    ForgeReaderWithdrawn,
    /// One read-pool spill-latch transition (W4-B): an instant span, its own
    /// root trace, naming the repo, resource, home and target reader, mode
    /// and release instant.
    #[serde(rename = "forge.reader.spill")]
    ForgeReaderSpill,
    /// One read a reader route deferred (W4-C): an instant span, its own
    /// root trace, naming the operation, class, reader, owner, resource and
    /// until.
    #[serde(rename = "forge.read.shed")]
    ForgeReadShed,
    /// One safehouse forge lookup that produced no answer (#13156): an
    /// instant span, its own root trace, naming the call, repo and reason
    /// class. Emitted on every failure, not just the first per workspace.
    #[serde(rename = "safehouse.forge_lookup.failed")]
    SafehouseForgeLookupFailed,
    /// One provider request observed by the egress proxy (Issue #11300): its
    /// own root trace, counts and classified codes only, never a body.
    #[serde(rename = "loom.egress.request")]
    EgressRequest,
    /// One `loom:cargo-target-dir` guard deny (Issue #11582): an instant
    /// span naming the role, the forbidden root and where the value came
    /// from — never the command or the path.
    #[serde(rename = "guard.cargo_target_dir.denied")]
    GuardCargoTargetDirDenied,
    /// One ask or deny from the generic destructive-command guard (epic
    /// #17177): an instant span naming the verdict, the rule category, a
    /// stable rule id and a short hash of the command — never the command,
    /// its paths or the guard's reason text.
    #[serde(rename = "guard.verdict")]
    GuardVerdict,
    /// The Rust guard's verdict on one Bash call, evaluated in shadow beside
    /// the enforcing bash guard (epic #17177): recorded when the Rust guard
    /// would act, could not fully read the command, disagrees with bash, or
    /// the evaluation was drawn into the fixed-probability sample (#17568);
    /// the same span, marked, records an evaluation the deadline ended.
    /// Never the command, its paths or a reason text.
    #[serde(rename = "guard.shadow")]
    GuardShadow,
    /// One host-side run of `buildGate.command` (Issue #11690): pre-flight's
    /// fast tier or the main-health gate. Stage, tier, outcome, duration and
    /// attempt only — never the command or its output.
    #[serde(rename = "build_gate.run")]
    BuildGateRun,
    /// One change to a red `main`'s auto-filed fix issue (Issue #11766): an
    /// instant span, its own root, naming the repo, the SHA, the action
    /// (`created` / `reused` / `closed` / `closed_duplicate`) and the issue.
    #[serde(rename = "main_red.autofile")]
    MainRedAutofile,
    /// One fleet-dispatch call (#12449, spec #12452 §12): on the captain, one
    /// per request it answered; `loom.fleet_dispatch.side` says which end.
    /// Its own root trace.
    #[serde(rename = "loom.fleet_dispatch.call")]
    FleetDispatchCall,
    /// One edge of a captain-managed burst (#17557): an instant span, its
    /// own root, for each start, extension, manual stop, expiry and refusal,
    /// naming who asked, through what and why, and the interval's start and
    /// deadline.
    #[serde(rename = "loom.burst")]
    Burst,
    /// One worktree-reaper pass over one repo and worktree class (Issue
    /// #12461): an instant span, its own root, with the pass's scanned /
    /// removed / failed / preserved counts, preserved by fixed reason, and the
    /// bytes reclaimed. Never a path or the gate's free-text wording.
    #[serde(rename = "reaper.pass")]
    ReaperPass,
    /// One item a seat-reclaim pass removed (Issue #14889): an instant span,
    /// its own root, naming the seat and the item's volume-relative path,
    /// plus the worktree's branch and full pre-removal tip SHA or the
    /// scratch entry's byte count.
    #[serde(rename = "reaper.removal")]
    ReaperRemoval,
    /// One seat's attempt in a private-workspace seat-reclaim walk (Issue
    /// #17217): an instant span, its own root, naming the seat, the host,
    /// the session image, the outcome, what it freed and how long it took —
    /// for a seat that ran and for one that was skipped alike. Never a host
    /// path or a skip's free-text reason.
    #[serde(rename = "loom.seat_reclaim")]
    SeatReclaim,
    /// One EC2 spot interruption or rebalance notice (#12876): an instant
    /// span, its own root, naming the kind, the host and the sweeps it ended.
    #[serde(rename = "loom.host.interruption_notice")]
    HostInterruptionNotice,
    /// One workspace-resync landing attempt (#13674): an instant span, its own
    /// root, naming the repo, PR, head, path and outcome.
    #[serde(rename = "workspace_resync.landing")]
    WorkspaceResyncLanding,
    /// An actual release tag lookup for workspace resync (#14738).
    #[serde(rename = "workspace_resync.verify")]
    WorkspaceResyncVerify,
    /// One ratification-lane tick (#13707): an instant span, its own root,
    /// with the tick's reason and selected / skipped / ran / posted counts.
    #[serde(rename = "ratification_lane.tick")]
    RatificationLaneTick,
    /// What one ratification-lane pass did for one key of one PR at one
    /// head (Issue #16859): an instant span, its own root, naming the repo,
    /// PR, head, key (`ee` / `market`) and outcome.
    #[serde(rename = "ratification_lane.key")]
    RatificationLaneKey,
    /// One failed ratification-lane marker post the attempt bound counted
    /// (Issue #15329): an instant span, its own root, naming the repo, PR,
    /// head and key (`ee` / `market`) of the failure.
    #[serde(rename = "ratification_lane.post_failed")]
    RatificationLanePostFailed,
    /// What one ratification-lane pass's selection decided for one open PR
    /// (Issue #17492): an instant span, its own root, naming the repo, PR,
    /// head, the decision (`eligible` / `clear` / `complete` / `unreadable`
    /// / `reserved` / `refused`) and what qualifies it.
    #[serde(rename = "ratification_lane.select")]
    RatificationLaneSelect,
    /// One change to a repo's parked review lane (Issue #15971): an instant
    /// span, its own root, naming the repo, the cause's `ci=` token, how many
    /// PRs it holds, the action (`parked` / `unparked` / `filed` / `closed` /
    /// `closed_duplicate`) and the repo-level item.
    #[serde(rename = "review_lane.park")]
    ReviewLanePark,
    /// One cap record the gather posted on a held PR at the multi-reviewer
    /// thrash bound (Issue #17167): an instant span, its own root, naming the
    /// repo and PR, the streak's length, the reviewers blocking it and each
    /// reviewer's blocked-head count.
    #[serde(rename = "review_thrash.park")]
    ReviewThrashPark,
    /// One head of a streak a `review_thrash.park` span records (Issue
    /// #17167): an instant span, its own root, naming the repo, PR and head,
    /// its place in the streak, the reviewers blocking it and each reviewer's
    /// count there.
    #[serde(rename = "review_thrash.head")]
    ReviewThrashHead,
    /// An operator's one-cycle Doctor grant first seen by this daemon at the
    /// PR's head (Issue #17447): an instant span, its own root, naming the
    /// repo, PR, the granted head, the grant comment and the cap it lifts.
    #[serde(rename = "doctor_grant.issued")]
    DoctorGrantIssued,
    /// A cycle grant spent by the step spawn that dispatched its Doctor pass
    /// (Issue #17447): an instant span, its own root, as `doctor_grant.issued`.
    #[serde(rename = "doctor_grant.consumed")]
    DoctorGrantConsumed,
    /// A cycle grant first seen unconsumed at another head than the PR's
    /// (Issue #17447): an instant span, its own root, as `doctor_grant.issued`.
    #[serde(rename = "doctor_grant.expired")]
    DoctorGrantExpired,
    /// A cycle grant standing at the PR's head that the draw refused (Issue
    /// #17778): an instant span, its own root, as `doctor_grant.issued`,
    /// naming the reason it admits no Doctor step.
    #[serde(rename = "doctor_grant.refused")]
    DoctorGrantRefused,
}

impl SpanName {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sweep => "loom.sweep",
            Self::Phase => "loom.phase",
            Self::RoleAttempt => "loom.role_attempt",
            Self::RuntimePreflight => "loom.runtime.preflight",
            Self::RuntimeRun => "loom.runtime.run",
            Self::Tool => "loom.tool",
            Self::CiRun => "loom.ci.run",
            Self::CiJob => "loom.ci.job",
            Self::CiStep => "loom.ci.step",
            Self::CiSuite => "loom.ci.suite",
            Self::CiTest => "loom.ci.test",
            Self::DispatchTick => "loom.dispatch.tick",
            Self::RuntimeUsage => "loom.runtime.usage",
            Self::RuntimeUsageMissing => "loom.runtime.usage_missing",
            Self::RuntimeFinish => "loom.runtime.finish",
            Self::PoolHold => "loom.pool.hold",
            Self::DispatchAdmission => "loom.dispatch.admission",
            Self::DispatchDisposition => "loom.dispatch.disposition",
            Self::DispatchStep => "loom.dispatch.step",
            Self::GithubInvoke => "invoke github",
            Self::RateLimitTrip => "loom.ratelimit.trip",
            Self::ForgeReaderWithdrawn => "forge.reader.withdrawn",
            Self::ForgeReaderSpill => "forge.reader.spill",
            Self::ForgeReadShed => "forge.read.shed",
            Self::SafehouseForgeLookupFailed => "safehouse.forge_lookup.failed",
            Self::EgressRequest => "loom.egress.request",
            Self::GuardCargoTargetDirDenied => "guard.cargo_target_dir.denied",
            Self::GuardVerdict => "guard.verdict",
            Self::GuardShadow => "guard.shadow",
            Self::BuildGateRun => "build_gate.run",
            Self::MainRedAutofile => "main_red.autofile",
            Self::FleetDispatchCall => "loom.fleet_dispatch.call",
            Self::Burst => "loom.burst",
            Self::ReaperPass => "reaper.pass",
            Self::ReaperRemoval => "reaper.removal",
            Self::SeatReclaim => "loom.seat_reclaim",
            Self::HostInterruptionNotice => "loom.host.interruption_notice",
            Self::WorkspaceResyncLanding => "workspace_resync.landing",
            Self::WorkspaceResyncVerify => "workspace_resync.verify",
            Self::RatificationLaneTick => "ratification_lane.tick",
            Self::RatificationLaneKey => "ratification_lane.key",
            Self::RatificationLanePostFailed => "ratification_lane.post_failed",
            Self::RatificationLaneSelect => "ratification_lane.select",
            Self::ReviewLanePark => "review_lane.park",
            Self::ReviewThrashPark => "review_thrash.park",
            Self::ReviewThrashHead => "review_thrash.head",
            Self::DoctorGrantIssued => "doctor_grant.issued",
            Self::DoctorGrantConsumed => "doctor_grant.consumed",
            Self::DoctorGrantExpired => "doctor_grant.expired",
            Self::DoctorGrantRefused => "doctor_grant.refused",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanStatus {
    Unset,
    Ok,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpanEvent {
    pub name: String,
    pub at: DateTime<Utc>,
    #[serde(default)]
    pub attributes: TraceAttributes,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpanLink {
    pub context: TraceContext,
}

/// Only completed spans enter the durable export queue; unfinished roots stay
/// in execution state and do not delay completed children's export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpanRecord {
    pub context: TraceContext,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<SpanId>,
    pub name: SpanName,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub status: SpanStatus,
    #[serde(default)]
    pub attributes: TraceAttributes,
    #[serde(default)]
    pub events: Vec<SpanEvent>,
    #[serde(default)]
    pub links: Vec<SpanLink>,
}

/// The span's one-line status description (#10640). [`SpanStatus`] carries
/// no message, so the description rides the journalled record as this
/// attribute; the OTLP encoder moves it into `Status.message` on an `Error`
/// span instead of exporting it as an attribute. Writers put only a fixed
/// template plus machine-derived values here, never log text.
pub const STATUS_MESSAGE: &str = "loom.status_message";

/// Applied again at export so a restored queue cannot bypass emission policy.
pub fn bounded_attributes(attributes: &TraceAttributes) -> TraceAttributes {
    attributes
        .iter()
        .filter(|(key, value)| {
            (matches!(
                key.as_str(),
                "loom.repo"
                    | "loom.repo.visibility"
                    | "loom.sweep_id"
                    | "loom.issue"
                    | "loom.pr_number"
                    | "loom.base_sha"
                    | "loom.head_sha"
                    | "loom.role"
                    | "loom.lane"
                    | "loom.phase"
                    | "loom.attempt"
                    | "loom.attempt.worked"
                    | "loom.runtime"
                    | "loom.provider"
                    | "loom.model"
                    // #16598: the API-key pool label a launch selected, on the
                    // run span and the attempt that closes above it.
                    | "loom.pool.key"
                    // #17560: whether the fleet burst overlay was in force
                    // for the launch, on its `loom.runtime.run` span.
                    | "loom.burst.active"
                    | "loom.configured_model"
                    | "loom.result"
                    | "loom.failure_class"
                    | "loom.exit_code"
                    // #16273: the scope's peak and limit on a `memory-ceiling`
                    // close, the `scope.memory` record's own keys.
                    | "loom.scope.peak_bytes"
                    | "loom.scope.limit_bytes"
                    | STATUS_MESSAGE
                    // Issue #10642: the cause on a `no-phase-signal` sweep.
                    | "loom.no_phase.exit"
                    | "loom.no_phase.last_step"
                    | "loom.no_phase.reason"
                    | "loom.host.mem_total_bytes"
                    | "loom.host.mem_available_bytes"
                    | "loom.host.mem_compressed_bytes"
                    | "loom.host.swap_total_bytes"
                    | "loom.host.swap_used_bytes"
                    | "loom.host.swap_in_bytes_total"
                    | "loom.host.swap_out_bytes_total"
                    | "loom.host.oom_kill_total"
                    | "loom.host.pressure"
                    | "loom.host.load_per_core"
                    | "loom.host.logical_cpus"
                    | "loom.host.loadavg_1m"
                    | "loom.host.start.loadavg_1m"
                    | "loom.host.start.load_per_core"
                    | "loom.host.cpu_budget_cores"
                    | "loom.host.sweeps_in_flight"
                    | "loom.admission.reason"
                    | "loom.admission.stage"
                    | "loom.launch.runtime"
                    | "loom.launch.source"
                    | "loom.admission.load_per_core"
                    | "loom.admission.load_threshold"
                    | "loom.admission.pool"
                    | "loom.admission.pool_total"
                    | "loom.admission.unmet_capabilities"
                    | "loom.effort"
                    | "loom.doctor_cycles"
                    | "loom.judge_verdict"
                    // #12362: a Judge tick's found-work split.
                    | "loom.found_work"
                    | "loom.noop_reason"
                    // #14168: a step's outcome line, countable per
                    // runtime/model/role from the `loom.sweep` close.
                    | "loom.step.outcome.class"
                    | "loom.step.outcome.effective_class"
                    | "loom.step.missing_outcome.reason"
                    | "loom.step.outcome.reason"
                    // #14234: whether the forge post-state agreed with it.
                    | "loom.step.outcome.agrees"
                    // #16720: the bounded gate a Champion stop named.
                    | "loom.step.outcome.gate"
                    // #18035: what the step-end pass removed.
                    | "loom.step.reclaimed.run_target_bytes"
                    | "loom.step.reclaimed.scratch_bytes"
                    // #14898: the Judge verdict of record on the close, with
                    // its reason set and the head it was evaluated against.
                    | "loom.step.outcome.verdict"
                    | "loom.step.outcome.reason_set"
                    | "loom.step.outcome.head_sha"
                    // #16734: why a failed step stopped, and the work a
                    // failed Builder left behind.
                    | "loom.step.failure_category"
                    | "loom.step.artifact.commits_ahead"
                    | "loom.step.artifact.branch_pushed"
                    | "loom.step.artifact.pr_open"
                    | "loom.recovered"
                    | "loom.timing_source"
                    | "loom.tool.name"
            ) || crate::telemetry::ci::CI_SPAN_ATTRIBUTE_KEYS.contains(&key.as_str())
                || crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS.contains(&key.as_str())
                || crate::gh_invocation::telemetry::SPAN_ATTRIBUTE_KEYS.contains(&key.as_str())
                || crate::observability::llm_billing::KEYS.contains(&key.as_str())
                || crate::observability::lifecycle::roll_interruption::KEYS.contains(&key.as_str())
                || crate::host_loss::KEYS.contains(&key.as_str())
                || crate::observability::lifecycle::role_runtime::KEYS.contains(&key.as_str())
                || crate::observability::lifecycle::role_draw::KEYS.contains(&key.as_str())
                || crate::telemetry::trace::journal::role_session::KEYS.contains(&key.as_str())
                || crate::role_runner::ratification_lane::KEYS.contains(&key.as_str())
                // #16859: which key and outcome on a `ratification_lane.key`
                // span; its repo, PR and head ride the generic keys above.
                // #15329: the same keys on `ratification_lane.post_failed`.
                // #17499: and the rubric check's class and two blob SHAs on
                // the key span of a dispatched key.
                || crate::role_runner::ratification_lane::KEY_SPAN_KEYS.contains(&key.as_str())
                // #17492: which selection decision, and what qualifies it,
                // on a `ratification_lane.select` span.
                || crate::role_runner::ratification_lane::DECISION_SPAN_KEYS.contains(&key.as_str())
                || super::journal::forge_output::KEYS.contains(&key.as_str())
                || super::provenance::KEYS.contains(&key.as_str()))
                && value.len() <= super::MAX_ATTRIBUTE_VALUE_BYTES
                && !value.chars().any(char::is_control)
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

impl SpanRecord {
    pub fn validate(&self) -> Result<(), &'static str> {
        if [self.started_at, self.ended_at]
            .iter()
            .any(|at| at.timestamp_nanos_opt().is_none_or(|nanos| nanos < 0))
        {
            return Err("span timestamp is outside supported Unix nanosecond bounds");
        }
        if self.ended_at < self.started_at {
            return Err("span ends before it starts");
        }
        if self.parent_span_id.as_ref() == Some(&self.context.span_id) {
            return Err("span cannot parent itself");
        }
        Ok(())
    }

    #[must_use]
    pub fn bounded(mut self) -> Self {
        self.attributes = bounded_attributes(&self.attributes);
        self.events.retain(|e| {
            matches!(
                e.name.as_str(),
                "started" | "completed" | "retry" | "cancelled" | "recovered" | "rejected"
            ) && e.at >= self.started_at
                && e.at <= self.ended_at
        });
        self.events.truncate(32);
        for event in &mut self.events {
            event.attributes = bounded_attributes(&event.attributes);
        }
        self.links.truncate(16);
        self
    }
}
