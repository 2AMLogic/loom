//! Work-finder tick telemetry (Issue #8860): one `loom.dispatch.tick` span per
//! tick, plus the tick's candidate outcomes as `loom.dispatch.decisions` delta
//! counters labelled with an explicit `reason` (split by capacity wait since
//! #17721, beside the `loom.dispatch.held{reason}` gauges of the holds that
//! keep work out of those reasons), and (Issue #8907) one
//! `loom.dispatch.admission` child span per `dispatch()` attempt.
//!
//! Everything here is derived from the [`TickReport`] the tick already
//! produces for `loom-daemon health` (#4761), so the exported reasons cannot
//! disagree with the per-tick summary log line. The mapping is pure;
//! [`record_tick`] is the only side effect, and it returns before building
//! anything when no ops sink is registered.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, Utc};

use crate::telemetry::ops::{MetricName, MetricPoint};
use crate::telemetry::queue_repo::QueueRepoRef;
use crate::telemetry::trace::{SpanName, SpanRecord, SpanStatus, TraceAttributes, TraceContext};
use crate::work_finder::halt_cause::HaltCause;
use crate::work_finder::{Admission, CapacityWait, TickReport};

/// Every `reason` label value, paired with its [`TickReport`] counter. Zero
/// counters are not emitted. `error` counts failed dispatches and failed
/// ready-issue listings.
///
/// The typed-refusal counters (#8907) are subsets of `skipped_backoff`
/// (`lease_order_lost`) and `errors` (`token_selection_failed`,
/// `claim_collision`, `claim_lock_held`), so their parents are reported net of
/// them: every candidate lands in exactly one reason.
///
/// The capacity waits (#17721) are [`CapacityWait::ALL`]: `capacity` is a
/// full slot alone, and each other wait that it used to cover has its own
/// reason. They sum to `deferred_capacity`, the log line's and `health`'s
/// `deferred-capacity`.
#[must_use]
pub fn decision_counts(report: &TickReport) -> [(&'static str, usize); 26] {
    let classified_errors =
        report.refused_token_selection + report.refused_claim_collision + report.refused_claim_lock;
    [
        ("dispatched", report.dispatched),
        ("labeled", report.skipped_labeled),
        ("in_flight", report.skipped_in_flight),
        ("quarantined", report.skipped_quarantined),
        ("workspace_commands_missing", report.skipped_workspace_commands_missing),
        ("pr_open", report.skipped_pr_open),
        (
            "backoff",
            report
                .skipped_backoff
                .saturating_sub(report.refused_lease_order),
        ),
        ("pr_open_backoff", report.skipped_pr_open_backoff),
        ("noop_cooldown", report.skipped_noop_cooldown),
        ("declined", report.skipped_declined),
        ("prless_retry", report.skipped_prless_retry),
        ("already_landed", report.skipped_already_landed),
        ("already_closed", report.skipped_already_closed),
        ("recheck_interval", report.skipped_recheck_interval),
        ("host_constraint", report.skipped_host_constraint),
        // Capacity waits (#17721) — one contiguous block, `CapacityWait::ALL`.
        ("capacity", report.waits(CapacityWait::Slots)),
        ("rate_limited", report.deferred_rate_limited),
        ("spawn_wait", report.deferred_spawn_wait),
        ("write_held", report.deferred_write_held),
        ("draw_stopped", report.deferred_stopped),
        ("build_backoff", report.deferred_build_backoff),
        ("error", report.errors.saturating_sub(classified_errors)),
        // Typed dispatch refusals (Issue #8907) — one contiguous block.
        ("lease_order_lost", report.refused_lease_order),
        ("token_selection_failed", report.refused_token_selection),
        ("claim_collision", report.refused_claim_collision),
        ("claim_lock_held", report.refused_claim_lock),
    ]
}

/// The tick's single outcome, first match wins:
///
/// | value | when |
/// |---|---|
/// | `dispatched` | at least one sweep started |
/// | `halted_<cause>` | the hold covered the tick's work (#11857: every workspace with candidates was held, or every workspace when none had any; see [`TickReport::note_halts`]) and every held workspace names one cause, e.g. `halted_main_red`, `halted_drain` (#11649; see [`halted_result`]) |
/// | `halted` | held, but by several causes or by none named (`loom.dispatch.halt_causes` lists them) |
/// | `error` | a dispatch or listing failed and nothing started |
/// | `build_backoff_held` | the build back-off (#9410) deferred at least one candidate |
/// | `no_eligible_work` | no ready candidates at all |
/// | `rate_limit_held` | a GitHub rate limit waited at least one candidate (#17721): the breaker stopped the tick's spawns, or a writer route is exhausted. The same token a tick the breaker skipped whole reads on `pick.decision` (#12083) |
/// | `write_held` | a held content-creating write waited at least one candidate (#17721) |
/// | `capacity_full` | candidates waited on a full slot |
/// | `spawn_wait` | candidates waited on a running spawn (#17721) |
/// | `draw_stopped` | the draw stopped short of candidates while a slot stayed free (#17721) |
/// | `all_skipped` | every candidate was skipped for a per-issue reason |
///
/// A partial hold (#11857: [`TickReport::halt_partial`]) falls through to the
/// rows below it: one held repo no longer masks why the others dispatched
/// nothing. Its causes stay on `loom.dispatch.halt_causes` and its size on
/// `loom.dispatch.held_roots`.
#[must_use]
pub fn tick_result(report: &TickReport) -> &'static str {
    if report.dispatched > 0 {
        "dispatched"
    } else if report.halted && !report.halt_partial {
        halted_result(&report.halt_causes)
    } else if report.errors > 0 {
        "error"
    } else if report.deferred_build_backoff > 0 {
        // Keyed on an actual deferral, not on `build_backoff_held` (#10624):
        // since the hold is per repo, one repo can stay engaged for days, and
        // "any repo held" would mask every idle, capacity-full or failed tick
        // as a back-off hold.
        "build_backoff_held"
    } else if report.seen == 0 {
        "no_eligible_work"
    } else if report.rate_limited() {
        crate::observability::pick_decision::RATE_LIMIT_HELD
    } else if report.deferred_write_held > 0 {
        "write_held"
    } else if report.waits(CapacityWait::Slots) > 0 {
        "capacity_full"
    } else if report.deferred_spawn_wait > 0 {
        "spawn_wait"
    } else if report.deferred_stopped > 0 {
        "draw_stopped"
    } else {
        "all_skipped"
    }
}

