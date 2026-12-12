//! The **provider health feedback** bridge: after a sweep's child exits,
//! read the log it already wrote and persist what it says about the account
//! it spawned against — before any reaper retry/failover decision.
//!
//! One seam, two runtimes:
//!
//! | Runtime | Reads | Writes |
//! |---|---|---|
//! | `codex` | the adapter's `LOOM_TERMINAL_RESULT` | `tokens_pool::health` (#8277) |
//! | native (`pi`/`opencode`) | `# LOOM_LAUNCH` + the harness's error events | the API-key pool's bad marks (#8424 item 1) |
//!
//! Both halves are post-hoc readers of already-captured text, which for a
//! native launch is the only possibility at all — it `exec`s, so no Loom
//! process survives to watch the child (see [`crate::api_keys_pool::ingest`]
//! for that design decision). Keeping them behind one call keeps the reaper's
//! own call site unchanged.
//!
//! The Codex half's validate-then-write core is
//! [`apply_codex_terminal_feedback`], shared with the role-tick seam
//! (`role_runner::provider_health_feedback`, #8443) so a sweep, a step and a
//! role tick all persist a terminal record the same way (#15824: #14121 and
//! #14141 each landed in one of the two copies only). Through that one function
//! both remain the only production callers of
//! `tokens_pool::record_terminal_for_model_with_reset`, and the sole producers
//! for #8058 Phase 2's class-scoped `class_cooldowns` marks.

use std::collections::VecDeque;
use std::io::Read;

use super::*;
use crate::api_keys_pool::ingest::{self, ZaiLiveEvidence};
use crate::sweep_registry::step_spawn::ended::ProviderRefusal;
use crate::tokens_pool::codex_reset::exhaustion_reset_horizon_in;

/// One live sweep's watcher and the marks it reported (#11286).
struct InRunWatch {
    watch: crate::api_keys_pool::live_watch::LiveWatch,
    marks: Vec<crate::api_keys_pool::BadMark>,
    /// Uncommitted observations, in poll order with their original times.
    pending: VecDeque<Arc<ZaiLiveEvidence>>,
    /// Non-Z.ai holds use this instant again at exit.
    evidence_at: Option<u64>,
}

/// Per-sweep in-run watchers, keyed by sweep id. Process-global rather than a
/// [`SweepRegistry`] field; an entry is dropped when its sweep's exit-time feedback runs
/// ([`forget_in_run_watch`]), so the map holds only live native sweeps.
static IN_RUN_WATCHES: std::sync::Mutex<std::collections::BTreeMap<String, InRunWatch>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn forget_in_run_watch(sweep_id: &str) -> Option<InRunWatch> {
    IN_RUN_WATCHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(sweep_id)
}

/// Find the dispatch on raw bytes so an invalid byte elsewhere in an
/// append-only log cannot prevent us from interpreting this launch.
fn api_key_dispatch_region<'a>(
    contents: &'a [u8],
    sweep_id: &str,
    anchor: &str,
) -> Option<std::borrow::Cow<'a, str>> {
    use crate::step_dispatch::outcome_ledger::{dispatch_bounds, MissingSection};
    match dispatch_bounds(contents, sweep_id) {
        Ok(range) => Some(String::from_utf8_lossy(&contents[range])),
        Err(MissingSection::Absent) => None,
        Err(MissingSection::Headerless) => {
            let text = String::from_utf8_lossy(contents);
            let region = ingest::region_after(&text, anchor)?;
            Some(std::borrow::Cow::Owned(region.to_owned()))
        }
    }
}

