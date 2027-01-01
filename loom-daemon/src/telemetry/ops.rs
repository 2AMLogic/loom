//! `metric.points` — the generic operational-metrics record kind (Issue #8860).
//!
//! Before this kind existed, a daemon loop that wanted a number in SigNoz had
//! to add a record kind of its own, an OTLP mapping arm, and native-backend
//! handling. `metric.points` is the one shared carrier: a batch of named
//! points, each a gauge or a delta counter, with a small allowlisted label
//! set. It is OTLP-only (the native HTTPS `/ingest` backend never receives
//! it — see `observability::tracing::native_envelopes`), so adding a metric
//! name here never needs a dashboard-backend change.
//!
//! # Fixed vocabulary
//!
//! [`MetricName`] is a closed enum, exactly like
//! [`SpanName`](super::trace::SpanName): free text can never become a metric
//! name, and each name fixes its own [`MetricKind`], unit and description, so
//! two emitters cannot disagree about whether `loom.dispatch.decisions` is a
//! gauge or a counter. Adding a metric means adding one row to the
//! `metric_name_table` (and, when it needs a new label key, extending
//! [`OPS_METRIC_LABEL_KEYS`] together with the gateway collector's
//! `keep_keys` — contract-tested): the variant, its Serde rename, `as_str`
//! and the variant list the round-trip test visits all come from that row.
//!
//! # Bounded labels
//!
//! [`bounded_labels`] keeps only [`OPS_METRIC_LABEL_KEYS`], drops values over
//! [`MAX_LABEL_VALUE_BYTES`] or carrying control characters, and caps the
//! count at [`MAX_LABELS_PER_POINT`]. The exporter applies it again at export
//! so a restored on-disk queue cannot bypass the policy.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The reporting process's capture identity, scoped to step busy slots.
pub(crate) const STEP_OCCUPANCY_PROCESS_ID: &str = "loom.daemon.process_instance_id";

/// Label keys a `metric.points` data point may carry. The gateway collector's
/// datapoint `keep_keys` must include every key (contract-tested). Labels
/// exclude per-item identity and paths. The step occupancy identity is bounded
/// to one token per reporting process.
pub const OPS_METRIC_LABEL_KEYS: &[&str] = &[
    "reason",
    "provider",
    "account",
    "model",
    "state",
    "resource",
    "task",
    // W1: per-bucket rate-limit gauges and `loom.forge.calls`.
    "owner",
    "caller",
    "op",
    "role",
    "cred_owner",
    "target_owner",
    // #10571: the App installation a bucket was minted under (one per
    // `(account, owner)`, so it adds no series).
    "installation",
    "outcome",
    "kind",
    "repo",
    // #10455: `loom.codex_session.state` (the session container's name).
    "container",
    // #10607: `loom.forge.calls` ingested from agent `gh` fronts — the agent
    // role (closed vocabulary), `-` on the daemon's own rows.
    "agent",
    // 2am#4367 P4: `loom.forge.calls`' route (gateway | direct_read |
    // direct | none), a closed vocabulary.
    "route",
    // #12310: `loom.forge.calls`' purpose (discovery | gate | write |
    // hygiene | observability | unknown), a closed vocabulary.
    "purpose",
    // #11906: `loom.dispatch.busy_slots{role, pool="step"}`, the step
    // engine's per-role slots beside the sweep total.
    "pool",
    STEP_OCCUPANCY_PROCESS_ID,
    // #12038: `loom.forge.hold_items` / `hold_age_seconds`: the artifact
    // (issue | pr), the hold label's short name, how the start was known
    // (labels_at | unknown) and the age statistic (oldest | p50 | p90).
    "artifact",
    "hold",
    "basis",
    "stat",
    // #12734: `loom.dispatch.pool_items{repo, step}`, a closed set (`Step`).
    "step",
    // #12827: `loom.queue.host_shard{shard_count}`, the host's configured
    // shard count (one fixed value per host, so it adds no series).
    "shard_count",
    // #12873: `loom.fleet_dispatch.*` captain gauges' worker `host` (a
    // roster host id, never worker-supplied text) and
    // `loom.dispatch.running_by_age`'s `age` bucket (a closed set of four).
    "host",
    "age",
    // #12957: `loom.dispatch.running_by_points`' `points` class
    // (`1|2|3|5|8|13|unsized`, a closed set of seven).
    "points",
    // #16377: `loom.native.opencode_bootstrap_bucket`'s upper bound in seconds
    // (`1|5|20|60|+inf`, a closed set of five).
    "le",
    // #17720: `loom.codex_session.image` / `image_rolls` — the session
    // image version a seat runs (`version`) and the one expected of it
    // (`expected`): a release tag or a digest, never a repository path; and
    // the closed `present|absent|unknown` result of what a seat kept through
    // a roll (its volume, its profile, its credential).
    "version",
    "expected",
    "volume",
    "profile",
    "credential",
    // #17632: `loom.codex_session.image`'s `follows` (`pin|none`): whether
    // the seat is recorded as following the configured session image.
    "follows",
];