/// A held tick's result (#11649), from the distinct causes it recorded. Until
/// #11649 every hold read `halted_main_red`, so a tick held only by a disk
/// reservation or a drain was reported as a red `main`. Now one cause names
/// itself, `halted_<cause token>` — so a red `main` still reads
/// `halted_main_red` — and several causes read the neutral `halted`, the
/// causes themselves on `loom.dispatch.halt_causes`. A cause-less hold (a
/// caller that attributes none) reads `halted` too: it never guesses
/// `main_red`.
#[must_use]
pub fn halted_result(causes: &[HaltCause]) -> &'static str {
    match causes {
        [cause] => match cause {
            HaltCause::MainRed => "halted_main_red",
            HaltCause::GatePending => "halted_gate_pending",
            HaltCause::TokenPool => "halted_token_pool",
            HaltCause::PreflightAdvisory => "halted_preflight_advisory",
            HaltCause::Drain => "halted_drain",
            HaltCause::WriteScope => "halted_write_scope",
            HaltCause::InstallIncompatible => "halted_install_incompatible",
            HaltCause::DaemonTooOld => "halted_daemon_too_old",
            HaltCause::MaintainOnly => "halted_maintain_only",
            HaltCause::WeightZero => "halted_weight_zero",
            HaltCause::LinkRootMissing => "halted_link_root_missing",
            HaltCause::DiskFloor => "halted_disk_floor",
        },
        _ => "halted",
    }
}

fn int(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// The completed tick's metric points: non-zero decision counters, the cap
/// gauge and the held gauges. The candidate and eligible gauges travel with
/// the queue snapshot.
#[must_use]
pub fn tick_points(report: &TickReport, max_concurrent: usize) -> Vec<MetricPoint> {
    let mut points: Vec<MetricPoint> = decision_counts(report)
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(reason, count)| {
            MetricPoint::int(MetricName::DispatchDecisions, int(count)).label("reason", reason)
        })
        .collect();
    points.push(MetricPoint::int(MetricName::DispatchMaxConcurrent, int(max_concurrent)));
    points.extend(held_points(report.rate_limited(), &report.halt_causes));
    points
}

/// The `reason` of `loom.dispatch.held` for a GitHub rate limit (#17721).
pub const HELD_RATE_LIMITED: &str = "rate_limited";

