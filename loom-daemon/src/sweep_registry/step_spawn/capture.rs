//! A step's end: its outcome line, and the role tick's capture (#11906).
//!
//! #11877 made a role tick journal the listings its agent read (the pick
//! journal) and export its `role_tick.outcome`. Both fired only inside a role
//! tick, and a step is not one: it runs detached in the sweep registry. So a
//! step carries a journal of its own from the spawn (`pick_journal::
//! attach_step`), and its end emits both through the role tick's own emit
//! (`role_tick_telemetry::emit_for_step`, which drains the journal into the
//! role's `pick.decision`), on a detached thread: the transcript scan behind
//! `role_tick.outcome` must not hold the registry lock. The record is marked
//! `source = "step"` with the step's sweep id, so it never counts as a
//! role-runner tick.
//!
//! The session's own word on its step is its last
//! `LOOM_STEP_OUTCOME role=… target=… class=… reason=…` line
//! (`targeted-role-invocation.md`, #11868), read from the step's log after
//! its own dispatch header. The class rides the record's detail and the end
//! log line; the outcome ledger (#11900) consumes it from
//! [`read_outcome_line`]. A text that carries the prefix but is not the
//! step's line is refused for one named check ([`OutcomeLineReject`], #16938):
//! [`outcome_line_verdict`] is the single test both the step's own read and
//! the trace's record of a refused line go through, so they cannot disagree.
//! The line is advisory: the ledger decides with the
//! forge post-state, which this module does not read: the end queues the
//! step ([`super::ended`]) and the work finder's step tick reads the
//! post-state with the lock released (`step_dispatch::step_end`, #11909),
//! passing `None` when that read fails, never a default (#11962), so a failed
//! probe classifies as `failed`, not as the session's word.

use super::failure_facts::{terminal_category, FailureCloseInputs, FailureEvidence, PrRead};
use super::*;
use crate::observability::lifecycle::RoleFailure;
use crate::ram_peaks::ScopeMemory;
use crate::role_runner::RoleTickOutcome;
use crate::telemetry::trace::TraceContext;

use super::ended::{PrRecovery, ProviderRefusal, RateLimitCooldown};

/// The four outcome classes of a targeted step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcomeClass {
    Verdict,
    Noop,
    Refused,
    Failed,
}

impl StepOutcomeClass {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "verdict" => Some(Self::Verdict),
            "noop" => Some(Self::Noop),
            "refused" => Some(Self::Refused),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verdict => "verdict",
            Self::Noop => "noop",
            Self::Refused => "refused",
            Self::Failed => "failed",
        }
    }
}

/// One `LOOM_STEP_OUTCOME` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepOutcomeLine {
    pub role: String,
    pub target: u32,
    pub class: StepOutcomeClass,
    /// The reason token, `snake_case`: a `-` on the line is read as `_`
    /// (#13500), the same fold the Champion outcome word gets, so a Judge
    /// that writes `reason=ci-pending` (the spelling of its own
    /// `lease pr release --skip-reason`) is the contract's `ci_pending`.
    pub reason: String,
}

const OUTCOME_PREFIX: &str = "LOOM_STEP_OUTCOME ";

/// The bound on a recorded outcome `reason` (#14168): the reason is recorded
/// as written (its `-` read as `_`), then truncated to this many `char`s on
/// the span and the record. A later issue may decide a closed vocabulary;
/// until then the bound is the only guard on it.
const REASON_MAX_CHARS: usize = 64;

/// `reason` truncated to [`REASON_MAX_CHARS`] `char`s. Pure.
#[must_use]
fn bound_reason(reason: &str) -> &str {
    match reason.char_indices().nth(REASON_MAX_CHARS) {
        Some((at, _)) => &reason[..at],
        None => reason,
    }
}

/// The outcome-line fields of the text after [`OUTCOME_PREFIX`]: the parser's
/// own checks in its own order, naming the first one a refused line fails
/// (#16938), so a reader that says why a line was refused and the parser that
/// refused it cannot disagree. Pure.
fn outcome_line_fields(rest: &str) -> Result<StepOutcomeLine, OutcomeLineReject> {
    let field = |key: &str| {
        rest.split_whitespace()
            .find_map(|t| t.strip_prefix(key)?.strip_prefix('='))
            .map(crate::step_dispatch::outcome_ledger::token_value)
    };
    let role = field("role").ok_or(OutcomeLineReject::Role)?;
    let target = field("target").ok_or(OutcomeLineReject::TargetMissing)?;
    let target = target
        .parse()
        .map_err(|_| OutcomeLineReject::TargetNotNumber)?;
    let class = field("class").ok_or(OutcomeLineReject::Class)?;
    let class = StepOutcomeClass::parse(class).ok_or(OutcomeLineReject::Class)?;
    Ok(StepOutcomeLine {
        role: role.to_string(),
        target,
        class,
        reason: bound_reason(&field("reason").unwrap_or("").replace('-', "_")).to_string(),
    })
}

/// Parse one outcome line. The prompt's own template
/// (`class=<verdict|noop|refused|failed>`) is not one. The prefix may sit
/// anywhere in the line — bare, backticked, or inside a JSON text event
/// (#14168) — and each field's value is [`token_value`] of its token, so a
/// wrapper's framing characters (`"}`, a literal `\n` escape, a backtick)
/// end the value instead of riding in it. Pure.
#[must_use]
pub fn parse_outcome_line(line: &str) -> Option<StepOutcomeLine> {
    let at = line.find(OUTCOME_PREFIX)?;
    outcome_line_fields(&line[at + OUTCOME_PREFIX.len()..]).ok()
}

/// Why a text carrying `LOOM_STEP_OUTCOME ` is not the outcome line of the
/// step it was read for (#16938): the first check it failed. A closed
/// vocabulary, small enough to `GROUP BY`, and the only thing recorded about a
/// refused line — never the line's own text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeLineReject {
    /// It names no `role`, or one other than the step's.
    Role,
    /// It carries no `target`.
    TargetMissing,
    /// Its `target` is not a number (`target=none`).
    TargetNotNumber,
    /// Its `target` is another item's than the step's.
    TargetMismatch,
    /// It carries no `class`, or one outside the four classes.
    Class,
}

impl OutcomeLineReject {
    /// The wire token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Role => "role",
            Self::TargetMissing => "target_missing",
            Self::TargetNotNumber => "target_not_number",
            Self::TargetMismatch => "target_mismatch",
            Self::Class => "class",
        }
    }
}

/// What one text carrying `LOOM_STEP_OUTCOME ` is to the `(role, item)` step
/// it was read for (#16938).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutcomeLineVerdict {
    /// The step's outcome line: every parser check passed, for this role
    /// and this item.
    Accepted(StepOutcomeLine),
    /// The parser refused it; [`OutcomeLineReject`] says which check it
    /// failed, the role and target match included.
    Rejected(OutcomeLineReject),
}

/// [`parse_outcome_line`]'s checks and [`read_outcome_line`]'s role and
/// target match on one text, saying which check a refused text failed. `None`
/// for a text that carries no `LOOM_STEP_OUTCOME ` prefix at all. Pure.
#[must_use]
pub fn outcome_line_verdict(text: &str, role: &str, item: u32) -> Option<OutcomeLineVerdict> {
    let at = text.find(OUTCOME_PREFIX)?;
    Some(match outcome_line_fields(&text[at + OUTCOME_PREFIX.len()..]) {
        Ok(line) if line.role != role => OutcomeLineVerdict::Rejected(OutcomeLineReject::Role),
        Ok(line) if line.target != item => {
            OutcomeLineVerdict::Rejected(OutcomeLineReject::TargetMismatch)
        }
        Ok(line) => OutcomeLineVerdict::Accepted(line),
        Err(reject) => OutcomeLineVerdict::Rejected(reject),
    })
}