/// Span attribute keys the ops span names (`loom.dispatch.tick`,
/// `loom.dispatch.admission`) may carry, in
/// addition to the lifecycle allowlist in `trace::span::bounded_attributes`.
/// The gateway collector's span `keep_keys` must include every key
/// (contract-tested).
pub const OPS_SPAN_ATTRIBUTE_KEYS: &[&str] = &[
    // #18081: the `doctor_grant.<transition>` spans' own keys
    // (`step_dispatch::doctor_grant`); the scope's text is never one.
    "loom.doctor_grant.id",
    "loom.doctor_grant.transition",
    "loom.doctor_grant.cap",
    "loom.doctor_grant.scope_chars",
    "loom.doctor_grant.refusal",
    "loom.doctor_grant.expiry",
    "loom.dispatch.result",
    "loom.dispatch.seen",
    "loom.dispatch.dispatched",
    "loom.dispatch.errors",
    "loom.dispatch.max_concurrent",
    // #11649: a held tick's distinct halt causes, comma-joined.
    "loom.dispatch.halt_causes",
    // #11857: how many workspaces a hold gated this tick (`0` when none).
    "loom.dispatch.held_roots",
    // #11973: why a tick counted errors — one token of a fixed set, or
    // `mixed` (`work_finder::tick_report::error_kind`).
    "loom.dispatch.error_kind",
    // #11858: the held repos with their causes, the configured cap (the
    // limiter and the disk term dropped with the automatic caps, #12406),
    // and the open-PR pre-filter's skips (`ops::dispatch_facts`).
    "loom.dispatch.halted_repos",
    "loom.dispatch.cap_configured",
    "loom.dispatch.pr_open_prefiltered",
    // #12074: the step gather's cost and coverage. Emitted since #12074 but
    // missing here until #12256, so export dropped them.
    "loom.dispatch.gather_ms",
    "loom.dispatch.repos_gathered",
    "loom.dispatch.repos_skipped",
    "loom.dispatch.gather_truncated",
    // #12256: where the tick's wall time went (`ops::dispatch_facts`).
    "loom.dispatch.phase.listing_ms",
    "loom.dispatch.phase.filter_ms",
    "loom.dispatch.phase.draw_ms",
    "loom.dispatch.phase.spawn_ms",
    "loom.dispatch.spawn_attempts",
    "loom.dispatch.gather_concurrency",
    // #12306: the tick's discovery snapshot (`ops::dispatch_facts`).
    "loom.discovery.backend",
    // #12311: the tier chain's answer, why a repo left the first tier, and
    // the worklist's own outcome (`ops::dispatch_facts`).
    "loom.discovery.tier",
    "loom.discovery.fallback_repos",
    "loom.discovery.worklist.outcome",
    "loom.discovery.worklist.error_class",
    "loom.discovery.worklist.latency_ms",
    "loom.discovery.repos.requested",
    "loom.discovery.repos.ok",
    "loom.discovery.repos.unknown",
    "loom.discovery.repos.backfilling",
    "loom.discovery.repos.error",
    "loom.discovery.items",
    "loom.discovery.forge_reads",
    // #12317: the per-item reads the snapshot cannot answer.
    "loom.discovery.live_reads.landed",
    "loom.discovery.live_reads.markers",
    "loom.discovery.live_reads.ci",
    // #16781: drawn scoped steps that carried inputs, and why the rest did
    // not (`ops::dispatch_facts::step_input_attributes`).
    "loom.dispatch.judge_inputs.set",
    "loom.dispatch.judge_inputs.skip.backend_direct",
    "loom.dispatch.judge_inputs.skip.no_checks",
    "loom.dispatch.judge_inputs.skip.checks_undecided",
    "loom.dispatch.judge_inputs.skip.no_row",
    "loom.dispatch.judge_inputs.skip.no_head",
    "loom.dispatch.judge_inputs.skip.no_listing",
    "loom.dispatch.judge_inputs.skip.count_mismatch",
    "loom.dispatch.judge_inputs.skip.untrusted_listing",
    "loom.dispatch.judge_inputs.skip.incomplete",
    "loom.dispatch.judge_inputs.skip.second_review",
    "loom.dispatch.doctor_inputs.set",
    "loom.dispatch.doctor_inputs.skip.backend_direct",
    "loom.dispatch.doctor_inputs.skip.no_checks",
    "loom.dispatch.doctor_inputs.skip.checks_undecided",
    "loom.dispatch.doctor_inputs.skip.no_row",
    "loom.dispatch.doctor_inputs.skip.no_head",
    "loom.dispatch.doctor_inputs.skip.no_listing",
    "loom.dispatch.doctor_inputs.skip.count_mismatch",
    "loom.dispatch.doctor_inputs.skip.untrusted_listing",
    "loom.dispatch.doctor_inputs.skip.incomplete",
    "loom.dispatch.doctor_inputs.skip.second_review",
    "loom.dispatch.champion_merge_inputs.set",
    "loom.dispatch.champion_merge_inputs.skip.backend_direct",
    "loom.dispatch.champion_merge_inputs.skip.no_checks",
    "loom.dispatch.champion_merge_inputs.skip.checks_undecided",
    "loom.dispatch.champion_merge_inputs.skip.no_row",
    "loom.dispatch.champion_merge_inputs.skip.no_head",
    "loom.dispatch.champion_merge_inputs.skip.no_listing",
    "loom.dispatch.champion_merge_inputs.skip.count_mismatch",
    "loom.dispatch.champion_merge_inputs.skip.untrusted_listing",
    "loom.dispatch.champion_merge_inputs.skip.incomplete",
    "loom.dispatch.champion_merge_inputs.skip.second_review",
    "loom.dispatch.champion_hold_reevaluate_inputs.set",
    "loom.dispatch.champion_hold_reevaluate_inputs.skip.backend_direct",
    "loom.dispatch.champion_hold_reevaluate_inputs.skip.no_checks",
    "loom.dispatch.champion_hold_reevaluate_inputs.skip.checks_undecided",
    "loom.dispatch.champion_hold_reevaluate_inputs.skip.no_row",
    "loom.dispatch.champion_hold_reevaluate_inputs.skip.no_head",
    "loom.dispatch.champion_hold_reevaluate_inputs.skip.no_listing",
    "loom.dispatch.champion_hold_reevaluate_inputs.skip.count_mismatch",
    "loom.dispatch.champion_hold_reevaluate_inputs.skip.untrusted_listing",
    "loom.dispatch.champion_hold_reevaluate_inputs.skip.incomplete",
    "loom.dispatch.champion_hold_reevaluate_inputs.skip.second_review",
    "loom.discovery.stale_repos",
    "loom.discovery.oldest_watermark_age_secs",
    // #14738: one actual workspace-resync release tag lookup.
    "loom.workspace_resync.verify.host",
    "loom.workspace_resync.verify.attempt",
    "loom.workspace_resync.verify.outcome",
    "loom.workspace_resync.verify.why",
    "loom.workspace_resync.verify.retry_at",
    // #12298: the spawn half's concurrency and its sub-phases.
    "loom.dispatch.spawn_concurrency",
    // #12310: what a `invoke github` span was for, and why a discovery read
    // fell back (`reserve`: the gateway refused it below its quota reserve).
    "loom.forge.purpose",
    "loom.discovery.fallback_reason",
    "loom.dispatch.spawn_hold",
    "loom.dispatch.dirty_seats_skipped",
    "loom.dispatch.phase.spawn_resolve_ms",
    "loom.dispatch.phase.spawn_claim_ms",
    "loom.dispatch.phase.spawn_launch_ms",
    "loom.dispatch.phase.spawn_account_ms",
    // #12410: the tick's draws and passes by reason (`ops::dispatch_facts`).
    "loom.dispatch.passes",
    // #13008: the tick's exclusions by reason, `held_at_head` among them.
    "loom.dispatch.excluded",
    "loom.dispatch.draws",
    "loom.dispatch.draws_unspawned",
    // #12494: merge steps held back before the draw by a repo's merge in
    // flight.
    "loom.dispatch.merge_deferred",
    // #13026: the per-repo Champion merge concurrency in force, and the
    // merges in flight once the tick drew.
    "loom.champion.merge_concurrency",
    "loom.champion.merge_eligible",
    "loom.champion.merges_in_flight",
    "loom.dispatch.budget",
    "loom.dispatch.stop",
    // ---- Telemetry mega PR A (Issues #8908, #8931) ----------------------
    // `loom.runtime.usage` (#8908): one execution's exact token breakdown.
    "loom.tokens.input",
    "loom.tokens.output",
    "loom.tokens.cache_read",
    "loom.tokens.cache_write",
    "loom.tokens.total",
    // Per-model, per-attempt usage + USD (Issues #9204, #9303): one
    // `loom.runtime.usage` span per model, scoped `execution` | `attempt`.
    "loom.tokens.cache_write_5m",
    "loom.tokens.cache_write_1h",
    "loom.tokens.first_turn_cache_read",
    "loom.tokens.first_turn_cache_write",
    "loom.usage.turn_count",
    "loom.usage.prompt_cache_ttl",
    "gen_ai.usage.input_tokens",
    "gen_ai.usage.output_tokens",
    "gen_ai.usage.cache_read_input_tokens",
    "gen_ai.usage.cache_creation_input_tokens",
    "loom.cost.usd_estimate",
    "gen_ai.cost.usd_estimate",
    "loom.pricing.verified_on",
    "loom.pricing.source",
    // #16149: the Z.ai Coding Plan credits a usage span burns, beside the
    // USD figure (never inside it) and with the date its weights were read
    // off the vendor page. `loom.pricing.source=unpriced` on a span with
    // tokens reuses the key above, so it needs no new entry.
    "loom.cost.plan_credits_estimate",
    "loom.pricing.plan_credits_verified_on",
    "loom.usage.scope",
    // `loom.runtime.usage_missing` (#14566): why a run's usage was unreadable.
    "loom.usage.missing_reason",
    // `loom.runtime.finish` (#16938): an OpenCode session's final assistant
    // message in a step — its finish reason and reasoning tokens, and what
    // the session's text said about the step's outcome line. Counters and
    // closed vocabularies only; never a message's text.
    "loom.finish.reason",
    "loom.finish.reasoning_tokens",
    "loom.finish.outcome_line",
    "loom.finish.outcome_line_reject",
    // `loom.pool.hold` (#8931): one pool dispatch hold, armed to cleared.
    "loom.pool.hold.pool",
    "loom.pool.hold.post_mortem",
    "loom.pool.hold.accounts",
    // `loom.dispatch.admission` spans (Issue #8907).
    "loom.dispatch.admission_result",
    "loom.dispatch.reason",
    "loom.dispatch.claude_skip_reason",
    // `loom.dispatch.step` spans (Issue #11906), beside the two above.
    "loom.step.item",
    "loom.step.role",
    "loom.step.draw_attempt",
    "loom.step.age_source",
    "loom.step.resumed",
    // The draw's weight terms (#12185).
    "loom.step.weight",
    "loom.step.total_weight",
    "loom.step.repo_items",
    "loom.step.in_flight_repo",
    "loom.step.model_selected",
    "loom.step.model_launched",
    // #13873: the configured model and, when a selection-time fallback
    // fired, what it fell back from and why.
    "loom.step.model_configured",
    "loom.step.model_fallback_from",
    "loom.step.model_fallback_reason",
    "loom.step.ci_head_sha",
    "loom.step.ci_state",
    "loom.step.ci_settled_red",
    "loom.step.ci_check_runs",
    "loom.step.ci_statuses",
    "loom.step.ci_pending_rows",
    "loom.step.ci_cache_hit",
    // #12957: the item's story points, on `loom.dispatch.step` and on the
    // step's `loom.sweep` close (the key `sweep.started` already exports).
    "loom.story_points",
    // `loom.dispatch.step` claim facts (Issue #12183).
    "loom.dispatch.claim_outcome",
    "loom.dispatch.claim_exit_code",
    "loom.dispatch.claim_ms",
    "loom.dispatch.claim_stderr_tail",
    // A refused Builder claim's rollback (Issue #12822).
    "loom.dispatch.claim_rollback",
    // `loom.dispatch.disposition` spans (Issue #9222).
    "loom.queue.disposition",
    "loom.queue.state",
    "loom.queue.rank",
    "loom.queue.transition",
    "loom.queue.previous_disposition",
    "loom.queue.park_label",
    // Queue-position metadata on disposition + admission spans (Issue #9669).
    "loom.queue.candidate_rank",
    "loom.queue.total_candidates",
    "loom.queue.priority_score",
    "loom.queue.halt_cause",
    // The dispatch-plan fields loom-ui's Backlog reads, carried over OTLP
    // before `queue.snapshot` is retired (#12827, #12813). Closed sets or
    // bounded integers, plus the issue's RFC 3339 creation time.
    "loom.queue.plan_state",
    "loom.queue.position",
    "loom.queue.gate",
    "loom.queue.step",
    "loom.queue.owning_shard",
    "loom.queue.level",
    "loom.queue.workspace_weight",
    "loom.queue.created_at",
    // Repo lockout weights on a pr-open-skip row's disposition/admission
    // spans (Issue #9674).
    "lockout.duration_seconds",
    "lockout.frozen_candidates_count",
    "lockout.frozen_points_sum",
    // `loom.ratelimit.trip` spans (Issues #10022, #12238): the tripping job,
    // the cooldown end, the tripping credential, and per pool its `used`,
    // this host's own calls on it (daemon and agent sessions apart) and the
    // unattributed rest (other hosts or processes on the same credential).
    "loom.ratelimit.source",
    "loom.ratelimit.cooldown_until",
    "github.account",
    "github.cred_owner",
    "github.installation",
    "github.ratelimit.core.used",
    "github.ratelimit.core.own",
    "github.ratelimit.core.own_daemon",
    "github.ratelimit.core.own_agent",
    "github.ratelimit.core.unattributed",
    "github.ratelimit.graphql.used",
    "github.ratelimit.graphql.own",
    "github.ratelimit.graphql.own_daemon",
    "github.ratelimit.graphql.own_agent",
    "github.ratelimit.graphql.unattributed",
    // `forge.reader.withdrawn` spans (W4-A): which reader App left which
    // (owner, resource) bucket, until when, and where that end came from.
    "forge.reader.app",
    "forge.reader.owner",
    "forge.reader.resource",
    "forge.reader.until",
    "forge.reader.source",
    "forge.reader.secondary",
    // `forge.reader.spill` spans (W4-B): one read-pool spill-latch
    // transition — repo, resource, home and target reader, mode, release.
    "forge.spill.owner_repo",
    "forge.spill.resource",
    "forge.spill.from",
    "forge.spill.to",
    "forge.spill.mode",
    "forge.spill.until",
    // `forge.read.shed` spans (W4-C): which deferred read, of which class,
    // for which (owner, resource) bucket, until when.
    "forge.read.op",
    "forge.read.class",
    "forge.read.app",
    "forge.read.owner",
    "forge.read.resource",
    "forge.read.until",
    // `safehouse.forge_lookup.failed` spans (#13156): the failed call, the
    // workspace repo and the reason class. Never stderr or a path.
    "safehouse.call",
    "loom.repo",
    "safehouse.reason",
    // `loom.egress.request` spans (#11300): one proxied provider request.
    // Counts, classified codes and ids only, never a body or credential.
    "loom.egress.seat",
    // #15291/#15418: the pool seat a run used, on `loom.runtime.run` /
    // `.preflight` / `.usage` and a seat-refused tick. A validated account
    // name only (`observability::llm_account`), never a path or credential.
    // `llm.account` is provider-neutral; `loom.codex.account` is its Codex
    // transition alias, with the identical value.
    "llm.account",
    "loom.codex.account",
    "loom.egress.tap",
    "loom.egress.profile",
    "loom.egress.launch_id",
    "loom.egress.status",
    "loom.egress.latency_ms",
    "loom.egress.ttft_ms",
    "loom.egress.error_code",
    "loom.egress.stream",
    // `guard.cargo_target_dir.denied` spans (#11582): the forbidden root by
    // name (`/tmp`, `$TMPDIR`, `~/.cache`, `~`, `.loom/target-*`) and where the
    // value came from. Never the path or the command.
    "loom.guard.root",
    "loom.guard.source",
    // `guard.verdict` spans (epic #17177): one ask or deny from the generic
    // destructive-command guard — verdict, rule family, stable rule id and a
    // 12-hex sha256 prefix of the command. Never the command or a path.
    "loom.guard.verdict",
    "loom.guard.category",
    "loom.guard.rule",
    "loom.guard.command_sha",
    // `guard.shadow` spans (epic #17177): the Rust guard's shadow verdict
    // beside the bash guard's (`loom.guard.verdict`/`rule`/`category`/
    // `command_sha` above carry the Rust side): what a log-mode rule would
    // have done, the parse status and unresolved construct classes (closed
    // sets), the bash verdict and rule id, whether the two agree, and the
    // evaluation time. Never the command or a path.
    "loom.guard.would",
    "loom.guard.parse",
    "loom.guard.unresolved",
    "loom.guard.bash_verdict",
    "loom.guard.bash_rule",
    "loom.guard.agree",
    "loom.guard.eval_us",
    // #17568: whether the evaluation is a member of the fixed-probability
    // sample and the probability in force (a decimal in [0, 1]), and, on
    // the record of an evaluation the deadline ended, that it is one.
    "loom.guard.sampled",
    "loom.guard.sample_p",
    "loom.guard.deadline",
    // `build_gate.run` spans (#11690): one host-side run of
    // `buildGate.command` — stage, tier, outcome, duration and attempt.
    "loom.build_gate.stage",
    "loom.build_gate.tier",
    "loom.build_gate.outcome",
    "loom.build_gate.duration_ms",
    "loom.build_gate.attempt",
    // `main_red.autofile` spans (#11766): one change to a red `main`'s
    // auto-filed fix issue — the SHA, the action and the verdict's source.
    "loom.main_red.sha",
    "loom.main_red.action",
    "loom.main_red.source",
    // `review_lane.park` spans (#15971): one change to a repo's parked review
    // lane — the cause's `ci=` token, how many PRs it holds, and the action.
    "loom.review_lane_park.ci",
    "loom.review_lane_park.holds",
    "loom.review_lane_park.action",
    // `review_thrash.park` / `review_thrash.head` spans (#17167): a held PR's
    // streak at the multi-reviewer thrash bound — its length, the reviewers
    // blocking (the streak's blocked `(head, reviewer)` pairs on a park span,
    // the reviewers blocking one head on a head span) and each reviewer's
    // count (blocked heads over the streak; blocking verdicts at a head).
    // A head's SHA rides the generic `loom.head_sha`.
    "loom.review_thrash.heads",
    "loom.review_thrash.index",
    "loom.review_thrash.blocking",
    "loom.review_thrash.judge",
    "loom.review_thrash.ee_key",
    "loom.review_thrash.market_key",
    "loom.review_thrash.unattributed",
    // `loom.fleet_dispatch.call` spans (#12449 captain, #12450 worker): one
    // per call on each side — the side, host, endpoint, latency, HTTP status,
    // result, reason, server epoch and assignment id
    // (`fleet_dispatch::telemetry::KEYS`). The item and role ride the shared
    // `loom.issue` / `loom.pr_number` / `loom.role` keys.
    "loom.fleet_dispatch.side",
    "loom.fleet_dispatch.host",
    "loom.fleet_dispatch.endpoint",
    "loom.fleet_dispatch.latency_ms",
    "loom.fleet_dispatch.status",
    "loom.fleet_dispatch.result",
    "loom.fleet_dispatch.reason",
    "loom.fleet_dispatch.server_epoch",
    "loom.assignment.id",
    // Refusal and hold facts (#12707), for ETA queries: the step, the holder,
    // seconds to retry, the hold's wall-clock end (RFC 3339 UTC), its ladder
    // rung and the release that set it; `loom.dispatch.*` mirrors the
    // holder, retry and hold end on a refused `loom.dispatch.step`.
    "loom.fleet_dispatch.step",
    "loom.fleet_dispatch.retry_after_s",
    "loom.fleet_dispatch.held_by",
    "loom.fleet_dispatch.hold_until",
    "loom.fleet_dispatch.hold_rung",
    "loom.fleet_dispatch.hold_set_by_outcome",
    "loom.fleet_dispatch.hold_set_by_assignment_id",
    "loom.fleet_dispatch.holder_assignment_id",
    "loom.fleet_dispatch.merge_slot_holder",
    "loom.fleet_dispatch.hold_ms",
    "loom.fleet_dispatch.hold_kind",
    "loom.dispatch.held_by",
    "loom.dispatch.retry_after_s",
    "loom.dispatch.hold_until",
    // Attempt lineage on a re-granted step (#12875).
    "loom.dispatch.attempt",
    "loom.dispatch.prev_assignment_id",
    "loom.dispatch.prev_end",
    // `reaper.pass` spans (#12461): one worktree-reaper pass over one repo and
    // worktree class — counts, bytes and preserved-by-fixed-reason.
    "loom.reaper.class",
    "loom.reaper.phase",
    "loom.reaper.scanned",
    "loom.reaper.removed",
    "loom.reaper.failed",
    "loom.reaper.preserved",
    "loom.reaper.bytes",
    "loom.reaper.preserved.in_use",
    "loom.reaper.preserved.unmanaged",
    "loom.reaper.preserved.editable_install",
    "loom.reaper.preserved.issue_open",
    "loom.reaper.preserved.pr_open",
    "loom.reaper.preserved.pr_unknown",
    "loom.reaper.preserved.not_merged",
    "loom.reaper.preserved.grace",
    "loom.reaper.preserved.uncommitted",
    "loom.reaper.preserved.private_workspace",
    "loom.reaper.preserved.other",
    // #12458: open-item worktrees pushed to a remote backup ref before
    // removal (count, and the refs as the restore handle), and the preserve
    // category for a backup that failed.
    "loom.reaper.backed_up",
    "loom.reaper.backup_refs",
    "loom.reaper.preserved.backup_failed",
    // #17485: a pass whose inspection stopped before it evaluated every
    // candidate says so, so an absence from every count is readable.
    "loom.reaper.inspection_incomplete",
    // #14889: `reaper.removal` spans — one per item a seat pass removed:
    // kind, volume-relative path, the base name that keeps an over-long
    // path correlatable with the local log, and the worktree's branch/tip
    // or the scratch entry's bytes.
    "loom.reaper.removal.kind",
    "loom.reaper.removal.path",
    "loom.reaper.removal.name",
    "loom.reaper.removal.branch",
    "loom.reaper.removal.tip",
    "loom.reaper.removal.bytes",
    "loom.reaper.removal.age_secs",
    "loom.reaper.removal.pr_state",
    // #17557: `loom.burst` spans — one per edge of a captain-managed burst
    // (`fleet_burst::telemetry::KEYS`): the event (`started` / `extended` /
    // `stopped` / `expired` / `refused`), the interval id, who asked, through
    // what and why (the requester's one-line reason, cut to the value
    // bound), the interval's start and deadline, the deadline an extension
    // replaced, the requested length in seconds, a refusal's reason token
    // and, on an expiry, when the captain wrote it down. #17559: the
    // scheduled occurrence a record decides (`started` / `refused` /
    // `skipped` from the store's calendar: its scheduled start, RFC 3339
    // UTC) and, on `skipped`, the rule that kept it from running
    // (`window_missed` / `burst_active` / `cooldown` / `no_observation` /
    // `stale_observation` / `missing_reading` / `weekly_reset` /
    // `utilization`).
    "loom.burst.event",
    "loom.burst.interval",
    "loom.burst.by",
    "loom.burst.source",
    "loom.burst.reason",
    "loom.burst.started_at",
    "loom.burst.until",
    "loom.burst.previous_until",
    "loom.burst.requested_s",
    "loom.burst.refusal",
    "loom.burst.recorded_at",
    "loom.burst.occurrence",
    "loom.burst.skip",
    // #17217: `loom.seat_reclaim` spans — one per seat a seat-reclaim walk
    // reached or skipped: the seat's account name (never a host path), the
    // host, the outcome (`reclaimed` / `skip(<class>)` / `error`), the
    // session image the container runs (the in-container verb's version
    // proxy; absent when the walk never inspected the container), the bytes
    // and the scratch / worktree / tree / clone counts it freed, and the
    // attempt's wall time in milliseconds. An `error` outcome carries the
    // step that failed the seat as a fixed token (#17485), never the
    // free-text reason.
    "loom.seat_reclaim.seat",
    "loom.seat_reclaim.host",
    "loom.seat_reclaim.outcome",
    "loom.seat_reclaim.image",
    "loom.seat_reclaim.bytes",
    "loom.seat_reclaim.scratch_removed",
    "loom.seat_reclaim.worktrees_removed",
    "loom.seat_reclaim.trees_removed",
    "loom.seat_reclaim.clones_removed",
    "loom.seat_reclaim.duration_ms",
    "loom.seat_reclaim.error",
    "loom.seat_reclaim.trigger",
];