/// One `loom.dispatch.held{reason}` point per reason, `0` included (#17721):
/// `rate_limited` (a rate limit held work out of the tick), then every
/// [`HaltCause`] token (a workspace is held by it). These are the holds that
/// keep work out of the tick's reasons entirely — the breaker can skip the
/// tick before it lists, and a held workspace is never listed — so unlike
/// `loom.dispatch.decisions` they are exported as a gauge of their own, on
/// every tick, and a missing series means only that the host stopped
/// exporting.
#[must_use]
pub fn held_points(rate_limited: bool, causes: &[HaltCause]) -> Vec<MetricPoint> {
    let point = |reason: &str, held: bool| {
        MetricPoint::int(MetricName::DispatchHeld, i64::from(held)).label("reason", reason)
    };
    std::iter::once(point(HELD_RATE_LIMITED, rate_limited))
        .chain(
            HaltCause::ALL
                .into_iter()
                .map(|cause| point(cause.as_str(), causes.contains(&cause))),
        )
        .collect()
}

/// Export a tick the breaker skipped whole (#12083) as its `loom.dispatch.held`
/// points with `rate_limited` set (#17721), so the skip is told from a tick
/// that listed nothing. Nothing else is exported for it: no decisions, no
/// `eligible` (nothing was evaluated) and no `max_concurrent`, which the
/// stale-finder alert reads once per *completed* tick.
pub fn record_rate_limit_skip(at: DateTime<Utc>) {
    super::emit_metrics_at(|| held_points(true, &[]), at);
}

/// The context of the tick span that starts at `started_at` (#12256): known
/// before the tick runs, so the tick's forge calls can be parented to it
/// ([`crate::gh_invocation::telemetry::enter_parent`]). Pure.
#[must_use]
pub fn tick_context(started_at: DateTime<Utc>) -> TraceContext {
    TraceContext::derived(
        SpanName::DispatchTick.as_str(),
        &[&crate::telemetry::trace::instant(started_at)],
    )
}