/// The last outcome line in `log` written in `sweep_id`'s own dispatch
/// section — from its dispatch header to the next one or end of log — naming
/// `role` and `item` (#14874). A line of an earlier or later run in the same
/// per-item log, or one for any other role or target, is not this step's.
/// `None` when the log carries no section of this sweep or the session wrote
/// no matching line.
#[must_use]
pub fn read_outcome_line(
    log: &Path,
    sweep_id: &str,
    role: StepRole,
    item: u32,
) -> Option<StepOutcomeLine> {
    use crate::step_dispatch::outcome_ledger::{self, DispatchSection};
    let text = String::from_utf8_lossy(&std::fs::read(log).ok()?).into_owned();
    // A generic outcome line takes precedence over CHAMPION-STEP at span
    // close. On a Champion step it too must come from the terminal reply.
    let terminal;
    let section = if role.role_name() == "champion" {
        terminal = outcome_ledger::champion_dispatch_line(&text, sweep_id)?;
        let line = terminal.trim_matches('`');
        line.strip_prefix(OUTCOME_PREFIX)?;
        line
    } else {
        match outcome_ledger::dispatch_section(&text, sweep_id) {
            DispatchSection::Section(section) => section,
            _ => return None,
        }
    };
    section.lines().rev().find_map(|line| {
        match outcome_line_verdict(line, role.role_name(), item) {
            Some(OutcomeLineVerdict::Accepted(line)) => Some(line),
            _ => None,
        }
    })
}

/// A typed report belongs to the launch's own child. Keep the existing
/// process-status and agent-outcome precedence before using it in the ledger.
#[must_use]
pub(crate) fn launch_rejection_of(
    end: StepEnd,
    line: Option<&StepOutcomeLine>,
    reported: Option<&'static str>,
) -> Option<&'static str> {
    if !matches!(end, StepEnd::Exited(Some(78))) || line.is_some() {
        return None;
    }
    reported
}

/// Resolve the launcher's typed report before consulting the terminal fallback.
#[must_use]
pub(crate) fn step_exit_evidence(
    end: StepEnd,
    line: Option<&StepOutcomeLine>,
    reported_rejection: Option<&'static str>,
    sandbox_unavailable: impl FnOnce() -> bool,
) -> (Option<&'static str>, bool) {
    let launch_rejection = launch_rejection_of(end, line, reported_rejection);
    let sandbox_unavailable = launch_rejection.is_none() && sandbox_unavailable();
    (launch_rejection, sandbox_unavailable)
}

/// Whether the step `sweep_id`'s own Codex terminal record in `log` says its
/// runtime sandbox refused every tool call (`SANDBOX_UNAVAILABLE`, #14455).
/// The record is the adapter's, read from the step's own region of the log
/// (anchored on its sweep id, as the provider-health bridge anchors), never
/// agent prose. An unreadable log is `false`.
#[must_use]
pub(crate) fn sandbox_unavailable_in(log: &Path, sweep_id: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(log) else {
        return false;
    };
    crate::sweep_registry::dispatch_terminal_result(&text, sweep_id).is_some_and(|(result, _)| {
        result.provider == crate::tokens_pool::AccountProvider::Codex
            && result.category == crate::tokens_pool::TerminalClassification::SandboxUnavailable
    })
}

/// Whether the step `sweep_id`'s own dispatch section in `log` shows its
/// OpenCode run ended on the model's output-length cap (#13521): the run's
/// last harness event is a `step_finish` that said `reason=length`, so the
/// session never reached its turn's end and no `LOOM_STEP_OUTCOME` line
/// could follow. Read by [`crate::opencode_finish::run_ended_on_length_cap`],
/// beside the reader of the step's `loom.runtime.finish` spans, so the class
/// and the spans are built from the same events. `false` for another
/// runtime, an unreadable log and a log with no section of this sweep.
pub(crate) fn length_capped_in(log: &Path, sweep_id: &str, runtime: Option<&str>) -> bool {
    if runtime != Some("opencode") {
        return false;
    }
    crate::step_dispatch::outcome_ledger::read_dispatch_region(log, sweep_id)
        .is_some_and(|region| crate::opencode_finish::run_ended_on_length_cap(&region))
}

/// The fast-fail window: the wider of `FAST_FAIL_WINDOW_SECS` and this
/// host's configured `insta_crash_secs` ([`crate::sweep_registry::is_fast_failure`]'s
/// own bound).
pub(crate) fn fast_fail_window(insta_crash_secs: i64) -> std::time::Duration {
    std::time::Duration::from_secs(
        u64::try_from(crate::sweep_registry::FAST_FAIL_WINDOW_SECS.max(insta_crash_secs))
            .unwrap_or(120),
    )
}

/// The reap reason of a step whose end is no verdict on the work — it never
/// reached the model, or its provider ended the run (#14951) — or `None`
/// for one that ran and is answerable for its own end. Such a step is not a
/// Judge pass whose reading of the PR gave no verdict, so its lease reap
/// must not count toward the backstop's hold
/// ([`crate::pr_lease_reap::reason_never_reviewed`]). Only a process that
/// exited qualifies: a timeout spent the whole ceiling and a cancel is the
/// operator's act. In precedence order:
///
/// - `launch_rejected`: the launcher reported a typed rejection
///   ([`launch_rejection_of`]); or the step exited 78 (`EX_CONFIG`, the spawn
///   scripts' preflight refusal — Codex hook trust, an empty token pool) with
///   no outcome line inside the fast-fail window. Those scripts are `exec`ed
///   by the launcher, so their own `exit 78` reaches no typed socket; the
///   window is what proves the run never worked.
/// - the provider refusal's own token: `provider_exhausted` for an exhausted
///   seat (#13966), `rate_limited` for a rate limit the harness never
///   recovered from (#16599). A rate limit may arrive **after** model steps —
///   a Builder that made edits before it has started work — and still ends
///   the run on the provider, not the item; the reason names the refusal and
///   never claims the step was untouched (`launch_rejected` does).
/// - `sandbox_unavailable`: the step's own terminal record said its seat's
///   sandbox refused every tool call (#14455), so it exited 0 having run
///   nothing (#16163) — the evidence the ledger already charges the item
///   nothing for ([`crate::step_dispatch::outcome_ledger::SANDBOX_UNAVAILABLE`]).
///
/// Pure.
pub(crate) fn never_started_reason(
    end: StepEnd,
    line: Option<&StepOutcomeLine>,
    typed_rejection: bool,
    provider_refusal: Option<ProviderRefusal>,
    sandbox_unavailable: bool,
    ran_for: std::time::Duration,
    window: std::time::Duration,
) -> Option<&'static str> {
    use crate::pr_lease_reap::{REASON_LAUNCH_REJECTED, REASON_SANDBOX_UNAVAILABLE};
    if !matches!(end, StepEnd::Exited(_)) {
        return None;
    }
    let fast_preflight_exit =
        end == StepEnd::Exited(Some(78)) && line.is_none() && ran_for < window;
    if typed_rejection || fast_preflight_exit {
        Some(REASON_LAUNCH_REJECTED)
    } else if let Some(refusal) = provider_refusal {
        Some(refusal.reap_reason())
    } else if sandbox_unavailable {
        Some(REASON_SANDBOX_UNAVAILABLE)
    } else {
        None
    }
}