/// Longest label value kept, in bytes.
pub const MAX_LABEL_VALUE_BYTES: usize = 128;
/// Most labels kept on one point (`loom.forge.calls` carries twelve: #10607's
/// ten, 2am#4367's `route` and #12310's `purpose`).
pub const MAX_LABELS_PER_POINT: usize = 12;
/// Most points kept in one record.
pub const MAX_POINTS_PER_RECORD: usize = 256;

/// How a metric aggregates. Fixed per [`MetricName`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricKind {
    /// A point-in-time reading (OTLP `Gauge`).
    Gauge,
    /// A count of events since the previous point from the same emitter (OTLP
    /// monotonic `Sum`, `Delta` temporality).
    DeltaCounter,
}

/// The metric-name table — **the single registration site for a
/// `metric.points` metric name** (#15797).
///
/// A push-down/callback macro, like `telemetry_kind_table!`: it expands to
/// nothing itself and hands its rows to a `$callback` macro. Each row
/// declares a variant and its wire name exactly once; from the same rows
/// `declare_metric_name` emits the enum (wire name as Serde rename) and
/// [`as_str`](MetricName::as_str), and `declare_metric_name_list` emits the
/// test-only [`ALL_METRIC_NAMES`]. The Serde rename and the `as_str` name
/// cannot drift apart, and no variant can be left out of the round-trip test.
///
/// The wire names stay string literals in this file on purpose: the SigNoz
/// alert tests `include_str!` it to check that every name their rules read
/// is one the daemon emits.
macro_rules! metric_name_table {
    ($callback:ident) => {
        $callback! {
            /// Work-finder candidate outcomes for one tick, labelled `reason`.
            DispatchDecisions = "loom.dispatch.decisions",

            /// Ready candidates the work finder saw in one tick.
            DispatchCandidates = "loom.dispatch.candidates",

            /// Candidates that passed every per-item skip reason in one tick
            /// (#17721): runnable work, whether or not a slot, pool or rate
            /// limit then stopped it. Emitted beside `loom.dispatch.candidates`.
            DispatchEligible = "loom.dispatch.eligible",

            /// `1` while a rate limit or a workspace hold keeps work out of
            /// the tick, labelled `reason` (#17721); `0` included every tick.
            DispatchHeld = "loom.dispatch.held",

            /// Items the work finder can draw right now, labelled `repo` and `step`
            /// (#12734): the canonical "dispatchable depth".
            DispatchPoolItems = "loom.dispatch.pool_items",

            /// Items the work finder weighed to zero, labelled `repo` and `reason`
            /// (#12734).
            DispatchExcludedItems = "loom.dispatch.excluded_items",

            /// The dynamic concurrency cap the tick ran under.
            DispatchMaxConcurrent = "loom.dispatch.max_concurrent",

            /// The terms the tick's cap is the minimum of, labelled `kind`
            /// (`configured`, `disk`, `ram`; #11858). A headroom term that was not
            /// measured is not emitted.
            DispatchCapTerm = "loom.dispatch.cap_term",

            /// The subset of `loom.dispatch.decisions{reason=pr_open}` the open-PR
            /// pre-filter skipped with no `dispatch()` attempt (#11858).
            DispatchPrOpenPrefiltered = "loom.dispatch.pr_open_prefiltered",

            /// Age of the oldest waiting ready-queue row, labelled `state` (#8856).
            QueueOldestWait = "loom.queue.oldest_wait",

            /// Waiting ready-queue rows older than the starvation threshold,
            /// labelled `state` (#8856).
            QueueStarved = "loom.queue.starved",

            /// Starved rows per queue disposition, labelled `reason` (#8856).
            QueueStarvedByReason = "loom.queue.starved.by_reason",

            /// Summed queue dwell of the issues dispatched in one tick (#8856).
            QueueDispatchWait = "loom.queue.dispatch_wait",

            /// Issues contributing to `loom.queue.dispatch_wait` (#8856).
            QueueDispatchWaitSamples = "loom.queue.dispatch_wait.samples",

            /// Memory available for new allocations without swapping.
            HostMemoryAvailableBytes = "loom.host.memory.available_bytes",

            /// Physical memory installed.
            HostMemoryTotalBytes = "loom.host.memory.total_bytes",

            /// Swap in use.
            HostSwapUsedBytes = "loom.host.swap.used_bytes",

            /// Swap configured.
            HostSwapTotalBytes = "loom.host.swap.total_bytes",

            /// Free space on the worktree-root volume.
            HostWorktreeVolumeFreeBytes = "loom.host.worktree_volume.free_bytes",

            /// Capacity of the worktree-root volume.
            HostWorktreeVolumeTotalBytes = "loom.host.worktree_volume.total_bytes",

            /// Space available to unprivileged processes on `/`.
            HostRootVolumeFreeBytes = "loom.host.root_volume.free_bytes",

            /// Total capacity of `/`.
            HostRootVolumeTotalBytes = "loom.host.root_volume.total_bytes",

            /// 1 when `/` and the resolved worktree probe path share a filesystem, 0 when distinct.
            HostRootVolumeSharedWithWorktree = "loom.host.root_volume.shared_with_worktree",

            /// Allocated bytes on a measured Codex private workspace volume, by account.
            HostCodexWorkspaceVolumeUsedBytes = "loom.host.codex_workspace_volume.used_bytes",

            /// Allocated bytes across all discovered Codex private workspace volumes.
            HostCodexWorkspaceVolumeTotalUsedBytes =
                "loom.host.codex_workspace_volume.total_used_bytes",

            // Ready-queue depth (Issue #8852, phase 2) — one contiguous block.
            /// Ready issues on the last work-finder tick, labelled `state` and
            /// `reason` (the queue disposition). Never labelled by issue or repo.
            QueueIssues = "loom.queue.issues",

            /// Repos whose ready-issue listing failed on the last tick: a non-zero
            /// value means `loom.queue.issues` is missing their backlog.
            QueueListingFailedRepos = "loom.queue.listing_failed_repos",

            /// Repos whose ready-issue listing came back partial on the last tick
            /// (#11139: a later page failed, the page cap, a mid-walk change): a
            /// non-zero value means `loom.queue.issues` holds only part of their
            /// backlog.
            QueueListingIncompleteRepos = "loom.queue.listing_incomplete_repos",

            /// Ready issues the last work-finder tick listed (`queue.snapshot`'s
            /// `seen`).
            QueueSeen = "loom.queue.seen",

            /// `already_landed` rows on the last tick by evidence, labelled `reason`
            /// (`forge_closed`, `forge_closed_not_planned`, `journal_landed`,
            /// `unknown`; #11858).
            QueueAlreadyLanded = "loom.queue.already_landed",

            /// This host's shard index on the last work-finder tick's dispatch plan,
            /// labelled `shard_count` (#12827). Emitted only when sharding is
            /// configured and the index is known.
            QueueHostShard = "loom.queue.host_shard",

            // ---- Quota burn and pool state (Issue #8857) ------------------------
            /// Uncached input tokens consumed since the previous sample.
            LlmTokensInput = "loom.llm.tokens.input",

            /// Output tokens produced since the previous sample.
            LlmTokensOutput = "loom.llm.tokens.output",

            /// Cache-read input tokens since the previous sample.
            LlmTokensCacheRead = "loom.llm.tokens.cache_read",

            /// Cache-write input tokens since the previous sample.
            LlmTokensCacheWrite = "loom.llm.tokens.cache_write",

            /// Model API responses (distinct message ids) since the previous sample.
            LlmRequests = "loom.llm.requests",

            /// Accounts in a provider's pool, labelled `state` = `usable`/`exhausted`.
            PoolAccounts = "loom.pool.accounts",

            /// 1 when a provider's pool has exhausted accounts and none usable.
            PoolExhausted = "loom.pool.exhausted",

            /// Accounts that became exhausted since the previous sample.
            PoolExhaustions = "loom.pool.exhaustions",

            /// Seconds since the previous sample the pool read as exhausted.
            PoolExhaustedSeconds = "loom.pool.exhausted_seconds",

            /// One pool account's state (Issue #11286): `1` for the state it is in,
            /// `0` otherwise, labelled `provider`, `account` and `state` =
            /// `usable`/`exhausted`.
            PoolAccountState = "loom.pool.account_state",

            /// An API-key seat's declared plan token allowance per window (Issue
            /// #11286), labelled `provider` + `account`. Only where declared.
            PoolPlanTokenLimit = "loom.pool.plan_token_limit",

            /// An API-key seat's declared plan window in seconds (Issue #11286),
            /// labelled `provider` + `account`. Only where declared.
            PoolPlanWindowSeconds = "loom.pool.plan_window_seconds",

            // ---- Reason-classified account marks (Issue #8931) -------------------
            /// Pool accounts marked out of selection since the previous point,
            /// labelled `provider` and `reason` (a closed set — see
            /// `observability::ops::pool_marks::MarkReason`). Never an account name.
            PoolAccountMarks = "loom.pool.account_marks",

            // ---- Worker turnaround and forge stage dwell (Issue #8929) ----------
            /// Seconds from an issue-sweep slot freeing to its refill, summed.
            DispatchSlotTurnaround = "loom.dispatch.slot_turnaround",

            /// Refills counted in `loom.dispatch.slot_turnaround`.
            DispatchSlotTurnaroundSamples = "loom.dispatch.slot_turnaround.samples",

            /// Concurrency slots left idle at the end of a work-finder tick.
            DispatchIdleSlots = "loom.dispatch.idle_slots",

            /// Slot-seconds left idle while dispatchable ready work waited.
            DispatchIdleSlotSeconds = "loom.dispatch.idle_slot_seconds",

            /// Busy agent slots, labelled `role` (#11847): `sweep` for the work
            /// finder's issue sweeps, the role name for role-runner agents.
            DispatchBusySlots = "loom.dispatch.busy_slots",

            /// The shared host budget (`autonomous.workFinder.maxConcurrent`),
            /// which the role runner shares with step dispatch (#17548).
            DispatchRoleMaxConcurrent = "loom.dispatch.role_max_concurrent",

            /// Slots a role run could take now: the shared budget less the
            /// steps and the role runs in flight.
            DispatchRoleIdleSlots = "loom.dispatch.role_idle_slots",

            /// Seconds the oldest live step of a role has been running, labelled
            /// `role` and `pool="step"` (#12873). No point for a role with none.
            DispatchRunningOldestAgeSec = "loom.dispatch.running_oldest_age_sec",

            /// Live steps per running-age bucket, labelled `role`, `pool="step"`
            /// and `age` (`lt_15m` / `15m_1h` / `1h_4h` / `ge_4h`), #12873.
            DispatchRunningByAge = "loom.dispatch.running_by_age",

            /// Live steps per story-point class, labelled `role`, `pool="step"` and
            /// `points` (`1|2|3|5|8|13|unsized`), #12957. A count, never a sum.
            DispatchRunningByPoints = "loom.dispatch.running_by_points",

            /// Items the step tick could draw (weight > 0, after the live claims),
            /// labelled `repo`, sampled every work-finder tick (#11909).
            StepActionable = "loom.step.actionable",

            /// Open items carrying a hold or park label, labelled `repo`,
            /// `artifact`, `hold`, `basis` (#12038, #12369).
            ForgeHoldItems = "loom.forge.hold_items",

            /// Seconds held (from `labels_at`), labelled `repo`, `artifact`,
            /// `hold`, `stat` (#12038, #12369).
            ForgeHoldAgeSeconds = "loom.forge.hold_age_seconds",

            /// Ready-queue rows dropped from a `loom.dispatch.disposition` export
            /// pass, labelled `reason` = `unresolved` (no forge slug) or `truncated`
            /// (over the per-call row cap) — Issue #9222.
            QueueDispositionRowsDropped = "loom.queue.disposition_rows_dropped",

            // ---- GitHub rate limit (Issue #10022) --------------------------------
            /// Requests left in a GitHub rate-limit pool, labelled `resource` and
            /// `account` (the non-secret credential identity).
            GithubRateLimitRemaining = "github.ratelimit.remaining",

            /// Requests spent this window in a pool, labelled `resource`/`account`.
            GithubRateLimitUsed = "github.ratelimit.used",

            /// When a pool's window resets (Unix epoch seconds), `resource`/`account`.
            GithubRateLimitReset = "github.ratelimit.reset",

            /// Job passes skipped because the rate-limit breaker was suppressing,
            /// labelled `reason` = the job (a closed set — see
            /// `observability::ops::ratelimit::Job`).
            GithubRateLimitBreakerSkips = "github.ratelimit.breaker_skips",

            /// Requests the `gh` facade spent since the previous point (W1),
            /// labelled `caller`, `op`, `role`, `account`, `cred_owner`,
            /// `target_owner`, `resource` and `outcome`; a paginated call counts its
            /// pages when known.
            ForgeCalls = "loom.forge.calls",

            /// The `gh` facade's named event counters since the previous point
            /// (`crate::forge_call_stats::counters`), labelled `reason` = the
            /// counter (`facade.cwd_route.disagree`, `repo_facts.redirected`,
            /// `repo_facts.resolver_disagree`): signals that are not forge calls.
            ForgeFacadeEvents = "loom.forge.facade.events",

            // ---- Egress proxy observe mode (Issue #11300) -------------------------
            /// Provider requests the egress proxy observed since the previous point,
            /// labelled `provider`, `account` (the seat), `model`, `role`, `outcome`
            /// (`ok` / `error`) and `reason` (a classified code on an error).
            EgressRequests = "loom.egress.requests",

            /// Tokens the proxy read off provider responses, labelled as
            /// `loom.egress.requests` plus `kind` = `input` / `output` / `cache_read`
            /// / `cache_write`.
            EgressTokens = "loom.egress.tokens",

            /// Summed request latency (send to last byte), seconds.
            EgressLatency = "loom.egress.latency",

            /// Summed time to first response byte, seconds.
            EgressTtft = "loom.egress.ttft",

            // ---- Long-running task liveness (Issue #10414) -----------------------
            /// 1 while a long-running daemon loop beat within its staleness window,
            /// 0 once it went silent or marked itself dead, labelled `task`
            /// (`crate::task_liveness`). Never labelled by repo or issue.
            DaemonTaskAlive = "loom.daemon.task_alive",

            /// Faults a long-running loop survived or died of since the previous
            /// point, labelled `task` and `reason` = `panic` / `overrun` / `exit`.
            DaemonTaskFaults = "loom.daemon.task_faults",

            // ---- Primary writer token freshness (Issue #15327) -------------------
            /// Seconds since the daemon last published its primary writer token,
            /// labelled `owner` (the installation owner). Climbs past ~600 s only
            /// when rotation has stopped.
            DaemonForgeTokenAge = "loom.daemon.forge_token_age",

            /// Seconds until the published primary writer token's `expires_at`
            /// (negative once past), labelled `owner`. Absent when the minter gave
            /// no parseable expiry.
            DaemonForgeTokenRemaining = "loom.daemon.forge_token_remaining",

            /// Unix time of the last primary writer token publication, labelled
            /// `owner`.
            DaemonForgeTokenLastRotation = "loom.daemon.forge_token_last_rotation",

            // ---- IPC request latency (Issue #10765) -------------------------------
            /// Slowest IPC request answered in the interval, seconds from the request
            /// line being read to the response written, labelled `kind` (the
            /// request's wire `type` tag, or `invalid`).
            DaemonIpcLatencyMax = "loom.daemon.ipc.latency_max",

            /// Summed IPC request latency since the previous point, by `kind`.
            DaemonIpcLatency = "loom.daemon.ipc.latency",

            /// IPC requests answered since the previous point, by `kind`.
            DaemonIpcRequests = "loom.daemon.ipc.requests",

            /// `DaemonStatus` builds finished since the previous point, by `outcome`
            /// (`ok` / `panic` / `join_error`). Concurrent status requests share one
            /// build (Issue #10861), so `requests / status_builds` is the coalescing
            /// ratio.
            DaemonIpcStatusBuilds = "loom.daemon.ipc.status_builds",

            // ---- OpenCode start path (Issue #16377) -------------------------------
            /// OpenCode bootstraps that reached `init` since the previous point with
            /// `bootstrapping`→`init` at most `le` seconds (`1`, `5`, `20`, `60`,
            /// `+inf` — a closed set), read from `opencode.log`. Cumulative: a
            /// bootstrap counts in every bucket it fits, so `+inf` is the total
            /// and each lower bucket the part of it that was that fast.
            NativeOpencodeBootstrapBucket = "loom.native.opencode_bootstrap_bucket",

            /// Summed `bootstrapping`→`init` seconds since the previous point; with
            /// the `+inf` bucket count that gives the mean.
            NativeOpencodeBootstrapSeconds = "loom.native.opencode_bootstrap_seconds",

            /// Slowest `bootstrapping`→`init` of the interval, seconds.
            NativeOpencodeBootstrapSecondsMax = "loom.native.opencode_bootstrap_seconds_max",

            // ---- Codex session containers (Issue #10455) ---------------------------
            /// Per session-managed Codex account, one point per `state` ∈ `running`,
            /// `stopped`, `restarting`, `missing`, `stale_mounts`: 1 for the container's current
            /// state, 0 for the rest. Labelled `account` and `container`.
            CodexSessionState = "loom.codex_session.state",

            /// Per session-managed Codex account, one point per `kind` ∈ `hold`,
            /// `drift_removal`: 1 while that on-disk record stands (an operator
            /// `stop`; the reconciler's fail-closed removal for a denied mount),
            /// else 0. Labelled `account` and `container` (#10600).
            CodexSessionRecord = "loom.codex_session.record",

            /// Per session-managed Codex account with a drift verdict, one point per
            /// `kind` ∈ `missing`, `extra`, `denied`: how many workspace paths drift
            /// that way (`extra` excludes `denied`). Labelled `account` and
            /// `container` (#10600).
            CodexSessionMountDrift = "loom.codex_session.mount_drift",

            /// Per session-managed Codex account whose login was read this pass: 1
            /// signed in, 0 signed out. Absent while unknown (container stopped,
            /// docker or the probe unreadable). Labelled `account` and `container`
            /// (#15292).
            CodexSessionLogin = "loom.codex_session.login",

            /// Age in seconds of the operator hold on a held account, by `reason` ∈
            /// `operator_stop`, `other`. Absent when the account is not held or the
            /// hold record cannot be decoded (#15292).
            CodexSessionHoldAge = "loom.codex_session.hold_age",

            /// Per account whose profile hook trust could be assessed, one point per
            /// `state` ∈ `recorded`, `sealed`, `missing`: 1 for the current verdict,
            /// 0 for the rest (#15292).
            CodexSessionHookTrust = "loom.codex_session.hook_trust",

            /// Latest rate-limit utilisation (0–1 fraction) per account, by `kind` ∈
            /// `5h`, `7d`. Absent for a window with no current measurement (#15292).
            CodexSessionQuotaUsed = "loom.codex_session.quota_used",

            /// When the window in `loom.codex_session.quota_used` resets (Unix
            /// seconds), by `kind` ∈ `5h`, `7d`. Absent when the window reports none
            /// (#15292).
            CodexSessionQuotaResetsAt = "loom.codex_session.quota_resets_at",

            /// When the rate-limit reading behind the quota points was taken (Unix
            /// seconds): now for a live probe, the rollout line's time for a local
            /// snapshot (#15292).
            CodexSessionQuotaObservedAt = "loom.codex_session.quota_observed_at",

            /// Unused limit resets the account holds (`availableCount`). Absent when
            /// the Codex CLI does not report it (#15292).
            CodexSessionResetCredits = "loom.codex_session.reset_credits",

            /// When the account's earliest `available` limit reset expires (Unix
            /// seconds). Absent when no credit is available, the Codex CLI reports
            /// no expiry for one, or no live reading was possible (#16308).
            CodexSessionResetCreditExpiresAt = "loom.codex_session.reset_credit_expires_at",

            /// `accounts reset-credit consume` attempts per account, by `outcome`
            /// (`reset`, `nothing_to_reset`, `no_credit`, `already_redeemed`,
            /// `unknown`, `unsupported`, `refused`, or the probe detail for an attempt
            /// that sent nothing): one point per invocation (#16348).
            CodexSessionResetCreditConsumes = "loom.codex_session.reset_credit_consumes",

            /// Per session-managed Codex seat with a container, one point: the
            /// session image it runs. Labelled `account`, `container`,
            /// `state` ∈ `current`, `mismatch`, `unknown` (whether the running
            /// image is the expected one), `kind` ∈ `release`, `latest`,
            /// `digest`, `override`, `explicit`, `version` (the running
            /// image's tag or digest) and `expected` (the expected image's,
            /// or `unknown`) (#17720).
            CodexSessionImage = "loom.codex_session.image",

            /// Session image roll outcomes per seat: one point per recorded
            /// roll attempt, by `outcome` (`rolled`, `deferred`, `failed`,
            /// `kept`), a closed `reason`, the image versions `version` (what
            /// the seat ran) and `expected` (the roll's target), and what the
            /// seat kept (`volume`, `profile`, `credential`) (#17720).
            CodexSessionImageRolls = "loom.codex_session.image_rolls",

            /// Peak memory (`memory.peak`) of one finished agent scope, by `repo`
            /// (#11094).
            AgentScopePeakMemoryBytes = "loom.agent_scope.peak_memory_bytes",

            /// Processes OOM-killed inside finished agent scopes (`memory.events`
            /// `oom_kill`), by `repo` and `role` (#12241). One point per finished
            /// scope that had a kill.
            AgentScopeOomKills = "loom.agent_scope.oom_kills",

            // ---- The GitHub state mirror (2am#4367 P5) ----------------------------
            /// Change-stream pulls that asked the mirror, by `caller` (`wake`),
            /// `repo` (`-`) and `outcome` (`hit`, `error`). The worklist read is
            /// on the tick span (`loom.discovery.worklist.*`), not here.
            ForgeMirrorReads = "loom.forge.mirror.reads",

            /// Changes the mirror's change stream delivered, by `repo` and `kind`.
            ForgeMirrorChanges = "loom.forge.mirror.changes",

            /// Rechecks the daemon asked the mirror for after a claim refusal showed
            /// a stale draw (#12318), by `reason` and `outcome`.
            DiscoveryRecheck = "loom.discovery.recheck",

            /// Summed seconds from a change at the mirror to the pull that saw it,
            /// by `repo` (mean = this / `loom.forge.mirror.changes`).
            ForgeMirrorWakeLatency = "loom.forge.mirror.wake_latency",

            /// Stage-entry answers by `repo` and `kind`, the answering source (`mirror`, `events`,
            /// `created`, `none`), #11897: the step engine's stage-age coverage.
            StageEntryLookups = "loom.stage_entry.lookups",

            /// Public-feed `completion` envelopes the narration sink built, by
            /// `kind` (the trigger: `sweep_exit`, `step`, `reconcile`) and `outcome`
            /// (`narrated`, or `seeded` for a fresh host's silent first pass), #12152.
            FeedCompletions = "loom.feed.completions",

            /// Merge-reconciliation passes, by `outcome` (`ran`, `deferred` while the
            /// rate-limit breaker cools, `failed` when the forge read failed), #12152.
            FeedReconcilePasses = "loom.feed.reconcile_passes",

            /// Step ticks a fleet-dispatch worker ran in fallback, by `reason` (why
            /// fallback began), #12450. Host-level: the resource names the host.
            FleetDispatchFallbackTicks = "loom.fleet_dispatch.fallback_ticks",

            /// The captain's published token-probe cycle (#13942): one point per
            /// account per distinct probe instant, by `account` and `state` (the
            /// probe's verdict) — the fleet-side record of what every worker was
            /// told to converge on.
            TokensFleetProbeAccounts = "loom.tokens.fleet_probe_accounts",

            /// Age of the fleet token-probe snapshot a worker host has applied
            /// (#13942): sample time minus the captain's probe instant. The
            /// fleet-convergence drift signal — equal ages across hosts mean every
            /// worker is reading the same probe.
            TokensFleetProbeAge = "loom.tokens.fleet_probe_age",

            // ---- Fleet dispatch, captain side (Issue #12449) ----------------------
            /// Fleet-dispatch refusals since the previous point, by `kind` (`claim`
            /// for a claim the captain refused, `refuse` for a worker's `refuse`
            /// call) and `reason` (the refusal reason or the `refuse` token).
            FleetDispatchRefusals = "loom.fleet_dispatch.refusals",

            /// Captain rows that hit their TTL since the previous point, by `kind`
            /// (`assignment` for a granted or live row, `hold` for a `claim_lost`
            /// hold).
            FleetDispatchExpired = "loom.fleet_dispatch.expired",

            /// Granted items whose worker then lost the forge order (`refuse` with
            /// `claim_lost`): the split-brain and attended-claim measure.
            FleetDispatchClaimLostAfterGrant = "loom.fleet_dispatch.claim_lost_after_grant",

            /// The captain's rows by `state` (`granted` / `live` per `host`; `held`
            /// with no host), sampled every server sweep (#12873).
            FleetDispatchRows = "loom.fleet_dispatch.rows",

            /// Free slots a host reported in its last fresh heartbeat, by `host`.
            FleetDispatchFreeSlotsReported = "loom.fleet_dispatch.free_slots_reported",

            /// Steps a host listed in its last fresh heartbeat, by `host`.
            FleetDispatchLiveReported = "loom.fleet_dispatch.live_reported",

            /// Seconds the oldest step in a host's last fresh heartbeat has been
            /// running, by `host`; no point when the heartbeat carried no start.
            FleetDispatchOldestLiveAgeSec = "loom.fleet_dispatch.oldest_live_age_sec",
        }
    };
}

