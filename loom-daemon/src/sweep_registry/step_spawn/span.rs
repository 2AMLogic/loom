//! A step's `loom.sweep` span: closed by the step's end, not by recovery
//! (Issue #12253).
//!
//! A step is spawned through the sweep spawn path, so `prepare_child` opens a
//! `loom.sweep` root for it under the step's sweep id. An issue sweep's root
//! is closed by its terminal outcome (`outcome_journal`'s
//! `lifecycle::finish_execution`), but a step never reaches that path: its end
//! is [`SweepRegistry::end_step`], which emitted `role_tick.outcome` and
//! nothing else. The root therefore stayed open until orphan recovery, after
//! the next daemon restart, found both the step and the old daemon gone and
//! closed it as `process_lost` / `supervisor-lost`, with a duration that ran
//! to the restart instead of the session's end.
//!
//! Two halves fix that:
//!
//! - [`sweep_close`] is the close a step's end records: the same
//!   `loom.result` its `role_tick.outcome` reports (`success` / `failure`),
//!   the step's role, the PR a Builder step opened (`loom.pr_number`, #13169;
//!   a PR step's number is already on its open root), its story points when the item is sized
//!   (`loom.story_points`, #12957), and on a failure a [`StepFailure`] class
//!   from the closed vocabulary below. [`SweepRegistry::end_step`] journals it at the moment
//!   it sees the end. A step a roll stopped closes as `interrupted_by_roll`,
//!   as a role tick does.
//! - [`step_still_running`] is what orphan recovery asks before it closes a
//!   step's span: whether the step's claim lock still names this step and its
//!   leader or its process group is alive. A leader can exit while its group
//!   (a wrapper retry) keeps running the session, which the journal's owner
//!   pid alone cannot see.
//!
//! | `loom.failure_class` | Observed |
//! |---|---|
//! | `timeout-ceiling` | the reaper killed the step at its role timeout |
//! | `cancelled` | an operator or the daemon cancelled the step |
//! | `memory-ceiling` | the step exited 137 (a SIGKILL) behind a scope the kernel OOM-killed, or that touched its `MemoryMax` (#16273); the peak and the limit ride the close as `loom.scope.peak_bytes` / `.limit_bytes` |
//! | `step-outcome-failed` | the session's `LOOM_STEP_OUTCOME` said `class=failed` |
//! | `exit-<code>` | the step exited non-zero |
//! | `no-pr` | a Builder step exited 0 with `class=noop`: no PR (#12500) |
//! | `no-outcome-line` | a Builder step exited 0, opened no PR (or none was readable) and wrote no outcome line (#12500) |
//! | `no-outcome-line-pr-opened` | as `no-outcome-line`, but the step opened a PR (#13521) |
//! | `no-outcome-line-length-capped` | as `no-outcome-line`, but the harness ended the run on the model's output-length cap (`step_finish reason=length`), so the turn never ended (#13521) |
//! | `exit-unobserved` | the step exited, its status is unknown, and it wrote no outcome line |
//! | `provider-exhausted` | the step's api-key seat was exhausted; the launch died on the provider's refusal (#13966) |
//! | `rate-limited` | the step's launch ended on a provider rate limit the harness never recovered from (#16599) |

use std::path::Path;

use super::capture::{StepEnd, StepOutcomeClass, StepOutcomeLine};
use super::ended::ProviderRefusal;
use crate::observability::lifecycle::{self, roll_interruption, RoleFailure};
use crate::observability::step_verdict::Projection;
use crate::role_runner::RoleTickOutcome;
use crate::step_dispatch::outcome_ledger::{self, OutcomeClass, PostState, StepOutcome};
use crate::step_role::StepRole;
use crate::sweep_registry::reaper::pid_identity;
use crate::sweep_registry::resume_handle::ResumeHandle;
use crate::sweep_registry::{LockOwner, SweepKind, SweepRegistry};
use crate::telemetry::trace::{TraceAttributes, TraceContext};