/// The Codex validate-then-write core both dispatch surfaces share — the
/// sweep/step path ([`SweepRegistry::apply_provider_health_feedback`]) and
/// the role-tick path (`role_runner::provider_health_feedback`). One function,
/// so a change to what a terminal record means for account health cannot land
/// in one copy and miss the other (#15824).
///
/// `result` is the record parsed out of `region`, the caller's own bounded
/// dispatch section, and `expected_account` the account that dispatch is
/// known to have spawned against (the sweep path's captured `token_name`, a
/// role tick's `# LOOM_ACCOUNT` line) — so a stale or malformed record can
/// never claim a hold for an account the dispatch did not actually use.
/// `caller` prefixes every log line and `subject` names the dispatch in it.
///
/// A `SANDBOX_UNAVAILABLE` record also holds that verified seat (#14455,
/// #14500) before the persist — for both sweeps and role ticks — so the next
/// draw passes the broken seat over until the hold ages out, a dispatch on it
/// succeeds, or an operator restarts its session.
pub(crate) fn apply_codex_terminal_feedback(
    workspace_root: &Path,
    result: &TerminalResult,
    region: &str,
    expected_account: &str,
    exit_code: Option<i32>,
    caller: &str,
    subject: &str,
) {
    if result.provider != AccountProvider::Codex
        || result.account != expected_account
        || exit_code.is_some_and(|code| code != result.exit_code)
    {
        log::warn!("{caller}: ignored mismatched Codex terminal feedback for {subject}");
        return;
    }
    // #14121: a v3 terminal record names the pinned model the adapter dropped
    // before exec (spawn-codex.sh's ChatGPT-plan guard). Surface it here so a
    // configured-but-ignored model is visible in the daemon log without
    // reading the adapter's own WARN lines.
    if let Some(requested) = &result.requested_model {
        log::warn!(
            "{caller}: spawn-codex dropped the pinned model '{requested}' before exec (issue #14121); the run proceeded on the profile's default model"
        );
    }
    // #14141: a v4 record names the effort and service tier the adapter
    // actually applied; log them so a configured-but-ignored speed setting is
    // visible next to the account-health outcome. Informational only.
    if result.effort.is_some() || result.tier.is_some() {
        log::info!(
            "{caller}: spawn-codex applied effort={} tier={} for {subject}",
            result.effort.as_deref().unwrap_or("none"),
            result.tier.as_deref().unwrap_or("none"),
        );
    }
    let id = AccountId {
        provider: result.provider,
        name: result.account.clone(),
    };
    // #8539: the provider's own reset horizon, when its refusal named one.
    // Read from the same region, gated on the adapter's classification —
    // see `tokens_pool::codex_reset` for why the text may only ever say
    // *when* a hold ends, never *whether* there is one.
    let reset_at = exhaustion_reset_horizon_in(region, result.category);
    // #9013 item 4: captured *before* the persist call — `health.rs`'s
    // `ReauthRequired` hold is sticky, so a classification recorded while
    // it was already set writes no new hold, and a mark for one would
    // over-count. See `pool_marks::record_codex` for the full rationale.
    let already_reauth_required = tokens_pool::account_health(workspace_root, &id)
        .ok()
        .flatten()
        .is_some_and(|health| health.reason == tokens_pool::HealthReason::ReauthRequired);
    if result.category == tokens_pool::TerminalClassification::SandboxUnavailable {
        hold_sandbox_unavailable_seat(workspace_root, caller, subject, &id);
    }
    tokens_pool::sandbox_seat_hold::observe_terminal(workspace_root, &id, result.category, region);
    match tokens_pool::record_terminal_for_model_with_reset(
        workspace_root,
        &id,
        result.category,
        result.model.as_deref(),
        reset_at,
        "spawn-codex:v1",
    ) {
        // #8931: the reason-classified mark, emitted only once persisted.
        Ok(()) => crate::observability::ops::pool_marks::record_codex(
            result.category,
            already_reauth_required,
        ),
        Err(error) => {
            log::warn!("{caller}: failed to persist Codex terminal feedback for {subject}: {error}")
        }
    }
}

/// #14455/#14500: a sandbox that ran nothing holds THIS seat, not the runtime
/// and not the account's credentials: the next draw passes it over (in-process
/// walk and the `tokens select` child alike, through the shared profile) until
/// the hold ages out, a dispatch on it succeeds, or an operator restarts its
/// session.
fn hold_sandbox_unavailable_seat(
    workspace_root: &Path,
    caller: &str,
    subject: &str,
    id: &AccountId,
) {
    let secs = crate::runtime_preference::sandbox_hold::hold_secs();
    let now = crate::script_helpers::now_epoch_secs();
    match crate::tokens_pool::sandbox_seat_hold::hold_seat(workspace_root, id, secs, now) {
        Ok(true) => log::warn!(
            "{caller}: {subject} ran no tool call on Codex seat {}: sandbox \
             unavailable, seat held {secs}s (#14455)",
            id.name
        ),
        Ok(false) => {}
        Err(error) => log::warn!(
            "{caller}: failed to hold Codex seat {} after {subject}'s sandbox \
             refused every command: {error} (#14455)",
            id.name
        ),
    }
}