/// Expands the `metric_name_table` rows into [`MetricName`] and
/// [`as_str`](MetricName::as_str): one variant and one match arm per row,
/// both naming the row's own wire string.
macro_rules! declare_metric_name {
    ($( $(#[$attr:meta])* $variant:ident = $wire:literal, )+) => {
        /// Every metric name `metric.points` can carry.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
        pub enum MetricName {
            $(
                $(#[$attr])*
                #[serde(rename = $wire)]
                $variant,
            )+
        }

        impl MetricName {
            /// The OTLP metric name.
            #[must_use]
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $wire,)+
                }
            }
        }
    };
}

metric_name_table!(declare_metric_name);

impl MetricName {
    /// Gauge or delta counter.
    #[must_use]
    pub fn kind(self) -> MetricKind {
        match self {
            Self::DispatchDecisions
            | Self::DispatchPrOpenPrefiltered
            | Self::LlmTokensInput
            | Self::LlmTokensOutput
            | Self::LlmTokensCacheRead
            | Self::LlmTokensCacheWrite
            | Self::LlmRequests
            | Self::PoolExhaustions
            | Self::PoolExhaustedSeconds
            | Self::PoolAccountMarks
            | Self::QueueDispatchWait
            | Self::QueueDispatchWaitSamples
            | Self::DispatchSlotTurnaround
            | Self::DispatchSlotTurnaroundSamples
            | Self::DispatchIdleSlotSeconds
            | Self::QueueDispositionRowsDropped
            | Self::GithubRateLimitBreakerSkips
            | Self::ForgeCalls
            | Self::ForgeFacadeEvents
            | Self::EgressRequests
            | Self::EgressTokens
            | Self::EgressLatency
            | Self::EgressTtft
            | Self::DaemonTaskFaults
            | Self::DaemonIpcLatency
            | Self::DaemonIpcRequests
            | Self::DaemonIpcStatusBuilds
            | Self::NativeOpencodeBootstrapBucket
            | Self::NativeOpencodeBootstrapSeconds
            | Self::ForgeMirrorReads
            | Self::ForgeMirrorChanges
            | Self::DiscoveryRecheck
            | Self::ForgeMirrorWakeLatency
            | Self::StageEntryLookups
            | Self::FeedCompletions
            | Self::FeedReconcilePasses
            | Self::AgentScopeOomKills
            | Self::FleetDispatchFallbackTicks
            | Self::FleetDispatchRefusals
            | Self::FleetDispatchExpired
            | Self::FleetDispatchClaimLostAfterGrant
            | Self::CodexSessionResetCreditConsumes
            | Self::CodexSessionImageRolls => MetricKind::DeltaCounter,
            _ => MetricKind::Gauge,
        }
    }