/// Match a command diagnostic as the entire CLI reply. A review can mention
/// the very same diagnostic and still do the work by hand.
pub(super) fn only_command_error(section: &str, role: StepRole, item: u32) -> bool {
    let mut lines = section.lines().map(str::trim);
    let Some(launch) =
        lines.find(|line| lifecycle::role_session::cli_start_runtime(line) == Some("claude"))
    else {
        return false;
    };
    let capture = launch
        .split_whitespace()
        .find_map(|field| field.strip_prefix("stdout_capture="));
    let mut reply = lines.filter(|line| {
        if line.is_empty()
            || line.starts_with("[claude-wrapper] reaping ")
            || line.starts_with("# LOOM_SEAT_")
            || line.starts_with(crate::session_exec::seat_target::STEP_CLEANUP_LOG_PREFIX)
            || (line.starts_with("Permission deny rule (--disallowed-tools): Write(")
                && line.ends_with("(Edit rules cover all file-editing tools)."))
        {
            return false;
        }
        let info = line
            .strip_prefix('[')
            .and_then(|s| s.split_once("] [INFO] "));
        !info.is_some_and(|(_, message)| {
            matches!(
                message,
                "No TTY available, running claude directly (non-interactive mode)"
                    | "Claude CLI completed successfully"
                    | "Claude wrapper exiting with code 0"
            )
        })
    });
    let Some(diagnostic) = reply.next() else {
        return false;
    };
    let Some(command) = diagnostic
        .strip_prefix("Unknown command: ")
        .or_else(|| diagnostic.strip_prefix("Unknown skill: "))
    else {
        return false;
    };
    // Split on the namespace separator rather than matching a label-style
    // `loom:` prefix literal; this is a command name, not a forge label.
    let named_role = command
        .strip_prefix('/')
        .unwrap_or(command)
        .split_once(':')
        .filter(|(namespace, _)| *namespace == "loom")
        .map(|(_, name)| name);
    if named_role != Some(role.role_name()) && command != role.prompt(item) {
        return false;
    }
    if let Some(id) = capture {
        // A text capture repeats the terminal line. Verify the whole copy so
        // explanatory prose containing the diagnostic never counts as the error.
        if reply.next() != Some(&format!("# LOOM_CLAUDE_STDOUT_BEGIN {id}"))
            || reply.next() != Some(diagnostic)
            || reply.next() != Some(&format!("# LOOM_CLAUDE_STDOUT_END {id}"))
        {
            return false;
        }
    }
    reply.next().is_none()
}