/// The Judge's own pre-claim admission result (#17488). A failed probe or
/// a refusal at a kind, state or claim gate ends the session before review,
/// even when the daemon pre-claimed its lease. Timeouts and cancellations
/// still count.
#[must_use]
pub(crate) fn judge_admission_stop(
    role: StepRole,
    end: StepEnd,
    line: Option<&StepOutcomeLine>,
) -> Option<&'static str> {
    use crate::pr_lease_reap::{pre_review_refusal, REASON_ALREADY_JUDGED, REASON_PROBE_FAILED};

    if role != StepRole::Judge || !matches!(end, StepEnd::Exited(_)) {
        return None;
    }
    let line = line?;
    match (line.class, line.reason.as_str()) {
        (StepOutcomeClass::Failed, REASON_PROBE_FAILED) => Some(REASON_PROBE_FAILED),
        (StepOutcomeClass::Noop, REASON_ALREADY_JUDGED) => Some(REASON_ALREADY_JUDGED),
        (StepOutcomeClass::Refused, reason) => pre_review_refusal(reason),
        _ => None,
    }
}

/// The `reason`s held as `ci_wait`: Judge's `ci_pending` (written
/// `ci-pending` on the line; the parser folds it, #13500), and the Champion
/// `requeued` outcome word. The captain is fed the outcome line's own reason,
/// not the telemetry projection, so a Champion `requeued` holds for any gate
/// (`ci_pending`, `merge_rc<N>`, `pin_missing`): not merged, still approved,
/// retry shortly. A Champion `skipped` stop is not listed and climbs the
/// no-progress ladder — except a typed placement miss (`broker_unavailable`,
/// #16588; `host_checkout_required`, #16710), which releases as its own
/// neutral outcome.
const CI_WAIT_REASONS: [&str; 2] = ["ci_pending", "requeued"];

/// The captain release outcome for a step that ended `class` / `reason`: the
/// class, except that a `noop` waiting on CI is `ci_wait` (#12551), which the
/// captain holds briefly instead of climbing its no-progress ladder; a
/// `failed` whose seat's sandbox refused every tool call is
/// [`crate::fleet_dispatch::table::SANDBOX_UNAVAILABLE_OUTCOME`] (#14506);
/// and a Champion stop whose session could not reach its status broker is
/// [`crate::fleet_dispatch::table::BROKER_UNAVAILABLE_OUTCOME`] (#16588), and
/// one that met a protected merge in a private seat is
/// [`crate::fleet_dispatch::table::HOST_CHECKOUT_REQUIRED_OUTCOME`] (#16710) —
/// all held not at all and charged to no streak: the seat's or the
/// placement's fault, never the item's. Keyed on the line like the ledger, so
/// the two never disagree about one step.
fn release_token(class: &'static str, reason: &str) -> &'static str {
    if class == "noop" && CI_WAIT_REASONS.contains(&reason) {
        crate::fleet_dispatch::table::CI_WAIT_OUTCOME
    } else if class == "failed"
        && reason == crate::step_dispatch::outcome_ledger::SANDBOX_UNAVAILABLE
    {
        crate::fleet_dispatch::table::SANDBOX_UNAVAILABLE_OUTCOME
    } else if class == "noop" && reason == crate::step_dispatch::outcome_ledger::BROKER_UNAVAILABLE
    {
        crate::fleet_dispatch::table::BROKER_UNAVAILABLE_OUTCOME
    } else if class == "noop"
        && reason == crate::step_dispatch::outcome_ledger::HOST_CHECKOUT_REQUIRED
    {
        crate::fleet_dispatch::table::HOST_CHECKOUT_REQUIRED_OUTCOME
    } else {
        class
    }
}

/// The captain release outcome of a step: `failed` becomes
/// [`crate::fleet_dispatch::table::FAST_FAIL_OUTCOME`] for a Builder step that
/// ran under the fast-fail window with a reason that is not environmental
/// (#13919). The window is the ladder's own
/// ([`crate::sweep_registry::is_fast_failure`]): the wider of
/// `FAST_FAIL_WINDOW_SECS` and this host's configured `insta_crash_secs`, so
/// a failure the local ladder counts is never told to the captain as a plain
/// `failed`, which would end the fleet's streak. Anything else passes
/// through. Pure.
///
/// A seat whose sandbox refused every tool call never arrives here as
/// `failed`: [`release_token`] has already given it its own outcome, the one
/// the ladder's own carve-out (`effect_of`) charges nothing (#14506), so it
/// is not this function's to attribute.
pub(crate) fn fast_fail_release_class(
    role: StepRole,
    class: &'static str,
    reason: Option<&str>,
    ran_for: std::time::Duration,
    insta_crash_secs: i64,
) -> &'static str {
    let window = fast_fail_window(insta_crash_secs);
    if role == StepRole::Builder
        && class == "failed"
        && ran_for < window
        && !reason.is_some_and(crate::telemetry::disposition::is_environmental_failure_class)
    {
        crate::fleet_dispatch::table::FAST_FAIL_OUTCOME
    } else {
        class
    }
}

/// The captain release outcome of a step that wrote an outcome line.
pub(crate) fn release_class_of_line(line: &StepOutcomeLine) -> &'static str {
    release_token(line.class.as_str(), &line.reason)
}

/// A late account refusal is tied to this launch's exit and outcome line.
pub(crate) fn seat_busy_exit_reason(
    role: StepRole,
    item: u32,
    end: StepEnd,
    line: Option<&StepOutcomeLine>,
) -> Option<&'static str> {
    use crate::session_exec::refusal::{REFUSAL_EXIT_CODE, SEAT_BUSY_REASON};
    (end == StepEnd::Exited(Some(REFUSAL_EXIT_CODE))
        && line.is_some_and(|outcome| {
            outcome.role == role.role_name()
                && outcome.target == item
                && outcome.class == StepOutcomeClass::Refused
                && outcome.reason == SEAT_BUSY_REASON
        }))
    .then_some(SEAT_BUSY_REASON)
}

/// The captain release outcome of a step that wrote no `LOOM_STEP_OUTCOME`
/// line (#15818): a Builder step whose worktree carries its own
/// `.no-changes-needed` marker concluded a no-op and releases `noop`; any
/// other step releases `fallback`, the class its log or `failed` gives.
/// Pure.
pub(crate) fn unlined_release_class(marker_noop: bool, fallback: &'static str) -> &'static str {
    if marker_noop {
        StepOutcomeClass::Noop.as_str()
    } else {
        fallback
    }
}

/// `log`'s outcome for `(role, item)` in `sweep_id`'s own dispatch section
/// `None` for an unreadable log, a log with no section
/// of this sweep (none, or only other dispatches'), and a section with no
/// matching line.
#[cfg(test)]
pub(crate) fn section_outcome(
    log: &Path,
    sweep_id: &str,
    role: StepRole,
    item: u32,
) -> Option<crate::step_dispatch::outcome_ledger::StepOutcome> {
    section_report(log, sweep_id, role, item).map(|(outcome, _)| outcome)
}

/// [`section_outcome`], with the report a Champion merge step records on its
/// PR lease (#17033).
pub(crate) fn section_report(
    log: &Path,
    sweep_id: &str,
    role: StepRole,
    item: u32,
) -> Option<(
    crate::step_dispatch::outcome_ledger::StepOutcome,
    Option<crate::pr_lease_reap::TypedOutcome>,
)> {
    use crate::step_dispatch::outcome_ledger::{self, DispatchSection};
    let bytes = std::fs::read(log).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    if role.role_name() == "champion" {
        let line = outcome_ledger::champion_dispatch_line(&text, sweep_id)?;
        let outcome_ledger::ChampionReply {
            outcome,
            word,
            reason,
        } = outcome_ledger::parse_champion_reply(&line, role, item)?;
        let lease_outcome = (role == StepRole::ChampionMerge).then(|| {
            let gate = reason
                .as_deref()
                .filter(|_| matches!(word.as_str(), "skipped" | "requeued"))
                .map(|reason| {
                    crate::observability::step_verdict::champion::stop_reason(Some(reason))
                });
            crate::pr_lease_reap::TypedOutcome {
                pr: u64::from(item),
                sweep: sweep_id.to_owned(),
                word,
                gate,
            }
        });
        return Some((outcome, lease_outcome));
    }
    // No section of this sweep in the log — none, or only other
    // dispatches' — so a later dispatch's outcome is not its own.
    let DispatchSection::Section(section) = outcome_ledger::dispatch_section(&text, sweep_id)
    else {
        return None;
    };
    outcome_ledger::parse_outcome_line(section, role, item).map(|outcome| (outcome, None))
}

/// The captain release class of a [`section_outcome`]; `failed` when there
/// is none. Pure.
pub(crate) fn section_release_class(
    outcome: Option<&crate::step_dispatch::outcome_ledger::StepOutcome>,
) -> &'static str {
    outcome.map_or("failed", |o| release_token(o.class.as_str(), &o.reason))
}