impl SweepRegistry {
    /// Persist provider health before any reaper retry/failover decision.
    pub(crate) fn apply_provider_health_feedback(
        &self,
        sweep_id: &SweepId,
        exit_code: Option<i32>,
    ) {
        let Some(info) = self.entries.get(sweep_id) else {
            return;
        };
        // A native-harness sweep has no `LOOM_TERMINAL_RESULT` and no Codex
        // account; its credential came from the API-key pool instead.
        if crate::worker_spawn::is_native(&info.runtime) {
            self.apply_api_key_pool_feedback(sweep_id, &info.log_path, exit_code);
            return;
        }
        if info.runtime != "codex" || info.token_name == UNKNOWN_TOKEN_NAME {
            return;
        }
        let Ok(contents) = std::fs::read_to_string(&info.log_path) else {
            return;
        };
        let Some((result, region)) = dispatch_terminal_result(&contents, sweep_id) else {
            return;
        };
        apply_codex_terminal_feedback(
            &self.config.workspace_root,
            &result,
            region,
            &info.token_name,
            exit_code,
            "sweep_registry",
            sweep_id,
        );
    }

    /// The native-runtime half (#8424 item 1): ingest this sweep's own region
    /// of its log — anchored on `sweep_id=<id>`, the same anchor the Codex
    /// half and `containment_signal` use — and let
    /// [`crate::api_keys_pool::ingest`] decide whether the account it spawned
    /// against should be bad-marked.
    ///
    /// Every safety decision (pool-selected credentials only, never an exit-0
    /// run, auth failures surfaced without a mark) lives in that module; this
    /// is a call site and a log line.
    fn apply_api_key_pool_feedback(
        &self,
        sweep_id: &SweepId,
        log_path: &Path,
        exit_code: Option<i32>,
    ) {
        // #11286: the in-run watcher's mark (if any) for this sweep, so the
        // exit-time ingest that finds it already covering the seat is not
        // counted as a second `loom.pool.account_marks` point. The exit pass
        // anchors its horizon on the watcher's instant, so re-reading the
        // same evidence resolves the deadline already written instead of
        // `exit time + window` (which would extend the hold and re-count).
        let mut live = forget_in_run_watch(sweep_id);
        let Ok(mut log) = std::fs::File::open(log_path) else {
            return;
        };
        let mut contents = Vec::new();
        if log.read_to_end(&mut contents).is_err() {
            return;
        }
        let anchor = format!("sweep_id={sweep_id}");
        let Some(region) = api_key_dispatch_region(&contents, sweep_id, &anchor) else {
            return;
        };
        let Some(feedback) = ingest::ingest_launch_region(
            &self.config.workspace_root,
            &region,
            &anchor,
            exit_code,
            live.as_ref().and_then(|live| live.evidence_at),
            Some(log_path),
            live.as_mut()
                .map_or(&[][..], |live| live.pending.make_contiguous()),
        ) else {
            return;
        };
        // #13966: a step whose launch died on an exhausted seat carries that
        // fact to its own end, so the release says `provider_exhausted` and
        // the item is charged nothing. #16599: so does a step whose launch
        // ended on a rate limit the harness never recovered from — a
        // transient 429 the harness retried past is not the run's outcome,
        // which is why the classification alone is not enough and only the
        // terminal reading (`terminal_rate_limit`) counts. Only a step's end
        // consumes it; an issue sweep's feedback notes nothing.
        let refusal = match feedback.classification {
            crate::api_keys_pool::classify::Classification::Exhausted => {
                Some(ProviderRefusal::Exhausted)
            }
            crate::api_keys_pool::classify::Classification::RateLimited
                if feedback.terminal_rate_limit =>
            {
                Some(ProviderRefusal::RateLimited)
            }
            _ => None,
        };
        if let Some(refusal) = refusal {
            if self
                .entries
                .get(sweep_id)
                .is_some_and(|info| matches!(info.kind, SweepKind::Step { .. }))
            {
                crate::sweep_registry::step_spawn::capture::note_step_provider_refusal(
                    sweep_id, refusal,
                );
            }
        }
        // `record_api_key` counts only a `Some` mark, so an exit that finds
        // the hold lapsed (`mark: None`) is not counted either.
        if !feedback
            .mark
            .as_ref()
            .is_some_and(|mark| live.as_ref().is_some_and(|live| live.marks.contains(mark)))
        {
            crate::observability::ops::pool_marks::record_api_key(&feedback);
        }
        log::warn!("sweep_registry: {sweep_id} {}", feedback.detail);
    }

    /// In-run exhaustion marking for a **live** native sweep (#11286 item 3):
    /// tail the sweep's own log region since the previous reaper tick and
    /// bad-mark its pool seat the moment the provider says the allowance is
    /// gone — so concurrent spawns stop landing on an empty seat while this
    /// run is still winding down. Every guard and the horizon are
    /// [`crate::api_keys_pool::live_watch`]'s and
    /// [`crate::api_keys_pool::ingest::apply_mark`]'s; this is a call site.
    pub(crate) fn watch_in_run_exhaustion(&self, sweep_id: &SweepId) {
        if let Some(pending) = self.poll_in_run_exhaustion(sweep_id) {
            Self::persist_in_run_zai(&self.config.workspace_root, sweep_id, &pending);
        }
    }