/// Why a step failed, on its `loom.sweep` close. A step whose provider
/// feedback said its api-key seat refused the launch (`provider_refusal`;
/// #13966, #16599) carries that refusal's class instead of its exit shape —
/// the provider ended the run, not the session — unless it was cancelled,
/// where the operator's own act stays the story. `pr_number` is the PR a
/// Builder step opened, and `length_capped` whether the harness ended its
/// run on the model's output-length cap (#13521): both refine a clean exit
/// with no outcome line, the PR first.
#[must_use]
pub(crate) fn step_failure(
    end: StepEnd,
    line: Option<&StepOutcomeLine>,
    pr_number: Option<u32>,
    length_capped: bool,
    provider_refusal: Option<ProviderRefusal>,
) -> RoleFailure {
    let failed_line = line.filter(|l| l.class == StepOutcomeClass::Failed);
    match end {
        StepEnd::Cancelled => RoleFailure::new("cancelled", None, "step was cancelled"),
        // Ahead of the timeout arm, as `capture::step_failure` has it: a step
        // that hit the limit and then hung to its ceiling is one provider
        // refusal on both vocabularies, not `timed-out` here and refused there.
        _ if let Some(refusal) = provider_refusal => RoleFailure::new(
            match refusal {
                ProviderRefusal::Exhausted => "provider-exhausted",
                ProviderRefusal::RateLimited => "rate-limited",
            },
            match end {
                StepEnd::Exited(code) => code,
                StepEnd::TimedOut | StepEnd::Cancelled => None,
            },
            match refusal {
                ProviderRefusal::Exhausted => {
                    "step ended on provider exhaustion (its api-key seat is marked to the reset)"
                }
                ProviderRefusal::RateLimited => {
                    "step ended on a provider rate limit (its api-key seat is marked past the limit)"
                }
            },
        ),
        StepEnd::TimedOut => RoleFailure::new(
            "timeout-ceiling",
            None,
            "step ran past its role timeout and was terminated",
        ),
        StepEnd::Exited(code) if failed_line.is_some() => RoleFailure::new(
            "step-outcome-failed",
            code,
            "step session reported LOOM_STEP_OUTCOME class=failed",
        ),
        StepEnd::Exited(Some(code)) if code != 0 => RoleFailure::new(
            format!("exit-{code}"),
            Some(code),
            &format!("step exited with code {code}"),
        ),
        StepEnd::Exited(None) if line.is_none() => RoleFailure::new(
            "exit-unobserved",
            None,
            "step exited with no observed status and no outcome line",
        ),
        // A clean exit that tick_outcome still fails (#12500): a Builder step
        // that opened no PR, or wrote no outcome line.
        // #13521: with a PR known it is delivered work, so it has its own class.
        StepEnd::Exited(code) if line.is_none() && pr_number.is_some() => RoleFailure::new(
            "no-outcome-line-pr-opened",
            code,
            "step opened a PR but exited without writing a LOOM_STEP_OUTCOME line",
        ),
        // #13521: no PR, and the harness ended the run on the model's
        // output-length cap, so the session never reached its turn's end.
        StepEnd::Exited(code) if line.is_none() && length_capped => RoleFailure::new(
            "no-outcome-line-length-capped",
            code,
            "step's run ended on the model's output-length cap before it wrote a LOOM_STEP_OUTCOME line",
        ),
        StepEnd::Exited(code) if line.is_none() => RoleFailure::new(
            "no-outcome-line",
            code,
            "step exited without writing a LOOM_STEP_OUTCOME line",
        ),
        StepEnd::Exited(code) => RoleFailure::new(
            "no-pr",
            code,
            "builder step exited without opening a PR (LOOM_STEP_OUTCOME class=noop)",
        ),
    }
}