/// The release class of a step that wrote no `LOOM_STEP_OUTCOME` line: a
/// Champion step's `CHAMPION-STEP` outcome folded onto the four classes,
/// read in its own dispatch's section of the log (#14874); else `failed`.
#[cfg(test)]
pub(crate) fn release_class_fallback(
    log: &Path,
    sweep_id: &str,
    role: StepRole,
    item: u32,
) -> &'static str {
    section_release_class(section_outcome(log, sweep_id, role, item).as_ref())
}

/// Steps whose exit-time provider feedback classified the launch's failure
/// as a provider refusal (#13966, #16599), keyed by sweep id with its cause
/// and the instant it was noted. Process-global rather than a
/// [`SweepRegistry`] field for the same reason
/// `provider_health_feedback`'s in-run watches are: the bridge runs on the
/// reaper's death pass, a sibling module, and the consumer is this module's
/// `end_step`. An entry is taken (removed) by the step's own end; one no
/// step consumed within an hour ages out, so a sweep that never ends
/// cleanly cannot pin it forever.
type NotedRefusal = (ProviderRefusal, std::time::Instant, Option<RateLimitCooldown>);
static STEP_PROVIDER_REFUSALS: std::sync::Mutex<std::collections::BTreeMap<String, NotedRefusal>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Note that `sweep_id`'s exit-time provider feedback said the api-key seat
/// its launch ran against refused it — exhausted (#13966) or rate-limited
/// past recovery (#16599). Called by the provider-health bridge, for step
/// sweeps only. `cooldown` (#16601) is the rate limit's own mark on the key
/// the launch ran against, which the relaunch waits for; `None` otherwise.
pub(crate) fn note_step_provider_refusal(
    sweep_id: &str,
    refusal: ProviderRefusal,
    cooldown: Option<RateLimitCooldown>,
) {
    let mut entries = STEP_PROVIDER_REFUSALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = std::time::Instant::now();
    entries.retain(|_, (_, noted, _)| {
        now.duration_since(*noted) < std::time::Duration::from_secs(3600)
    });
    entries.insert(sweep_id.to_string(), (refusal, now, cooldown));
}

/// The provider refusal `sweep_id`'s feedback said its seat gave (#13966,
/// #16599), with the rate limit's cooldown on the key (#16601), or `None`.
/// Removes the entry: the answer is read once, by the step's end.
#[must_use]
pub(crate) fn take_step_provider_refusal(
    sweep_id: &str,
) -> Option<(ProviderRefusal, Option<RateLimitCooldown>)> {
    STEP_PROVIDER_REFUSALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(sweep_id)
        .map(|(refusal, _, cooldown)| (refusal, cooldown))
}

/// How a step's process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepEnd {
    /// It exited (the reaper saw it die), with its status when known.
    Exited(Option<i32>),
    /// Cancelled (by an operator or a roll).
    Cancelled,
    /// Killed by the reaper at its role's timeout (B3).
    TimedOut,
}

/// Whether a clean exit of a `role` step with `class` is a non-success: a
/// Builder step that exits 0 without opening a PR (`noop`) or without
/// writing any outcome line (#12500). Other roles' exit 0 is a completion.
fn clean_exit_failure(role: StepRole, class: Option<StepOutcomeClass>) -> Option<CleanExit> {
    if role != StepRole::Builder {
        return None;
    }
    match class {
        Some(StepOutcomeClass::Noop) => Some(CleanExit::NoPr),
        None => Some(CleanExit::NoOutcomeLine),
        Some(_) => None,
    }
}

#[derive(Clone, Copy)]
enum CleanExit {
    NoPr,
    NoOutcomeLine,
}

/// The role tick outcome a step's end maps to. The session's `failed`
/// class, a non-zero exit, a timeout and a cancel are failures, and so is a
/// Builder step that ends without a PR (`noop`, or no outcome line at all,
/// #12500); anything else completed. Pure.
#[must_use]
pub fn tick_outcome(
    role: StepRole,
    end: StepEnd,
    line: Option<&StepOutcomeLine>,
) -> RoleTickOutcome {
    let class = line.map(|l| l.class);
    let reason = line.map_or("", |l| l.reason.as_str());
    let clean = clean_exit_failure(role, class);
    match (end, class) {
        (StepEnd::TimedOut, _) => RoleTickOutcome::Failure("step timed out".to_string()),
        (StepEnd::Cancelled, _) => RoleTickOutcome::Failure("step cancelled".to_string()),
        (_, Some(StepOutcomeClass::Failed)) => {
            RoleTickOutcome::Failure(format!("step outcome failed: {reason}"))
        }
        (StepEnd::Exited(Some(code)), _) if code != 0 => {
            RoleTickOutcome::Failure(format!("step exited {code}"))
        }
        (StepEnd::Exited(None), None) => {
            RoleTickOutcome::Failure("step exited, status unknown".to_string())
        }
        _ => match clean {
            Some(CleanExit::NoPr) => RoleTickOutcome::Failure(format!("no_pr: {reason}")),
            Some(CleanExit::NoOutcomeLine) => {
                RoleTickOutcome::Failure("step exited without an outcome line".to_string())
            }
            None => RoleTickOutcome::Success,
        },
    }
}

/// A `step-no-outcome-line` failure of a step that did open a PR (#13521)
/// becomes `step-no-outcome-line-pr-opened`; any other failure is unchanged.
/// The tick outcome stays a `Failure`: only the dashboard class splits.
#[must_use]
pub(crate) fn no_outcome_line_with_pr(failure: RoleFailure) -> RoleFailure {
    use crate::observability::lifecycle::step;
    if failure.class() == step::NO_OUTCOME_LINE.class {
        step::NO_OUTCOME_LINE_PR_OPENED.failure(failure.exit_code())
    } else {
        failure
    }
}

/// A `step-no-outcome-line` failure of a Builder step that opened no PR and
/// whose run the harness ended on the model's output-length cap (#13521)
/// becomes `step-no-outcome-line-length-capped`; any other failure is
/// unchanged, so a PR known keeps its own class. The tick outcome stays a
/// `Failure`: only the class splits, so the cap is countable apart from a
/// session that ended its turn without the line.
#[must_use]
pub(crate) fn no_outcome_line_length_capped(failure: RoleFailure) -> RoleFailure {
    use crate::observability::lifecycle::step;
    if failure.class() == step::NO_OUTCOME_LINE.class {
        step::NO_OUTCOME_LINE_LENGTH_CAPPED.failure(failure.exit_code())
    } else {
        failure
    }
}