/// The tick's span: its own sampled root trace covering `started_at..ended_at`,
/// its ID derived from the tick's start instant.
#[must_use]
pub fn tick_span(
    report: &TickReport,
    max_concurrent: usize,
    started_at: DateTime<Utc>,
    ended_at: DateTime<Utc>,
) -> SpanRecord {
    let result = tick_result(report);
    let attributes: TraceAttributes = [
        ("loom.dispatch.result", result.to_string()),
        ("loom.dispatch.seen", report.seen.to_string()),
        ("loom.dispatch.dispatched", report.dispatched.to_string()),
        ("loom.dispatch.errors", report.errors.to_string()),
        ("loom.dispatch.max_concurrent", max_concurrent.to_string()),
        ("loom.dispatch.held_roots", report.held_roots.to_string()), // #11857
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect();
    let mut attributes = attributes;
    if !report.halt_causes.is_empty() {
        // #11649: every cause a held tick recorded, comma-joined in
        // `HaltCause::ALL` order; absent on a tick nothing held.
        let causes: Vec<&str> = report.halt_causes.iter().map(|c| c.as_str()).collect();
        attributes.insert("loom.dispatch.halt_causes".to_string(), causes.join(","));
    }
    if let Some(kind) = report.error_kind() {
        // #11973: why `loom.dispatch.errors` is non-zero, from a fixed set
        // (`work_finder::tick_report::error_kind`); absent on a clean tick.
        attributes.insert("loom.dispatch.error_kind".to_string(), kind.to_string());
    }
    crate::telemetry::trace::provenance::stamp(&mut attributes);
    SpanRecord {
        context: tick_context(started_at),
        parent_span_id: None,
        name: SpanName::DispatchTick,
        started_at,
        ended_at: ended_at.max(started_at),
        status: if result == "error" {
            SpanStatus::Error
        } else {
            SpanStatus::Ok
        },
        attributes,
        events: Vec::new(),
        links: Vec::new(),
    }
}

/// One `loom.dispatch.admission` child span per `dispatch()` attempt the
/// tick made (Issue #8907), parented to `tick` (the tick's own span) and
/// clamped inside it. Attributes: `loom.issue`, `loom.dispatch.admission_result`
/// and `loom.dispatch.reason` (the `loom.dispatch.decisions` reason), plus
/// `loom.repo`/`loom.repo.visibility` (Issue #9222) when `repo_refs` has an
/// entry for the admission's `workspace_idx` — omitted, never a local path,
/// when it does not — and the candidate's queue position (Issue #9669):
/// `loom.queue.candidate_rank` (1-indexed position in the shaped pass-2
/// candidate order) and `loom.queue.total_candidates` (its length), present
/// only when the tick recorded a plan order that names this admission — a
/// single-workspace tick records none.
///
/// A `pr_open` admission (the #4123 guard's skip) in a repo `lockouts` says
/// is locked also carries that repo's lockout attributes (Issue #9674):
/// `lockout.frozen_candidates_count`, `lockout.frozen_points_sum` and
/// `lockout.duration_seconds` — the same facts the
/// `loom.dispatch.disposition` span for the same refusal carries, on the
/// tick-time span an operator reaches first.
#[must_use]
pub fn admission_spans(
    report: &TickReport,
    tick: &SpanRecord,
    repo_refs: &HashMap<usize, QueueRepoRef>,
    lockouts: &HashMap<String, crate::observability::ops::lockout::RepoLockout>,
) -> Vec<SpanRecord> {
    let candidate_ranks: HashMap<(usize, u32), u32> = report
        .plan_order
        .iter()
        .zip(1u32..)
        .map(|(key, position)| (*key, position))
        .collect();
    let total_candidates = report.plan_order.len();
    report
        .admissions
        .iter()
        .map(|admission| {
            let started_at = admission.started_at.clamp(tick.started_at, tick.ended_at);
            let mut attributes: TraceAttributes = [
                ("loom.issue", admission.issue.to_string()),
                ("loom.dispatch.admission_result", admission.result.to_string()),
                ("loom.dispatch.reason", admission.reason.to_string()),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect();
            if let Some(repo_ref) = repo_refs.get(&admission.workspace_idx) {
                attributes.insert("loom.repo".to_string(), repo_ref.repo.clone());
                attributes.insert(
                    "loom.repo.visibility".to_string(),
                    repo_ref.visibility.as_str().to_string(),
                );
                // Issue #9674: stamp the repo's lockout weight on the very
                // admission spans the open-PR guard produced.
                if admission.reason == "pr_open" {
                    if let Some(lockout) = lockouts.get(&repo_ref.repo) {
                        attributes.insert(
                            "lockout.frozen_candidates_count".to_string(),
                            lockout.backlog.candidates.to_string(),
                        );
                        attributes.insert(
                            "lockout.frozen_points_sum".to_string(),
                            i64::try_from(lockout.backlog.points)
                                .unwrap_or(i64::MAX)
                                .to_string(),
                        );
                        if let Some(secs) = lockout.duration_secs {
                            attributes
                                .insert("lockout.duration_seconds".to_string(), secs.to_string());
                        }
                    }
                }
            }
            if let Some(rank) = candidate_ranks.get(&(admission.workspace_idx, admission.issue)) {
                attributes.insert("loom.queue.candidate_rank".to_string(), rank.to_string());
                attributes.insert(
                    "loom.queue.total_candidates".to_string(),
                    int(total_candidates).to_string(),
                );
            }
            crate::telemetry::trace::provenance::stamp(&mut attributes);
            SpanRecord {
                context: tick.context.derived_child(&[
                    SpanName::DispatchAdmission.as_str(),
                    &admission.issue.to_string(),
                    &crate::telemetry::trace::instant(started_at),
                ]),
                parent_span_id: Some(tick.context.span_id.clone()),
                name: SpanName::DispatchAdmission,
                started_at,
                ended_at: admission.ended_at.clamp(started_at, tick.ended_at),
                status: if admission.result == "error" {
                    SpanStatus::Error
                } else {
                    SpanStatus::Ok
                },
                attributes,
                events: Vec::new(),
                links: Vec::new(),
            }
        })
        .collect()
}

/// The workspace roots referenced by `admissions` and by `report`'s ready-
/// queue rows, resolved through the synchronous
/// [`super::super::repo_ref::cached_repo_ref`] cache the collector populates
/// on its own cadence (Issue #9222). Never shells out itself — a root not yet
/// resolved this process is simply absent from the map, which
/// [`admission_spans`] reads as "omit `loom.repo`". The queue rows are in the
/// resolution set (Issue #9674) so a repo whose candidates were all refused
/// pre-dispatch still resolves, keeping the lockout aggregation slug-keyed.
fn resolved_repo_refs(
    admissions: &[Admission],
    queue: &[crate::work_finder::ready_queue::TickQueueRow],
    roots: &[PathBuf],
) -> HashMap<usize, QueueRepoRef> {
    let mut resolved = HashMap::new();
    let idxs = admissions
        .iter()
        .map(|a| a.workspace_idx)
        .chain(queue.iter().map(|r| r.key.workspace_idx));
    for idx in idxs {
        if resolved.contains_key(&idx) {
            continue;
        }
        let Some(root) = roots.get(idx) else {
            continue;
        };
        // #11858: before the collector's first pass, the checkout's origin.
        if let Some(repo_ref) = super::super::repo_ref::cached_repo_ref(&root.display().to_string())
            .or_else(|| super::dispatch_facts::fallback_repo_ref(root))
        {
            resolved.insert(idx, repo_ref);
        }
    }
    resolved
}

/// A tick's completion instant paired with its trace context.
type TickContext = (DateTime<Utc>, TraceContext);

/// The most recently recorded tick's completion instant and trace context, so
/// `ops::disposition` (Issue #9222) can parent its spans to the same tick when
/// its summary's `at` matches, and emit roots otherwise (a restart, or a
/// sample that lands between two ticks). Read via [`last_tick_context`],
/// written only by [`record_tick`].
static LAST_TICK: OnceLock<Mutex<Option<TickContext>>> = OnceLock::new();

fn last_tick_slot() -> &'static Mutex<Option<TickContext>> {
    LAST_TICK.get_or_init(|| Mutex::new(None))
}

/// The `(completed_at, trace_context)` of the most recent tick this process
/// exported, or `None` before the first one.
#[must_use]
pub fn last_tick_context() -> Option<TickContext> {
    last_tick_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Export one completed tick: its span, one admission span per dispatch
/// attempt, and its metric points. Returns immediately when no ops sink is
/// registered (observability off, or no OTLP exporter). `completed_at` is the
/// same instant the work-finder's `publish_tick` stamps on the tick's
/// [`crate::types::WorkFinderTickSummary::at`], so `ops::disposition` can tell
/// whether a later sample's summary is this exact tick (see
/// [`last_tick_context`]). `roots` names each admission's workspace (Issue
/// #9222); empty for the single-workspace loop, exactly like every other
/// `roots` parameter in this package.
pub fn record_tick(
    report: &TickReport,
    max_concurrent: usize,
    started_at: DateTime<Utc>,
    completed_at: DateTime<Utc>,
    roots: &[PathBuf],
) {
    let Some(sink) = super::global_ops_sink() else {
        return;
    };
    // Issue #9674: aggregate this tick's pr-open-skip rows per repo, advance
    // the global lockout clock at the tick boundary (insert-if-absent; the
    // disposition sampler is the clearing authority), and stamp the repo's
    // weight on the guard's own `pr_open` admission spans below. A workspace
    // whose listing failed this tick is absent from `report.queue` without
    // that being evidence of a cleared lock — mirror the disposition sampler's
    // failed-repo discipline (unresolvable roots are dropped, the same
    // accepted edge case its own `failed_slugs` documents).
    let repo_refs = resolved_repo_refs(&report.admissions, &report.queue, roots);
    // #11139: a partial listing is no evidence of a cleared lock either.
    let failed: Vec<String> = report
        .listing_not_whole()
        .iter()
        .filter_map(|idx| repo_refs.get(idx).map(|r| r.repo.clone()))
        .collect();
    let lockouts = crate::observability::ops::lockout::sample(
        report.queue.iter().filter_map(|row| {
            let slug = repo_refs.get(&row.key.workspace_idx)?.repo.as_str();
            let disposition = row.disposition?;
            Some((slug, disposition, row.story_points))
        }),
        &failed,
        completed_at,
    );
    let mut tick = tick_span(report, max_concurrent, started_at, completed_at);
    // #11858: the cap, pre-filtered skips and held repos.
    let cap = super::dispatch_facts::published_cap().filter(|c| c.configured == max_concurrent);
    let held = super::dispatch_facts::current_halted_repos();
    tick.attributes
        .extend(super::dispatch_facts::tick_attributes(report, cap, held));
    sink.emit_metrics_since(super::dispatch_facts::tick_points(report, cap), Some(started_at));
    for span in admission_spans(report, &tick, &repo_refs, &lockouts) {
        sink.emit_span(span);
    }
    *last_tick_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some((completed_at, tick.context.clone()));
    sink.emit_span(tick);
    // The alert uses DispatchMaxConcurrent as the once-per-tick completion
    // signal. Its timestamp also identifies the completed queue batch.
    sink.emit_metrics_over(tick_points(report, max_concurrent), Some(started_at), completed_at);
}