    /// UCUM unit string.
    #[must_use]
    pub fn unit(self) -> &'static str {
        match self {
            Self::DispatchDecisions
            | Self::DispatchCandidates
            | Self::DispatchEligible
            | Self::DispatchPoolItems
            | Self::DispatchExcludedItems
            | Self::QueueStarved
            | Self::QueueStarvedByReason
            | Self::QueueDispatchWaitSamples => "{issue}",
            Self::DispatchMaxConcurrent | Self::DispatchCapTerm => "{sweep}",
            Self::DispatchHeld => "1",
            Self::QueueIssues
            | Self::QueueSeen
            | Self::QueueAlreadyLanded
            | Self::DispatchPrOpenPrefiltered => "{issue}",
            Self::QueueListingFailedRepos | Self::QueueListingIncompleteRepos => "{repository}",
            Self::QueueHostShard => "{shard}",
            Self::LlmTokensInput
            | Self::LlmTokensOutput
            | Self::LlmTokensCacheRead
            | Self::LlmTokensCacheWrite => "{token}",
            Self::LlmRequests => "{request}",
            Self::PoolAccounts | Self::PoolExhaustions | Self::PoolAccountMarks => "{account}",
            Self::PoolExhausted | Self::PoolAccountState => "1",
            Self::PoolExhaustedSeconds | Self::PoolPlanWindowSeconds => "s",
            Self::PoolPlanTokenLimit => "{token}",
            Self::QueueOldestWait | Self::QueueDispatchWait => "s",
            Self::DispatchSlotTurnaround | Self::DispatchIdleSlotSeconds => "s",
            Self::DispatchSlotTurnaroundSamples
            | Self::DispatchIdleSlots
            | Self::DispatchBusySlots
            | Self::DispatchRoleMaxConcurrent
            | Self::DispatchRoleIdleSlots
            | Self::DispatchRunningByAge
            | Self::DispatchRunningByPoints
            | Self::FleetDispatchFreeSlotsReported => "{slot}",
            Self::DispatchRunningOldestAgeSec | Self::FleetDispatchOldestLiveAgeSec => "s",
            Self::FleetDispatchRows => "{row}",
            Self::FleetDispatchLiveReported => "{step}",
            Self::StepActionable | Self::ForgeHoldItems => "{item}",
            Self::ForgeHoldAgeSeconds => "s",
            Self::QueueDispositionRowsDropped => "{issue}",
            Self::GithubRateLimitRemaining | Self::GithubRateLimitUsed => "{request}",
            Self::GithubRateLimitReset => "s",
            Self::GithubRateLimitBreakerSkips => "{pass}",
            Self::ForgeCalls => "{request}",
            Self::ForgeFacadeEvents => "{event}",
            Self::EgressRequests => "{request}",
            Self::EgressTokens => "{token}",
            Self::EgressLatency | Self::EgressTtft => "s",
            Self::DaemonTaskAlive => "1",
            Self::DaemonTaskFaults => "{fault}",
            Self::DaemonForgeTokenAge
            | Self::DaemonForgeTokenRemaining
            | Self::DaemonForgeTokenLastRotation => "s",
            Self::DaemonIpcLatencyMax | Self::DaemonIpcLatency => "s",
            Self::DaemonIpcRequests => "{request}",
            Self::DaemonIpcStatusBuilds => "{build}",
            Self::NativeOpencodeBootstrapBucket => "{bootstrap}",
            Self::NativeOpencodeBootstrapSeconds | Self::NativeOpencodeBootstrapSecondsMax => "s",
            Self::CodexSessionState => "1",
            Self::CodexSessionRecord => "1",
            Self::CodexSessionMountDrift => "{path}",
            Self::CodexSessionLogin | Self::CodexSessionHookTrust | Self::CodexSessionQuotaUsed => {
                "1"
            }
            Self::CodexSessionHoldAge
            | Self::CodexSessionQuotaResetsAt
            | Self::CodexSessionQuotaObservedAt
            | Self::CodexSessionResetCreditExpiresAt => "s",
            Self::CodexSessionResetCredits => "{reset}",
            Self::CodexSessionResetCreditConsumes => "{attempt}",
            Self::CodexSessionImage => "1",
            Self::CodexSessionImageRolls => "{roll}",
            Self::ForgeMirrorReads => "{request}",
            Self::ForgeMirrorChanges => "{change}",
            Self::DiscoveryRecheck => "{request}",
            Self::ForgeMirrorWakeLatency => "s",
            Self::StageEntryLookups => "{lookup}",
            Self::FeedCompletions => "{completion}",
            Self::FeedReconcilePasses => "{pass}",
            Self::AgentScopeOomKills => "{kill}",
            Self::FleetDispatchFallbackTicks => "{tick}",
            Self::TokensFleetProbeAccounts => "{account}",
            Self::TokensFleetProbeAge => "s",
            Self::FleetDispatchRefusals | Self::FleetDispatchClaimLostAfterGrant => "{claim}",
            Self::FleetDispatchExpired => "{assignment}",
            Self::HostRootVolumeSharedWithWorktree => "1",
            _ => "By",
        }
    }

    /// One-line description.
    #[must_use]
    pub fn description(self) -> &'static str {
        match self {
            Self::DispatchDecisions => "Work-finder candidate outcomes per tick, by reason.",
            Self::DispatchCandidates => "Ready candidates seen by the work-finder queue snapshot.",
            Self::DispatchEligible => {
                "Candidates that passed every per-item skip reason this tick: runnable work."
            }
            Self::DispatchHeld => {
                "1 while a rate limit or a workspace hold keeps work out of the tick, by reason."
            }
            Self::DispatchPoolItems => "Items the work finder can draw now, by repo and step.",
            Self::DispatchExcludedItems => {
                "Items the work finder excluded from the draw, by repo and reason."
            }
            Self::DispatchMaxConcurrent => "Dynamic concurrency cap for the work-finder tick.",
            Self::DispatchCapTerm => "The configured, disk and RAM terms of the tick's cap.",
            Self::DispatchPrOpenPrefiltered => {
                "Open-PR skips the pre-filter made with no dispatch attempt."
            }
            Self::QueueOldestWait => "Age of the oldest waiting ready-queue issue, by state.",
            Self::QueueStarved => "Waiting ready-queue issues past the starvation threshold.",
            Self::QueueStarvedByReason => "Starved ready-queue issues by queue disposition.",
            Self::QueueDispatchWait => "Summed queue dwell of the issues dispatched per tick.",
            Self::QueueDispatchWaitSamples => "Issues counted in loom.queue.dispatch_wait.",
            Self::HostMemoryAvailableBytes => "Memory available without swapping.",
            Self::HostMemoryTotalBytes => "Physical memory installed.",
            Self::HostSwapUsedBytes => "Swap space in use.",
            Self::HostSwapTotalBytes => "Swap space configured.",
            Self::HostWorktreeVolumeFreeBytes => "Free space on the worktree-root volume.",
            Self::HostWorktreeVolumeTotalBytes => "Capacity of the worktree-root volume.",
            Self::HostRootVolumeFreeBytes => {
                "Space available to unprivileged processes on `/`."
            }
            Self::HostRootVolumeTotalBytes => "Total capacity of `/`.",
            Self::HostRootVolumeSharedWithWorktree => {
                "1 when `/` and the worktree probe path share a filesystem, 0 when distinct."
            }
            Self::HostCodexWorkspaceVolumeUsedBytes => "Allocated bytes on a Codex workspace volume.",
            Self::HostCodexWorkspaceVolumeTotalUsedBytes => {
                "Allocated bytes on all discovered Codex workspace volumes when fully measured."
            }
            Self::QueueIssues => "Ready issues on the last work-finder tick, by state and reason.",
            Self::QueueListingFailedRepos => "Repos whose ready-issue listing failed last tick.",
            Self::QueueSeen => "Ready issues listed on the last work-finder tick.",
            Self::QueueListingIncompleteRepos => {
                "Repos whose ready-issue listing came back partial last tick."
            }
            Self::QueueAlreadyLanded => "Already-landed ready issues last tick, by evidence.",
            Self::QueueHostShard => "This host's dispatch-plan shard index, by shard count.",
            Self::LlmTokensInput => "Uncached input tokens consumed, by provider and model.",
            Self::LlmTokensOutput => "Output tokens produced, by provider and model.",
            Self::LlmTokensCacheRead => "Cache-read input tokens, by provider and model.",
            Self::LlmTokensCacheWrite => "Cache-write input tokens, by provider and model.",
            Self::LlmRequests => "Model API responses, by provider and model.",
            Self::PoolAccounts => "Enabled pool accounts by provider and state.",
            Self::PoolExhausted => "1 when no account in the provider's pool is usable.",
            Self::PoolExhaustions => "Accounts that became exhausted since the last sample.",
            Self::PoolExhaustedSeconds => "Seconds the provider's pool read as exhausted.",
            Self::PoolAccountState => "1 for the state a pool account is in, else 0.",
            Self::PoolPlanTokenLimit => "Declared plan token allowance per window.",
            Self::PoolPlanWindowSeconds => "Declared plan quota window.",
            Self::PoolAccountMarks => {
                "Pool accounts marked out of selection, by provider and reason."
            }
            Self::DispatchSlotTurnaround => {
                "Seconds from an issue-sweep slot freeing to its refill."
            }
            Self::DispatchSlotTurnaroundSamples => {
                "Refills counted in loom.dispatch.slot_turnaround."
            }
            Self::DispatchIdleSlots => "Concurrency slots idle at the end of a work-finder tick.",
            Self::DispatchIdleSlotSeconds => "Slot-seconds left idle while ready work waited.",
            Self::DispatchBusySlots => {
                "Busy agent slots, by role (sweep, role-runner role, or step role with pool=step)."
            }
            Self::DispatchRoleMaxConcurrent => {
                "The shared host budget (steps and role runs together)."
            }
            Self::DispatchRoleIdleSlots => "Slots free under the shared budget.",
            Self::DispatchRunningOldestAgeSec => {
                "Seconds the oldest live step of a role has been running (pool=step)."
            }
            Self::DispatchRunningByAge => "Live steps per running-age bucket, by role (pool=step).",
            Self::DispatchRunningByPoints => {
                "Live steps per story-point class, by role (pool=step)."
            }
            Self::StepActionable => "Items the step tick could draw this tick, per repo.",
            Self::ForgeHoldItems => {
                "Open items per repo carrying a hold or park label, by artifact, hold and basis."
            }
            Self::ForgeHoldAgeSeconds => {
                "Seconds a hold label has been applied (oldest, p50, p90), by repo, artifact and hold."
            }
            Self::QueueDispositionRowsDropped => {
                "Ready-queue rows dropped from a disposition export pass, by reason."
            }
            Self::GithubRateLimitRemaining => "GitHub API requests left, per bucket.",
            Self::GithubRateLimitUsed => "GitHub API requests spent this window, per bucket.",
            Self::GithubRateLimitReset => "GitHub rate-limit window reset, Unix epoch seconds.",
            Self::GithubRateLimitBreakerSkips => {
                "Job passes skipped by the rate-limit breaker, by job."
            }
            Self::ForgeCalls => {
                "GitHub requests sent by the gh facade, by caller, bucket and outcome."
            }
            Self::ForgeFacadeEvents => {
                "Named gh-facade events that are not forge calls, by reason (counter name)."
            }
            Self::DaemonTaskAlive => "1 while a long-running daemon loop is beating, by task.",
            Self::EgressRequests => "Provider requests observed by the egress proxy, by seat.",
            Self::EgressTokens => "Tokens read off provider responses by the egress proxy.",
            Self::EgressLatency => "Summed egress-proxy request latency, by seat.",
            Self::EgressTtft => "Summed egress-proxy time to first response byte, by seat.",
            Self::DaemonTaskFaults => "Faults of a long-running daemon loop, by task and reason.",
            Self::DaemonForgeTokenAge => {
                "Seconds since the primary writer token was last published, by owner."
            }
            Self::DaemonForgeTokenRemaining => {
                "Seconds until the published primary writer token expires, by owner."
            }
            Self::DaemonForgeTokenLastRotation => {
                "Unix time the primary writer token was last published, by owner."
            }
            Self::DaemonIpcLatencyMax => "Slowest IPC request answered in the interval, by kind.",
            Self::DaemonIpcLatency => "Summed IPC request latency, by request kind.",
            Self::DaemonIpcRequests => "IPC requests answered, by request kind.",
            Self::DaemonIpcStatusBuilds => "DaemonStatus builds finished, by outcome.",
            Self::NativeOpencodeBootstrapBucket => {
                "OpenCode bootstraps that reached init, by upper bound in seconds (cumulative)."
            }
            Self::NativeOpencodeBootstrapSeconds => "Summed OpenCode bootstrapping-to-init seconds.",
            Self::NativeOpencodeBootstrapSecondsMax => {
                "Slowest OpenCode bootstrapping-to-init of the interval."
            }
            Self::CodexSessionState => {
                "Codex session container state per account: 1 for the current state \
                 (running, stopped, restarting, missing, stale_mounts), 0 for the others."
            }
            Self::CodexSessionRecord => {
                "1 while an operator hold or a drift-removal record stands for a Codex \
                 session account, by kind."
            }
            Self::CodexSessionMountDrift => {
                "Workspace paths a Codex session container is missing, mounts extra, or \
                 mounts though denied, by kind."
            }
            Self::CodexSessionLogin => {
                "1 when a Codex session account's login was read as signed in, 0 when \
                 signed out; absent while unknown."
            }
            Self::CodexSessionHoldAge => {
                "Age in seconds of a Codex session account's operator hold, by reason."
            }
            Self::CodexSessionHookTrust => {
                "Codex session account hook trust: 1 for the current state (recorded, \
                 sealed, missing), 0 for the others."
            }
            Self::CodexSessionQuotaUsed => {
                "Latest Codex rate-limit utilisation (0-1) per session account, by window \
                 (5h, 7d)."
            }
            Self::CodexSessionQuotaResetsAt => {
                "When a Codex session account's rate-limit window resets (Unix seconds), \
                 by window."
            }
            Self::CodexSessionQuotaObservedAt => {
                "When the Codex rate-limit reading for a session account was taken (Unix \
                 seconds)."
            }
            Self::CodexSessionResetCredits => {
                "Unused rate-limit resets a Codex session account holds."
            }
            Self::CodexSessionResetCreditExpiresAt => {
                "When a Codex session account's earliest available rate-limit reset expires \
                 (Unix seconds)."
            }
            Self::CodexSessionResetCreditConsumes => {
                "Attempts to spend a Codex reset credit through `accounts reset-credit consume`, \
                 one per invocation, by account and outcome."
            }
            Self::CodexSessionImage => {
                "Codex session seat image: 1 per seat with a container, by running image version, \
                 expected version, kind and whether they match."
            }
            Self::CodexSessionImageRolls => {
                "Session image roll outcomes per Codex seat, by outcome and reason, with the image \
                 versions and what the seat kept."
            }
            Self::AgentScopePeakMemoryBytes => {
                "Peak memory (cgroup memory.peak) of one finished agent scope, by repo."
            }
            Self::AgentScopeOomKills => {
                "Processes OOM-killed inside finished agent scopes, by repo and role."
            }
            Self::ForgeMirrorReads => {
                "Change-stream pulls that asked the GitHub state mirror, by caller, repo and outcome."
            }
            Self::ForgeMirrorChanges => "Changes the state mirror's change stream delivered.",
            Self::DiscoveryRecheck => {
                "Rechecks asked of the state mirror after a stale-draw claim refusal."
            }
            Self::ForgeMirrorWakeLatency => {
                "Summed seconds from a change at the state mirror to the pull that saw it."
            }
            Self::StageEntryLookups => {
                "Stage-entry times the step engine looked up, by repo and answering source (kind)."
            }
            Self::FeedCompletions => {
                "Public-feed completions the narration sink built, by trigger (kind) and outcome."
            }
            Self::FeedReconcilePasses => {
                "Merge-reconciliation passes of the narration sink, by outcome."
            }
            Self::FleetDispatchFallbackTicks => {
                "Step ticks run in fleet-dispatch fallback, by the reason fallback began."
            }
            Self::TokensFleetProbeAccounts => {
                "The captain's published token-probe cycle: one point per account per cycle, by account and state."
            }
            Self::TokensFleetProbeAge => {
                "Age of the fleet token-probe snapshot this host applied (sample time minus the captain's probe)."
            }
            Self::FleetDispatchRefusals => {
                "Fleet-dispatch refusals at the captain, by kind (claim / refuse) and reason."
            }
            Self::FleetDispatchExpired => {
                "Captain assignment rows that hit their TTL, by kind (assignment / hold)."
            }
            Self::FleetDispatchClaimLostAfterGrant => {
                "Captain grants whose worker then lost the forge order (claim_lost)."
            }
            Self::FleetDispatchRows => {
                "Captain assignment rows by state (granted / live by host, held fleet-wide)."
            }
            Self::FleetDispatchFreeSlotsReported => {
                "Free slots a worker host reported in its last fresh heartbeat."
            }
            Self::FleetDispatchLiveReported => {
                "Steps a worker host listed in its last fresh heartbeat."
            }
            Self::FleetDispatchOldestLiveAgeSec => {
                "Seconds the oldest step in a worker host's last fresh heartbeat has run."
            }
        }
    }
}