    /// Observe now, so a busy pool cannot shift a response's deadline. The
    /// periodic reaper writes the batch after releasing the registry mutex.
    pub(in crate::sweep_registry) fn poll_in_run_exhaustion(
        &self,
        sweep_id: &SweepId,
    ) -> Option<Arc<ZaiLiveEvidence>> {
        let info = self.entries.get(sweep_id)?;
        if !crate::worker_spawn::is_native(&info.runtime) {
            return None;
        }
        let (observation, pending) = {
            let mut watches = IN_RUN_WATCHES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // A sweep that left the registry without an exit-time feedback
            // pass (cancelled, GC'd) must not keep its watcher forever.
            watches.retain(|id, _| {
                self.entries
                    .get(id)
                    .is_some_and(|entry| matches!(entry.state, SweepState::Running))
            });
            let entry = watches
                .entry(sweep_id.to_string())
                .or_insert_with(|| InRunWatch {
                    watch: crate::api_keys_pool::live_watch::LiveWatch::new(format!(
                        "sweep_id={sweep_id}"
                    )),
                    marks: Vec::new(),
                    pending: VecDeque::new(),
                    evidence_at: None,
                });
            let observation = entry.watch.poll(&info.log_path);
            if let Some(batch) = entry.watch.take_zai_evidence(&info.log_path) {
                entry.pending.push_back(Arc::new(batch));
            }
            (observation, entry.pending.front().cloned())
        };
        let Some(decided) = observation else {
            return pending;
        };
        let evidence_at = crate::api_keys_pool::bad_marks::epoch_now();
        let feedback = ingest::apply_mark_at(
            &self.config.workspace_root,
            decided.record,
            decided.classification,
            &decided.provider_text,
            "the live launch log",
            evidence_at,
        );
        finish_in_run_feedback(sweep_id, feedback, Some(evidence_at), None);
        pending
    }

    pub(in crate::sweep_registry) fn persist_in_run_zai(
        workspace: &Path,
        sweep_id: &SweepId,
        pending: &Arc<ZaiLiveEvidence>,
    ) {
        let mut next = Some(Arc::clone(pending));
        while let Some(batch) = next {
            match batch.try_persist(workspace) {
                Ok(Some(feedback)) => {
                    next = finish_in_run_feedback(sweep_id, feedback, None, Some(&batch));
                }
                Ok(None) => break,
                Err(error) => {
                    log::warn!("sweep_registry: {sweep_id} (in-run) could not record Z.ai responses: {error}");
                    break;
                }
            }
        }
    }

    /// The Claude insta-crash seam's account mark (#4122), plus its
    /// reason-classified `loom.pool.account_marks` point (#8931). A method
    /// here, not in `quarantine.rs`.
    pub(crate) fn mark_exhausted_account(
        &self,
        token_name: &str,
        reason: &str,
        signature: &str,
    ) -> Result<(), String> {
        crate::observability::ops::pool_marks::mark_claude_bad(
            &self.config.workspace_root,
            token_name,
            reason,
            signature,
        )
    }
}

fn finish_in_run_feedback(
    sweep_id: &SweepId,
    feedback: impl IntoIterator<Item = ingest::LaunchFeedback>,
    evidence_at: Option<u64>,
    pending: Option<&Arc<ZaiLiveEvidence>>,
) -> Option<Arc<ZaiLiveEvidence>> {
    let mut watches = IN_RUN_WATCHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut entry = watches.get_mut(sweep_id.as_str());
    for feedback in feedback {
        crate::observability::ops::pool_marks::record_api_key(&feedback);
        log::warn!("sweep_registry: {sweep_id} (in-run) {}", feedback.detail);
        if let (Some(entry), Some(mark)) = (entry.as_deref_mut(), feedback.mark) {
            entry
                .marks
                .retain(|previous| previous.model_class != mark.model_class);
            entry.marks.push(mark);
        }
    }
    let entry = entry?;
    if evidence_at.is_some() {
        entry.evidence_at = evidence_at;
    }
    if pending
        .zip(entry.pending.front())
        .is_some_and(|(sent, front)| Arc::ptr_eq(sent, front))
    {
        entry.pending.pop_front();
        return entry.pending.front().cloned();
    }
    None
}

#[cfg(test)]
#[path = "provider_health_feedback_tests.rs"]
mod tests;