/// The `loom.result` and close attributes of a step's `loom.sweep` span.
/// `outcome` is the tick outcome the step's `role_tick.outcome` reports
/// ([`super::capture::tick_outcome`]), so the two agree. `runtime` is the
/// registry's runtime for the step (#14168, the same fact
/// `SweepInfo.runtime` records), absent for a legacy entry. `story_points`
/// are the step's spawn-time points (#12957), absent when unsized.
/// `pr_number` is the PR a Builder step opened, absent when it opened none.
/// `length_capped` says the harness ended the run on the model's
/// output-length cap (#13521); with no line and no PR the close is
/// `no-outcome-line-length-capped`.
/// `provider_refusal` reclasses the close (#13966, #16599). The step's own
/// word on
/// its work rides `loom.step.outcome.class` / `.reason` (#14168): `none`
/// with no reason when the step wrote no parseable outcome line, so "no
/// outcome" is countable per runtime, model and role from the span alone.
/// `post` is the forge post-state the step's claim release noted before the
/// close, absent when none was (#14234): with a line and a post-state the
/// close adds `loom.step.outcome.agrees`, whether the ledger's class for the
/// two ([`crate::step_dispatch::outcome_ledger::classify`]) is the class the
/// step claimed. `verdict` (#14898) is the Judge verdict of record — the
/// same projection the step's `pass.verdict` record carries, built by
/// [`crate::observability::step_verdict::judge_verdict_of_record`] from the
/// same step-scoped evidence — stamped on the close as
/// `loom.step.outcome.verdict` (with `.reason_set` and `.head_sha`) so a
/// trace-only reader recovers it; the raw line class below is unchanged, so
/// a posted verdict that survived a missing line reads `class=none` with its
/// verdict beside it. `None` for any other role, or a Judge step whose
/// projection is not a verdict. `escalation` (#16802) marks a Builder step
/// that was escalated to Codex with `loom.role_draw.escalated*`, so a reader
/// scores escalated runs by result from the span alone. Pure.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub(crate) fn sweep_close(
    end: StepEnd,
    line: Option<&StepOutcomeLine>,
    outcome: &RoleTickOutcome,
    role: StepRole,
    runtime: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    story_points: Option<u32>,
    pr_number: Option<u32>,
    length_capped: bool,
    provider_refusal: Option<ProviderRefusal>,
    post: Option<PostState>,
    verdict: Option<&Projection>,
    champion: Option<&StepOutcome>,
    escalation: Option<&crate::step_dispatch::glm_escalation::Escalation>,
) -> (String, TraceAttributes) {
    let (result, _) = crate::role_tick_telemetry::classify(outcome);
    let result = crate::role_tick_telemetry::result_label(result);
    let mut close =
        lifecycle::attributes(&[("loom.role", role.role_name()), ("loom.lane", "step")]);
    if let Some(runtime) = runtime.filter(|r| !r.is_empty()) {
        close.insert(
            crate::observability::lifecycle::role_runtime::RUNTIME.into(),
            runtime.to_owned(),
        );
    }
    // #16720: a Champion step writes no `LOOM_STEP_OUTCOME` line; its
    // `CHAMPION-STEP` outcome, the one its captain release folds, stands in
    // here, with the bounded gate a `requeued` / `skipped` stop named.
    let champion = champion.filter(|_| line.is_none());
    let (outcome_class, outcome_reason) = match (line, champion) {
        (Some(l), _) => (l.class.as_str(), l.reason.as_str()),
        (None, Some(c)) => (c.class.as_str(), c.reason.as_str()),
        (None, None) => ("none", ""),
    };
    close.insert("loom.step.outcome.class".into(), outcome_class.to_owned());
    let effective_class = if outcome_class == "none"
        && verdict.is_some_and(|v| matches!(v.reason.as_str(), "approved" | "changes_requested"))
    {
        "verdict"
    } else {
        outcome_class
    };
    close.insert("loom.step.outcome.effective_class".into(), effective_class.to_owned());
    if !outcome_reason.is_empty() {
        close.insert("loom.step.outcome.reason".into(), outcome_reason.to_owned());
    }
    if let Some(gate) = champion.and_then(|c| c.champion_gate.as_deref()) {
        close.insert("loom.step.outcome.gate".into(), gate.to_owned());
    }
    if let (Some(l), Some(post)) = (line, post.filter(|_| provider_refusal.is_none())) {
        close.insert("loom.step.outcome.agrees".into(), outcome_agrees(l, post).to_string());
    }
    // #14898: the verdict of record beside the raw line class, so a
    // trace-only reader recovers both what the session claimed and what the
    // Judge actually recorded. `pass.verdict` stays the record of record;
    // the two join by repository and `loom.sweep_id`.
    if let Some(v) = verdict {
        close.insert("loom.step.outcome.verdict".into(), v.reason.clone());
        close.insert("loom.step.outcome.reason_set".into(), v.reason_set.to_owned());
        if let Some(sha) = &v.head_sha {
            close.insert("loom.step.outcome.head_sha".into(), (*sha).clone());
        }
    }
    for (key, value) in [("loom.configured_model", model), ("loom.effort", effort)] {
        if let Some(value) = value.filter(|v| !v.is_empty()) {
            close.insert(key.into(), value.to_owned());
        }
    }
    if let Some(pr) = pr_number {
        close.insert("loom.pr_number".into(), pr.to_string());
    }
    if let Some(points) = story_points {
        close.insert(
            crate::observability::ops::dispatch_step::STORY_POINTS.into(),
            points.to_string(),
        );
    }
    if matches!(outcome, RoleTickOutcome::Failure(_)) {
        close.extend(
            step_failure(end, line, pr_number, length_capped, provider_refusal).attributes(),
        );
    } else if let StepEnd::Exited(Some(code)) = end {
        close.insert(lifecycle::EXIT_CODE.into(), code.to_string());
    }
    if let Some(escalation) = escalation {
        close.extend(lifecycle::role_draw::escalation_attributes(escalation));
    }
    (result, close)
}