/// Expands the `metric_name_table` rows into [`ALL_METRIC_NAMES`], the
/// declaration-order list the round-trip test visits, so a new row joins
/// that test by itself.
macro_rules! declare_metric_name_list {
    ($( $(#[$attr:meta])* $variant:ident = $wire:literal, )+) => {
        /// Every [`MetricName`] variant, in declaration order.
        #[cfg(test)]
        pub(crate) const ALL_METRIC_NAMES: &[MetricName] = &[$(MetricName::$variant,)+];
    };
}

metric_name_table!(declare_metric_name_list);

/// One data point's value.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MetricValue {
    Int(i64),
    Double(f64),
}

/// One data point.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricPoint {
    pub name: MetricName,
    pub value: MetricValue,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

impl MetricPoint {
    /// An unlabelled integer point.
    #[must_use]
    pub fn int(name: MetricName, value: i64) -> Self {
        MetricPoint {
            name,
            value: MetricValue::Int(value),
            labels: BTreeMap::new(),
        }
    }

    /// An unlabelled floating-point point.
    #[must_use]
    pub fn double(name: MetricName, value: f64) -> Self {
        MetricPoint {
            name,
            value: MetricValue::Double(value),
            labels: BTreeMap::new(),
        }
    }

    /// Add one label (builder style). Value policy is applied at emit and
    /// again at export; an unallowlisted key is a programming error, caught in
    /// debug builds here and dropped by [`bounded_labels`] in release.
    #[must_use]
    pub fn label(mut self, key: &str, value: impl Into<String>) -> Self {
        debug_assert!(
            OPS_METRIC_LABEL_KEYS.contains(&key),
            "metric label key {key:?} is not in OPS_METRIC_LABEL_KEYS"
        );
        self.labels.insert(key.to_string(), value.into());
        self
    }
}

/// `metric.points` — a batch of points sampled at one instant. Host-level: it
/// references no repository, so it carries no visibility tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricPointsRecord {
    /// When the points were sampled.
    pub captured_at: DateTime<Utc>,
    /// Start of the interval the delta counters in this batch cover (the OTLP
    /// `start_time_unix_nano`). `None` falls back to `captured_at`; gauges
    /// ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_start: Option<DateTime<Utc>>,
    pub points: Vec<MetricPoint>,
}