/// #17036: the failure of a Builder step whose pushed, PR-less branch its
/// claim release tried to put in a PR. A PR the daemon opened is the step's
/// result whatever the session wrote (`lifecycle::step::PR_RECOVERED`); a
/// recovery that was refused only renames the no-PR classes the end already
/// gave the exit (`lifecycle::step::NO_PR_PUSHED_BRANCH`) — a cause on
/// record that says more, a provider refusal or the session's own `failed`,
/// stays. The exit code rides along. Pure.
#[must_use]
pub(crate) fn recovered_pr_failure(failure: RoleFailure, recovery: PrRecovery) -> RoleFailure {
    use crate::observability::lifecycle::step;
    let code = failure.exit_code();
    match recovery {
        PrRecovery::Opened(_) => recovery.step_site().failure(code),
        PrRecovery::Refused
            if matches!(
                failure.class(),
                c if c == step::NO_PR.class || c == step::NO_OUTCOME_LINE.class
            ) =>
        {
            recovery.step_site().failure(code)
        }
        PrRecovery::Refused => failure,
    }
}

/// The closed-vocabulary failure behind a failed [`tick_outcome`] (#12480):
/// `Some` exactly when `tick_outcome` is a `Failure`, one class per branch.
/// The exit code rides `exit_code`, never the class. A step whose provider
/// feedback said its api-key seat refused the launch (`provider_refusal`,
/// #13966, #16599) carries that refusal's class instead of its exit shape —
/// the provider, not the session, ended the run, which is the story an
/// operator needs — but only where the end is a failure at all (the
/// invariant above), and never on a cancel, where the operator's own act
/// stays the story. Pure.
#[must_use]
pub fn step_failure(
    role: StepRole,
    end: StepEnd,
    line: Option<&StepOutcomeLine>,
    provider_refusal: Option<ProviderRefusal>,
) -> Option<RoleFailure> {
    use crate::observability::lifecycle::step;
    let class = line.map(|l| l.class);
    let failure = match (end, class) {
        (StepEnd::TimedOut, _) => Some(step::TIMED_OUT.failure(None)),
        (StepEnd::Cancelled, _) => Some(step::CANCELLED.failure(None)),
        (_, Some(StepOutcomeClass::Failed)) => Some(step::OUTCOME_FAILED.failure(None)),
        (StepEnd::Exited(Some(code)), _) if code != 0 => {
            Some(step::EXIT_NONZERO.failure(Some(code)))
        }
        (StepEnd::Exited(None), None) => Some(step::STATUS_UNKNOWN.failure(None)),
        (StepEnd::Exited(code), _) => match clean_exit_failure(role, class) {
            Some(CleanExit::NoPr) => Some(step::NO_PR.failure(code)),
            Some(CleanExit::NoOutcomeLine) => Some(step::NO_OUTCOME_LINE.failure(code)),
            None => None,
        },
    };
    if let Some(refusal) =
        provider_refusal.filter(|_| failure.is_some() && end != StepEnd::Cancelled)
    {
        let code = match end {
            StepEnd::Exited(code) => code,
            StepEnd::TimedOut | StepEnd::Cancelled => None,
        };
        return Some(refusal.step_site().failure(code));
    }
    failure
}

/// The scope's memory facts behind a step's death at its memory ceiling
/// (#16273): `Some(memory)` when the step's end is SIGKILL-shaped — exit 137,
/// the shell's `128 + 9`, the wrapper's code for a CLI the kernel killed and
/// the reaper's for a leader it saw die — and `memory` says the scope ran
/// into its ceiling ([`ScopeMemory::hit_ceiling`]). A timeout, a cancel or
/// any other exit is the clock's, the operator's or the session's own story,
/// whatever its scope did; `None` too for a run with no scope to read (until
/// #16272 those have no per-step cgroup). Pure.
#[must_use]
pub(crate) fn step_memory_ceiling(
    end: StepEnd,
    memory: Option<&ScopeMemory>,
) -> Option<ScopeMemory> {
    matches!(end, StepEnd::Exited(Some(137)))
        .then(|| memory.filter(|m| m.hit_ceiling()).copied())
        .flatten()
}

/// The code a [`StepEnd`] exited with, when it exited with one.
#[must_use]
pub(crate) fn exit_code_of(end: StepEnd) -> Option<i32> {
    match end {
        StepEnd::Exited(code) => code,
        StepEnd::TimedOut | StepEnd::Cancelled => None,
    }
}

/// A step's outcome as the span close and the `role_tick.outcome` record
/// carry it (#12362, #14168): the class and the bounded reason of its
/// `LOOM_STEP_OUTCOME` line, or `none` with an empty reason when it wrote no
/// parseable line — "no outcome" is a countable value, not an absence. Pure.
#[must_use]
pub(crate) fn step_outcome_projection(line: Option<&StepOutcomeLine>) -> (String, String) {
    match line {
        Some(l) => (l.class.as_str().to_string(), l.reason.clone()),
        None => ("none".to_string(), String::new()),
    }
}

/// Everything the end-of-step emit needs, read out of the registry.
#[derive(Debug, Clone)]
pub(crate) struct StepCapture {
    pub(crate) root: PathBuf,
    pub(crate) role: StepRole,
    pub(crate) item: u32,
    pub(crate) sweep_id: SweepId,
    pub(crate) trace_context: Option<TraceContext>,
    pub(crate) started_at: DateTime<Utc>,
    pub(crate) outcome: RoleTickOutcome,
    /// The advisory `LOOM_STEP_OUTCOME` class and reason (#12362), which
    /// `outcome` collapses.
    pub(crate) step_outcome: Option<(String, String)>,
    pub(crate) failure: Option<RoleFailure>,
    pub(crate) model: String,
    pub(crate) effort: String,
    /// The step-engine stage, the wire [`StepRole`] name (#14048) — finer
    /// than the role name the record's `role` field folds Champion's two
    /// stages onto.
    pub(crate) stage: String,
    /// The step's own per-item log (#14048): the source of its `# LOOM_LAUNCH`
    /// record, resolved-runtime marker and native session ids. The per-role
    /// log a role tick reads is wrong for a step.
    pub(crate) log_path: PathBuf,
    pub(crate) runtime: Option<String>,
    /// The usage the step's close read (#16734), reused by the per-model
    /// usage spans; `None` when the close read none, and the capture reads.
    pub(crate) usage: Option<crate::role_tick_telemetry::StepUsageRead>,
}

/// Emit the role tick's capture for one finished step: its journal drained
/// into the role's `pick.decision`, and its `role_tick.outcome`. Blocking.
pub(crate) fn emit_step_capture(capture: &StepCapture) {
    crate::observability::pick_journal::adopt(
        &capture.root,
        crate::observability::pick_journal::step_path(&capture.root, &capture.sweep_id),
    );
    crate::role_tick_telemetry::emit_for_step_with_usage(
        &capture.root,
        capture.role.role_name(),
        capture.started_at,
        &capture.outcome,
        Some(crate::role_tick_telemetry::ResolvedLaunch::new(&capture.model, &capture.effort)),
        crate::role_tick_telemetry::StepTelemetry {
            failure: capture.failure.clone(),
            sweep_id: &capture.sweep_id,
            trace_context: capture.trace_context.as_ref(),
            step_outcome: capture.step_outcome.clone(),
            item: (capture.item, capture.role.acts_on_pr()),
            stage: &capture.stage,
            log_path: &capture.log_path,
            runtime: capture.runtime.as_deref(),
        },
        capture.usage.clone(),
    );
}