/// Whether the class the ledger derives from `post` is the class the step's
/// own line claimed (#14234). The ledger's rule is reused, not restated: a
/// `verdict` claim the forge does not show classifies `failed`, which is a
/// disagreement. Pure.
fn outcome_agrees(line: &StepOutcomeLine, post: PostState) -> bool {
    let claimed = StepOutcome::new(ledger_class(line.class), &line.reason);
    outcome_ledger::classify(Some(&claimed), Some(post)).class == claimed.class
}

fn ledger_class(class: StepOutcomeClass) -> OutcomeClass {
    match class {
        StepOutcomeClass::Verdict => OutcomeClass::Verdict,
        StepOutcomeClass::Noop => OutcomeClass::Noop,
        StepOutcomeClass::Refused => OutcomeClass::Refused,
        StepOutcomeClass::Failed => OutcomeClass::Failed,
    }
}

impl SweepRegistry {
    /// Read this launch's persisted handle while the lock is still available.
    /// A superseding owner supplies no evidence for the previous launch.
    pub(crate) fn session_handle(&self, sweep_id: &str, kind: &SweepKind) -> Option<ResumeHandle> {
        let (namespace, item) = match kind {
            SweepKind::Issue(item) => ("issue", item),
            SweepKind::Step { item, role } => {
                (if role.acts_on_pr() { "pr" } else { "issue" }, item)
            }
            SweepKind::PrSet(_) => return None,
        };
        let path = self
            .config
            .locks_dir()
            .join(format!("{namespace}-{item}/owner.json"));
        let owner: LockOwner = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        if owner.sweep_id == sweep_id {
            owner.resume_handle
        } else {
            None
        }
    }

    /// Gather launch-scoped session evidence for `sweep_id` from its own
    /// dispatch log region, its noted Claude session (or lock `resume_handle`
    /// for adopted runs / issue sweeps), and its Codex handle file (#16652).
    pub(crate) fn session_evidence(
        &self,
        sweep_id: &str,
        log_path: Option<&Path>,
        lock_handle: Option<&ResumeHandle>,
    ) -> lifecycle::role_session::OwnedSessionEvidence {
        let info = self.entries.get(sweep_id);
        let runtime = info
            .map(|i| i.runtime.as_str())
            .filter(|r| !r.is_empty() && !r.eq_ignore_ascii_case("unknown"))
            .map(str::to_owned);
        let log_region =
            log_path.and_then(|path| outcome_ledger::read_dispatch_region(path, sweep_id));
        let noted = crate::step_dispatch::session_ledger::peek_session(
            &self.config.workspace_root,
            sweep_id,
        );
        let (claude_session_id, claude_resumed) = match noted {
            Some(n) => (Some(n.session_id), n.resumed),
            None => match lock_handle.filter(|h| h.runtime == "claude") {
                Some(h) => (h.session_id.clone(), h.resume_count > 0),
                None => (None, false),
            },
        };
        let codex_account = lock_handle
            .filter(|h| h.runtime == "codex")
            .and_then(|h| h.account.clone());
        let codex_home = lock_handle
            .filter(|h| h.runtime == "codex")
            .and_then(|h| h.session_store.as_deref())
            .map(std::path::PathBuf::from);
        let codex_handle_file = crate::roll_pause::valid_item_id(sweep_id).then(|| {
            crate::roll_pause::item_dir(
                &crate::roll_pause::default_pause_root(&self.config.workspace_root),
                sweep_id,
            )
            .join(crate::roll_pause::HANDLE_FILE)
        });
        lifecycle::role_session::OwnedSessionEvidence {
            runtime,
            log_region,
            claude_session_id,
            claude_resumed,
            codex_account,
            codex_home,
            codex_handle_file,
            // The reaper adds it: only it holds the child's exit status.
            exit_code: None,
        }
    }