/// Keep the ordinary allowlisted, short, control-free labels, at most
/// [`MAX_LABELS_PER_POINT`] of them. Scoped provenance is admitted separately
/// with the point's metric and admitted pool available.
#[must_use]
pub fn bounded_labels(labels: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    labels
        .iter()
        .filter(|(key, value)| {
            key.as_str() != STEP_OCCUPANCY_PROCESS_ID
                && OPS_METRIC_LABEL_KEYS.contains(&key.as_str())
                && value.len() <= MAX_LABEL_VALUE_BYTES
                && !value.chars().any(char::is_control)
        })
        .take(MAX_LABELS_PER_POINT)
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn bounded_point_labels(point: &MetricPoint) -> BTreeMap<String, String> {
    let mut labels = bounded_labels(&point.labels);
    // Apply the existing budget first. Provenance can only occupy a spare
    // slot, and only if the point retains its identifying pool dimension.
    if point.name != MetricName::DispatchBusySlots
        || labels.get("pool").is_none_or(|pool| pool != "step")
        || labels.len() == MAX_LABELS_PER_POINT
    {
        return labels;
    }
    if let Some(value) = point
        .labels
        .get(STEP_OCCUPANCY_PROCESS_ID)
        .filter(|value| canonical_process_id(value))
    {
        labels.insert(STEP_OCCUPANCY_PROCESS_ID.to_owned(), value.clone());
    }
    labels
}

fn canonical_process_id(value: &str) -> bool {
    value.len() == 36
        && uuid::Uuid::try_parse(value).is_ok_and(|id| {
            id.get_version_num() == 4
                && id.get_variant() == uuid::Variant::RFC4122
                && id
                    .hyphenated()
                    .encode_lower(&mut uuid::Uuid::encode_buffer())
                    == value
        })
}

impl MetricPointsRecord {
    /// Points with policy applied: at most [`MAX_POINTS_PER_RECORD`], labels
    /// bounded, non-finite doubles dropped.
    #[must_use]
    pub fn bounded_points(&self) -> Vec<MetricPoint> {
        self.points
            .iter()
            .filter(|point| match point.value {
                MetricValue::Int(_) => true,
                MetricValue::Double(value) => value.is_finite(),
            })
            .take(MAX_POINTS_PER_RECORD)
            .map(|point| MetricPoint {
                name: point.name,
                value: point.value,
                labels: bounded_point_labels(point),
            })
            .collect()
    }
}