impl SweepRegistry {
    /// Whether a step's death was a model-limit kill with a rung left to step
    /// down to (#13905, `model_limit_kill`), updating that module's memo. The
    /// kill is only possible for an exit that is not a clean zero, not a
    /// timeout or cancel (the operator's or the clock's act, not the
    /// provider's), and that wrote no verdict line.
    fn observe_model_limit_kill(
        &self,
        sweep_id: &str,
        item: u32,
        role: StepRole,
        log_path: &Path,
        end: StepEnd,
        line: Option<&StepOutcomeLine>,
    ) -> bool {
        use super::super::model_limit_kill::{observe_step_end, EndKind};
        let died = matches!(end, StepEnd::Exited(code) if code != Some(0))
            && !line.is_some_and(|l| l.class == StepOutcomeClass::Verdict);
        let killed = observe_step_end(
            &self.config.workspace_root,
            item,
            role.role_name(),
            log_path,
            if died { EndKind::Died } else { EndKind::Clean },
        );
        if killed {
            log::info!(
                "sweep_registry: {role} step {sweep_id} on #{item} died on a model limit; \
                 charged to the provider, not the item (#13905)"
            );
        }
        killed
    }

    /// A step ended (`release_dead_step`, or found dead at startup with no
    /// entry): reap the leases it still listed, then emit its capture off the
    /// lock. Returns its outcome line.
    pub(crate) fn end_step(
        &mut self,
        sweep_id: &str,
        item: u32,
        role: StepRole,
        started_at: DateTime<Utc>,
        end: StepEnd,
        handle: Option<&crate::sweep_registry::resume_handle::ResumeHandle>,
    ) -> Option<StepOutcomeLine> {
        let end = if super::timeout::take_timed_out(sweep_id) {
            StepEnd::TimedOut
        } else {
            end
        };
        let rejection = self
            .launch_rejections
            .remove(sweep_id)
            .and_then(crate::worker_spawn::rejection::Receiver::reason);
        // #17036: what the claim release did with a Builder's pushed, PR-less
        // branch. Taken here, so the step's every record reads one answer.
        let recovery = self.builder_pr_recoveries.remove(sweep_id);
        let info = self.entries.get(sweep_id);
        let log_path =
            info.map_or_else(|| self.compute_step_log_path(item, role), |i| i.log_path.clone());
        let line = read_outcome_line(&log_path, sweep_id, role, item);
        let (launch_rejection, sandbox_unavailable) =
            step_exit_evidence(end, line.as_ref(), rejection, || {
                sandbox_unavailable_in(&log_path, sweep_id)
            });
        let mut reservation = self.pending_doctor_grants.remove(sweep_id);
        let grant_refusal = super::settle_grant_preflight(
            &mut reservation,
            &log_path,
            &format!("sweep_id={sweep_id}"),
            matches!(end, StepEnd::Exited(_)),
            launch_rejection.is_some(),
        );
        let line = if sandbox_unavailable {
            Some(StepOutcomeLine {
                role: role.role_name().to_string(),
                target: item,
                class: StepOutcomeClass::Failed,
                reason: crate::step_dispatch::outcome_ledger::SANDBOX_UNAVAILABLE.to_string(),
            })
        } else {
            line
        };
        // #13966 / #16599: the exit-time provider feedback (run by the reaper
        // just before this) said the seat refused the launch — exhausted, or
        // rate-limited past recovery — so the launch died on the provider:
        // the release says so instead of `failed`, and the item is charged
        // nothing. A model-limit kill (#13905) is the same shape of death.
        // Update the fallback memo on every end, including an ordinary seat refusal.
        let model_limit_kill =
            self.observe_model_limit_kill(sweep_id, item, role, &log_path, end, line.as_ref());
        let (noted, rate_limit) = take_step_provider_refusal(sweep_id)
            .map_or((None, None), |(refusal, cooldown)| (Some(refusal), cooldown));
        let provider_refusal = noted.or(model_limit_kill.then_some(ProviderRefusal::Exhausted));
        // #16601: only a rate limit's own cooldown waits for a relaunch.
        let rate_limit =
            rate_limit.filter(|_| provider_refusal == Some(ProviderRefusal::RateLimited));
        let refused =
            provider_refusal.map_or(String::new(), |r| format!(" (provider {})", r.label()));
        // A Champion merge lease still records its reply alongside a daemon
        // failure such as sandbox_unavailable (#17033).
        let section = (line.is_none() || role == StepRole::ChampionMerge)
            .then(|| section_report(&log_path, sweep_id, role, item))
            .flatten();
        let unlined = section
            .as_ref()
            .filter(|_| line.is_none())
            .map(|(outcome, _)| outcome);
        // #17033: a Champion step's word is its `CHAMPION-STEP` line, never a
        // `LOOM_STEP_OUTCOME` one, so the end log names that section outcome
        // where it used to log `none` for a step that had reported on its item.
        let reported = line.as_ref().map_or_else(
            || unlined.map_or("none".to_string(), |o| format!("{} {}", o.class.as_str(), o.reason)),
            |l| format!("{} {}", l.class.as_str(), l.reason),
        );
        log::info!(
            "sweep_registry: {role} step {sweep_id} ended ({end:?}), outcome {reported}{refused} (#11906)"
        );
        // #12450: a granted step's assignment ends with the step, its outcome
        // class the release's outcome (no line reads as `failed`). A no-op
        // for a step the captain never granted. #12541: a Champion step
        // writes no `LOOM_STEP_OUTCOME` line, only its `CHAMPION-STEP` one,
        // so its class is that line's fold; before, every Champion release
        // read `failed`, and the captain's no-progress hold would have held
        // a triage that did move its PR. #13966: a provider-exhaustion step
        // releases `provider_exhausted` — not progress, but not the item's
        // fault — so the captain holds nothing and the next draw (which
        // falls through to the next runtime) may take it at once. #16599: a
        // rate-limited step releases `rate_limited` to the same nothing. No
        // cancel carve-out, unlike `step_failure`: a cancelled step never
        // reaches the provider feedback that sets the flag
        // (`reaper::finish_cancel` does not run it), so it keeps its own
        // release.
        // #16273: the scope's memory facts at the death, read while its
        // cgroup may still exist — for a SIGKILL-shaped end only, the one
        // shape they can explain. The step's sweep id names the scope
        // (`spawn-claude.sh` names it from the item id); a run with no scope
        // reads nothing.
        let scope_memory = matches!(end, StepEnd::Exited(Some(137)))
            .then(|| super::super::resume_handle::scope_unit_of(sweep_id))
            .flatten()
            .and_then(|unit| crate::ram_peaks::scope_memory_at_end(&unit));
        let memory_ceiling = step_memory_ceiling(end, scope_memory.as_ref());
        let seat_busy = seat_busy_exit_reason(role, item, end, line.as_ref());
        // #15818: a Builder that concluded with its marker alone wrote no
        // line. Its claim release reads the marker as a no-op; the captain is
        // told the same, so a fast deliberate no-op is never counted toward
        // the fleet-wide fast-fail park (#13919).
        let marker_noop = line.is_none()
            && role == StepRole::Builder
            && crate::sweep_registry::restore_to_ready::step_noop_marker(
                &self.config.workspace_root,
                item,
                started_at,
            )
            .is_some();
        let release_class = if let Some(reason) = seat_busy {
            reason
        } else if let Some(refusal) = provider_refusal {
            refusal.release_outcome()
        } else {
            line.as_ref().map_or_else(
                || unlined_release_class(marker_noop, section_release_class(unlined)),
                release_class_of_line,
            )
        };
        // #13919: an issue-attributable fast failure of a Builder step is told
        // to the captain apart from a plain `failed`, so it counts the fleet-wide
        // streak. Same window and carve-outs as the ladder's (`effect_of`,
        // `is_environmental_failure_class`); a progressing release never is,
        // and neither is a provider refusal nor a sandbox refusal (#14506:
        // already its own outcome, never a `failed` here).
        let ran_for = (Utc::now() - started_at).to_std().unwrap_or_default();
        // #14951: a step that never reached the model reaps with its own
        // reason, so a Judge's reap writes no no-verdict record for it.
        // #16163: so does a step whose sandbox refused every tool call — the
        // same evidence the ledger and the captain release are keyed on.
        // #16599: so does one its provider ended, after model steps or
        // before them: the reap reason is the refusal's own token.
        let never_started = never_started_reason(
            end,
            line.as_ref(),
            launch_rejection.is_some(),
            provider_refusal,
            sandbox_unavailable,
            ran_for,
            fast_fail_window(self.quarantine_config.insta_crash_secs),
        );
        let mut release_class = fast_fail_release_class(
            role,
            release_class,
            line.as_ref().map(|l| l.reason.as_str()),
            ran_for,
            self.quarantine_config.insta_crash_secs,
        );
        // #16722: the outcome line's reason (or its section's fold), which
        // decides whether a no-progress release sends the claim's inputs, and
        // a Champion `requeued` / `skipped` stop's gate: only a wait that
        // ends on an input the fingerprint reads sends them. A seat or
        // provider refusal has its own token and sends none.
        let mut release_reason = if seat_busy.is_some() || provider_refusal.is_some() {
            None
        } else {
            line.as_ref()
                .map(|l| l.reason.as_str())
                .or_else(|| unlined.map(|o| o.reason.as_str()))
        };
        // #17036: a PR the daemon opened from the session's pushed branch is
        // the step's verdict, so the captain reads progress (#12450), never a
        // no-progress release for an item that moved.
        if let Some((class, reason)) = recovery.and_then(PrRecovery::release_outcome) {
            release_class = class;
            release_reason = Some(reason);
        }
        let release_gate = unlined.and_then(|o| o.champion_gate.as_deref());
        // #16601: a rate-limited step's relaunch waits for the refused key's
        // cooldown on this host, in the worktree the session left, so the
        // captain holds the item for the host until then instead of ending
        // the row. A 1310, a busy seat and an unknown cooldown end it as before.
        let relaunch_in_s = (release_class == crate::fleet_dispatch::table::RATE_LIMITED_OUTCOME)
            .then_some(rate_limit.as_ref())
            .flatten()
            .map(|cooldown| {
                crate::step_dispatch::rate_limit_retry::wait_secs(
                    cooldown.resets_at,
                    Utc::now().timestamp(),
                )
            });
        // #17691: a merge step that ends `rejected` says a criterion failed,
        // not that the PR left the merge queue. The step tick's settle reads
        // the PR with this lock released, routes a base conflict to Doctor and
        // then releases (`step_dispatch::conflict_rejection`). Until then the
        // captain's row keeps every host off the PR.
        let settles_later = !self.config.skip_label_flip
            && unlined.as_ref().is_some_and(|o| {
                release_reason == Some(o.reason.as_str())
                    && crate::step_dispatch::conflict_rejection::is_rejection(role, o)
            });
        if settles_later {
            crate::fleet_dispatch::worker::defer_release(sweep_id);
        } else {
            crate::fleet_dispatch::worker::release_with_relaunch(
                sweep_id,
                release_class,
                release_reason,
                release_gate,
                relaunch_in_s,
            );
        }
        if !self.config.skip_label_flip {
            let reason = grant_refusal
                .map(|_| crate::pr_lease_reap::REASON_LAUNCH_REJECTED)
                .or(seat_busy)
                .or(never_started)
                // #17488: the Judge's own gate stopped it before its claim.
                .or(judge_admission_stop(role, end, line.as_ref()))
                .unwrap_or(match end {
                    StepEnd::TimedOut => crate::pr_lease_reap::REASON_TIMEOUT,
                    StepEnd::Cancelled => "cancelled",
                    StepEnd::Exited(_) => "exited",
                });
            if role == StepRole::Builder {
                self.yield_finished_builder_lease(item, sweep_id, reason);
            }
            let typed = section.as_ref().and_then(|(_, lease)| lease.as_ref());
            self.reap_step_leases(sweep_id, reason, typed);
            // #17576: a lease comment still deferred is no longer wanted.
            crate::pr_lease_reap::clear_deferred(&self.config.workspace_root, sweep_id);
        }
        let hold_observation = self.step_hold_observations.remove(sweep_id);
        if !self.config.skip_label_flip {
            super::ended::push(
                &self.config.workspace_root,
                super::ended::EndedStep {
                    sweep_id: sweep_id.to_string(),
                    item,
                    role,
                    log_path: log_path.clone(),
                    ran_for: (Utc::now() - started_at).to_std().unwrap_or_default(),
                    timed_out: end == StepEnd::TimedOut,
                    provider_refusal,
                    launch_rejection,
                    sandbox_unavailable,
                    attempt: super::ended::AttemptEvidence {
                        termination: end.into(),
                        // The id the Builder lease publishes, so an operator can match
                        // the lease and this notice (and the host's publication setting holds).
                        host: self.published_host_id(),
                        // Measured at process end, before the lease lookup above.
                        ran_for,
                        log: log_path
                            .strip_prefix(&self.config.workspace_root)
                            .unwrap_or(&log_path)
                            .display()
                            .to_string(),
                        launch_rejected: never_started
                            == Some(crate::pr_lease_reap::REASON_LAUNCH_REJECTED),
                        memory_ceiling,
                        // #16802: the route the attempt ran on, when its
                        // launch reported one.
                        runtime: info
                            .map(|i| i.runtime.clone())
                            .filter(|runtime| runtime != crate::sweep_registry::UNKNOWN_TOKEN_NAME),
                        pr_recovery: recovery,
                        hold_observation,
                        // #16601: the rate limit's cooldown on the key, for
                        // the relaunch the ledger arms.
                        rate_limit,
                    },
                },
            );
        }
        let outcome = tick_outcome(role, end, line.as_ref());
        let failed = matches!(outcome, RoleTickOutcome::Failure(_));
        // #13169: a Builder step that reported a PR names it on its close.
        // #13521: so does a clean-exit Builder step that wrote no line, to
        // tell "PR opened, no line" from "no PR, no line". An unreadable PR
        // stays unknown, so that case keeps the `no-outcome-line` class.
        // #16734: a failed Builder step reads it too — whether a PR is open
        // is one of the artifact facts its close carries.
        // #17036: a PR the claim release opened is known without a read.
        let pr_read = (role == StepRole::Builder
            && (failed
                || match line.as_ref() {
                    Some(l) => l.class == StepOutcomeClass::Verdict,
                    None => matches!(end, StepEnd::Exited(Some(0))),
                }))
        .then(|| self.builder_pr_state(item))
        .flatten();
        let pr_number = recovery
            .and_then(PrRecovery::opened_pr)
            .or_else(|| pr_read.and_then(PrRead::number));
        let mut failure = step_failure(role, end, line.as_ref(), provider_refusal);
        if pr_number.is_some() {
            failure = failure.map(no_outcome_line_with_pr);
        }
        if let Some(recovery) = recovery {
            failure = failure.map(|f| recovered_pr_failure(f, recovery));
        }
        // #13521: no line and no PR reads how the run ended. A session the
        // harness ended on the model's output-length cap never reached its
        // turn's end: not a session that skipped the Completion step. A PR
        // known, a pushed branch or a cause on record keeps its class;
        // another runtime or an unreadable log keeps `no-outcome-line`.
        let length_capped = role == StepRole::Builder
            && line.is_none()
            && pr_number.is_none()
            && matches!(end, StepEnd::Exited(Some(0)))
            && length_capped_in(&log_path, sweep_id, info.map(|i| i.runtime.as_str()));
        if length_capped {
            failure = failure.map(no_outcome_line_length_capped);
        }
        // #16273: a death at the scope's memory ceiling is `memory-ceiling`
        // on both vocabularies — `role_tick.outcome` here and the `loom.sweep`
        // close below — ahead of the exit shape and of a provider exhaustion.
        let ceiling_failure = memory_ceiling
            .as_ref()
            .map(|memory| RoleFailure::memory_ceiling(memory, exit_code_of(end)));
        if let Some(at_ceiling) = &ceiling_failure {
            failure = Some(at_ceiling.clone());
        }
        // #12253: the step's `loom.sweep` span ends here, with the outcome
        // its `role_tick.outcome` reports, not at the next restart's orphan
        // recovery. Local journal writes only, so it runs under the lock.
        // #14234: the post-state the claim release noted, if it ran before
        // this end. Peeked, not taken: `step_end::settle` still classifies
        // with it. `Some(None)` (a failed read) is no post-state.
        let post = super::ended::peek_post(&self.config.workspace_root, sweep_id).flatten();
        // #14898: the Judge verdict of record, onto the root at its close.
        // Computed here, under the lock, from the same step-scoped evidence
        // the detached drain will read — the step's journal file (peeked,
        // never taken, so the drain's input stays intact) and the step's own
        // dispatch's section of its log. Local reads only: no forge request
        // holds the registry lock. Any other role closes as before.
        let verdict = (role == StepRole::Judge)
            .then(|| {
                crate::observability::step_verdict::judge_verdict_of_record(
                    crate::observability::step_verdict::StagedStep {
                        sweep_id: sweep_id.to_string(),
                        step: role,
                        item,
                        end,
                        log: log_path.clone(),
                        hold_auth_before: None,
                    },
                    Some(&crate::observability::pick_journal::peek_step(
                        &self.config.workspace_root,
                        sweep_id,
                    )),
                )
            })
            .flatten();
        let (result, mut close) = super::span::sweep_close(
            end,
            line.as_ref(),
            &outcome,
            role,
            info.map(|i| i.runtime.as_str()),
            info.and_then(|i| i.model.as_deref()),
            info.and_then(|i| i.effort.as_deref()),
            self.step_points(sweep_id),
            pr_number,
            length_capped,
            provider_refusal,
            post,
            verdict.as_ref(),
            // #16720: only a Champion step's section outcome rides its close;
            // every other role closes as before.
            unlined.filter(|_| role.role_name() == "champion"),
            // #16802: a Builder step escalated to Codex says so on its close.
            self.step_escalations.remove(sweep_id).as_ref(),
        );
        // #16273: the same class on the `loom.sweep` close, with the scope's
        // peak and limit beside it; the exit code the close already carries
        // stays.
        if let Some(at_ceiling) = &ceiling_failure {
            close.extend(at_ceiling.attributes());
        }
        let pid = info.map(|i| i.pid);
        let roll_stopped =
            pid.and_then(crate::observability::lifecycle::roll_interruption::take_stopped);
        // #16652: this dispatch's own log region (header to the next header),
        // read once here. #16734: the failure facts below — usage, launch
        // settings and the stderr tail — read that same selection, so a
        // retry never reads another attempt's lines.
        let session = self.session_evidence(sweep_id, Some(&log_path), handle);
        // #16734: a failure's close says why the step stopped, and a
        // non-success Builder's close says whether it left work behind, which
        // model ran, and what it cost. A planned roll interruption is not a
        // failure, so it carries neither `failure_category` nor `step.stderr`.
        let mut step_usage = None;
        let facts_evidence = (failed && roll_stopped.is_none()).then(|| FailureEvidence {
            cancelled: end == StepEnd::Cancelled,
            timed_out: end == StepEnd::TimedOut,
            memory_ceiling: memory_ceiling.is_some(),
            model_limit_kill,
            provider_refusal,
            launch_rejection,
            sandbox_unavailable,
            build_gate_failed: false,
            terminal: terminal_category(&log_path, sweep_id),
            outcome_class: line.as_ref().map(|l| l.class),
            outcome_reason: line.as_ref().map(|l| l.reason.as_str()),
        });
        if facts_evidence.is_some() || (roll_stopped.is_some() && role == StepRole::Builder) {
            let (journal_launch, build_gate_failed) = self.step_journal_failure_facts(sweep_id);
            let facts_evidence = facts_evidence.map(|evidence| FailureEvidence {
                build_gate_failed,
                ..evidence
            });
            let (attrs, usage) = self.failure_close_attributes(
                FailureCloseInputs {
                    sweep_id,
                    role,
                    item,
                    log_path: &log_path,
                    section: session.log_region.as_deref(),
                    window: (started_at, Utc::now()),
                    step_runtime: info.map(|i| i.runtime.as_str()),
                },
                facts_evidence.as_ref(),
                pr_read,
                journal_launch,
            );
            close.extend(attrs);
            step_usage = usage;
        }
        if matches!(end, StepEnd::Exited(Some(0)))
            && session.runtime.as_deref() == Some("claude")
            && line.is_none()
            && unlined.is_none()
        {
            let unresolved = !marker_noop
                && verdict.is_none()
                && pr_number.is_none()
                && session
                    .log_region
                    .as_deref()
                    .is_some_and(|section| super::span::only_command_error(section, role, item));
            close.insert(
                "loom.step.missing_outcome.reason".into(),
                if unresolved {
                    super::UNRESOLVED
                } else {
                    "no_outcome_line"
                }
                .into(),
            );
        }
        // #18035: what the step-end pass is removing. After every other
        // attribute, so the wait for it delays nothing else.
        if let Some(bytes) =
            crate::run_target_dir::sweep_end::take_step_bytes(&self.config.workspace_root, sweep_id)
        {
            for (key, value) in [
                ("loom.step.reclaimed.run_target_bytes", bytes.run_target_bytes),
                ("loom.step.reclaimed.scratch_bytes", bytes.scratch_bytes),
            ] {
                if let Some(value) = value {
                    close.insert(key.into(), value.to_string());
                }
            }
        }
        let close_for_stderr = (failed && roll_stopped.is_none()).then(|| close.clone());
        let trace_context = self.close_step_span_with_roll(
            sweep_id,
            pid,
            roll_stopped,
            result,
            close,
            &session.as_ref(),
        );
        if let Some(ref closed_attrs) = close_for_stderr {
            self.emit_step_stderr(
                sweep_id,
                role,
                item,
                pr_number,
                session.log_region.as_deref(),
                closed_attrs,
                trace_context.clone(),
            );
        }
        // Hermetic fixtures (no forge) keep their tests free of the detached
        // transcript scan; the capture itself is tested directly.
        if !self.config.skip_label_flip {
            let capture = StepCapture {
                root: self.config.workspace_root.clone(),
                role,
                item,
                sweep_id: sweep_id.to_string(),
                trace_context,
                started_at,
                outcome,
                step_outcome: Some(step_outcome_projection(line.as_ref())),
                failure,
                model: info.and_then(|i| i.model.clone()).unwrap_or_default(),
                effort: info.and_then(|i| i.effort.clone()).unwrap_or_default(),
                stage: role.as_str().to_string(),
                log_path: log_path.clone(),
                runtime: info.map(|i| i.runtime.clone()),
                usage: step_usage,
            };
            // #12027: the step's verdict record reads its log at the drain.
            let staged = crate::observability::step_verdict::StagedStep {
                sweep_id: sweep_id.to_string(),
                step: role,
                item,
                end,
                log: log_path,
                hold_auth_before: self.step_hold_auth(sweep_id),
            };
            let spawned = std::thread::Builder::new()
                .name("step-capture".to_string())
                .spawn(move || {
                    crate::observability::step_verdict::stage_step(staged);
                    emit_step_capture(&capture);
                });
            if let Err(e) = spawned {
                log::warn!("sweep_registry: {sweep_id}: no capture thread ({e})");
            }
        }
        line
    }
}