    /// Close a finished step's `loom.sweep` span with its real outcome, at
    /// the moment its end is seen. A step a roll stopped (`pid`, the leader
    /// H4 noted) closes as `interrupted_by_roll` instead. A no-op when
    /// tracing is off. Return the root context for the asynchronous usage capture.
    #[cfg(test)]
    pub(crate) fn close_step_span(
        &self,
        sweep_id: &str,
        pid: Option<u32>,
        result: String,
        close: TraceAttributes,
        evidence: &lifecycle::role_session::LaunchSessionEvidence<'_>,
    ) -> Option<TraceContext> {
        self.close_step_span_with_roll(sweep_id, pid, None, result, close, evidence)
    }

    /// The step close with the roll interruption already taken (#16734):
    /// `end_step` takes it first, because a planned roll stop carries no
    /// failure facts, then passes it here so the close does not look for it
    /// a second time. `None` falls back to the `pid` lookup.
    pub(crate) fn close_step_span_with_roll(
        &self,
        sweep_id: &str,
        pid: Option<u32>,
        roll: Option<roll_interruption::Interruption>,
        result: String,
        mut close: TraceAttributes,
        evidence: &lifecycle::role_session::LaunchSessionEvidence<'_>,
    ) -> Option<TraceContext> {
        let result = match roll.or_else(|| pid.and_then(roll_interruption::take_stopped)) {
            Some(roll) => {
                roll.apply(&mut close);
                roll_interruption::RESULT.to_owned()
            }
            None => result,
        };
        // #14407: this close saw the step end, so the step's phase and attempt
        // spans mirror it (result + launch runtime) instead of reading
        // `exit_unobserved`. Not when a roll stopped the step, or when the step
        // exited with no observed status and no outcome line: those exits were
        // not observed, and keep the unobserved label.
        let observed = (result != roll_interruption::RESULT
            && close.get(lifecycle::FAILURE_CLASS).map(String::as_str) != Some("exit-unobserved"))
        .then(|| lifecycle::StepEndObserved {
            result: result.clone(),
            // The registry's word for the launch; `unknown` is no runtime.
            runtime: close
                .get(lifecycle::role_runtime::RUNTIME)
                .filter(|r| r.as_str() != "unknown")
                .cloned(),
        });
        lifecycle::finish_execution_observing_with_evidence(
            &self.config.workspace_root,
            sweep_id,
            &result,
            close,
            observed.as_ref(),
            Some(evidence),
        )
    }
}

/// Whether the step `sweep_id` in the workspace at `root` is still running:
/// its claim lock (`issue-<N>`, or `pr-<N>` for a PR step) still names it,
/// and its leader, or the process group it leads, is alive. `false` for
/// anything that is not a step's sweep id. Orphan recovery leaves a running
/// step's span to the step's own end ([`SweepRegistry::end_step`]).
#[must_use]
pub fn step_still_running(root: &Path, sweep_id: &str) -> bool {
    let Some((role, item)) = StepRole::parse_sweep_id(sweep_id) else {
        return false;
    };
    let ns = if role.acts_on_pr() { "pr" } else { "issue" };
    let owner_path = root
        .join(".loom/locks")
        .join(format!("{ns}-{item}"))
        .join("owner.json");
    let Some(owner) = std::fs::read_to_string(owner_path)
        .ok()
        .and_then(|s| serde_json::from_str::<LockOwner>(&s).ok())
    else {
        return false;
    };
    if owner.sweep_id != sweep_id {
        return false;
    }
    pid_identity::owner_pid_alive_since(owner.owner_pid, &owner.acquired_at)
        || owner.pgid.is_some_and(group_alive)
}

/// A dead leader's recorded group still has members, and is not ours or a
/// recycled number (the reaper's own checks, without its signal-path logs).
fn group_alive(pgid: u32) -> bool {
    pgid > 1
        && Some(pgid) != crate::sweep_registry::current_process_group()
        && !pid_identity::pgid_number_was_recycled(pgid)
        && crate::sweep_registry::reaper::group_has_members(pgid)
}

#[cfg(test)]
#[path = "span_tests.rs"]
mod tests;
