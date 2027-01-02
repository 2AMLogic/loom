//! Why a launched role tick failed, on its `loom.role_attempt` span (#10640).
//!
//! Before this module a failed tick's root span said only `loom.result =
//! failure` (and `loom.admission.reason = failure`, the same word again):
//! 849 such spans in one day, most under 5 s, none naming a cause. The cause
//! is known — but only at the site in `role_runner::launch` that observed it
//! (the spawn error, the exit status, the timeout, the tick's own log
//! region), while the span is closed later by [`super::role_invocation`] from
//! a `RoleTickOutcome::Failure(String)` whose text is free-form and must
//! never reach a span. So the observing site records a [`RoleFailure`] here,
//! on the same thread-local channel [`super::role_command`] already uses to
//! open the span, and the close reads it back.
//!
//! What lands on the span is bounded by construction:
//!
//! - [`FAILURE_CLASS`] — a closed vocabulary, the role-tick counterpart of the
//!   sweep `failure_class` (same key, same kebab-case style, the same
//!   classifier labels where the shapes coincide). [`UNCLASSIFIED`] is the
//!   explicit fallback when a failure reached the close with no class noted.
//! - [`EXIT_CODE`] — present only when a child process exited with a code.
//! - [`STATUS_MESSAGE`] — one line built from a fixed template plus
//!   machine-derived values (a code, a signal number, a timeout in seconds, an
//!   adapter category). Never log text, argv, environment or a path.

use std::cell::RefCell;

use crate::ram_peaks::ScopeMemory;
use crate::role_runner::RoleTickOutcome;
use crate::telemetry::trace::{TraceAttributes, STATUS_MESSAGE};

/// `loom.failure_class`: why a failed attempt failed, from a closed vocabulary.
pub const FAILURE_CLASS: &str = "loom.failure_class";
/// The class of an agent the kernel killed at its scope's `MemoryMax`
/// (#16273): one name on a role tick's `loom.role_attempt`, a step's
/// `loom.sweep` close and its `role_tick.outcome`, wherever the scope's
/// `memory.events` or a touched limit says the SIGKILL was the ceiling's.
pub const MEMORY_CEILING_CLASS: &str = "memory-ceiling";
/// `loom.exit_code`: the child's exit code, when it exited with one.
pub const EXIT_CODE: &str = "loom.exit_code";
/// `loom.scope.peak_bytes` / `loom.scope.limit_bytes`: on a `memory-ceiling`
/// failure (#16273), the scope's `memory.peak` and its `MemoryMax` at the
/// death — the same keys the `scope.memory` record carries, so a backend
/// reads the kill and its size from the span alone. The limit is absent when
/// the scope had none.
pub const SCOPE_PEAK_BYTES: &str = "loom.scope.peak_bytes";
pub const SCOPE_LIMIT_BYTES: &str = "loom.scope.limit_bytes";
/// The explicit fallback class: the tick failed after its launch, and no site
/// recorded why. Prefixed like the sweep's synthesized labels so it cannot be
/// mistaken for a classifier verdict.
pub const UNCLASSIFIED: &str = "unclassified:after-launch";
/// The fallback class for a tick that failed before its launch with no site
/// having noted why (#12028).
pub const UNCLASSIFIED_PRE_LAUNCH: &str = "unclassified:pre-launch";
/// The class of a launched tick the version roll stopped (#12481). It is an
/// interruption, not a failure to launch, so it never rides the span (which
/// closes `interrupted`); it only keeps `role_tick.outcome` from exporting
/// [`UNCLASSIFIED_PRE_LAUNCH`] for a tick that did launch.
pub const ROLL_INTERRUPTED: &str = "roll-interrupted";
/// The fallback class for a failed step-engine step, which has no role-runner
/// launch site to note one (#12028).
pub const UNCLASSIFIED_STEP: &str = "unclassified:step";
/// The exported span attributes a role failure adds (the status message
/// travels as the OTLP status description instead). Each must survive the
/// daemon allowlist and the gateway's span `keep_keys` (contract-tested).
pub const ROLE_FAILURE_ATTRIBUTE_KEYS: &[&str] = &[
    FAILURE_CLASS,
    EXIT_CODE,
    SCOPE_PEAK_BYTES,
    SCOPE_LIMIT_BYTES,
];

/// The span-facing description of one failed role tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleFailure {
    class: String,
    exit_code: Option<i32>,
    message: String,
    /// The scope's `memory.peak` and `MemoryMax` at a `memory-ceiling`
    /// death (#16273); absent for every other class.
    scope: Option<(u64, Option<u64>)>,
}

impl RoleFailure {
    /// `class` must come from the closed vocabulary; `message` from a fixed
    /// template. The message is forced onto one line and into the span
    /// attribute bound here, so a template slip cannot drop it at the
    /// allowlist.
    #[must_use]
    pub fn new(class: impl Into<String>, exit_code: Option<i32>, message: &str) -> Self {
        Self {
            class: class.into(),
            exit_code,
            message: one_line(message),
            scope: None,
        }
    }

    /// The `memory-ceiling` failure of an agent whose scope the kernel killed
    /// at its `MemoryMax` (#16273): `memory` is the scope's facts at the
    /// death, `exit_code` the child's (a step's 137; a signal death has
    /// none). From a fixed template plus the two sizes.
    #[must_use]
    pub fn memory_ceiling(memory: &ScopeMemory, exit_code: Option<i32>) -> Self {
        Self {
            class: MEMORY_CEILING_CLASS.to_string(),
            exit_code,
            message: one_line(&format!(
                "agent was killed at its scope's memory ceiling ({} bytes)",
                memory.describe()
            )),
            scope: Some((memory.peak_bytes, memory.limit_bytes)),
        }
    }

    #[must_use]
    pub fn class(&self) -> &str {
        &self.class
    }

    #[must_use]
    pub fn exit_code(&self) -> Option<i32> {
        self.exit_code
    }

    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The scope's `(memory.peak, MemoryMax)` at a `memory-ceiling` death.
    #[must_use]
    pub fn scope(&self) -> Option<(u64, Option<u64>)> {
        self.scope
    }

    /// The attributes this failure adds to a span close.
    #[must_use]
    pub fn attributes(&self) -> TraceAttributes {
        let mut attrs = TraceAttributes::new();
        attrs.insert(FAILURE_CLASS.to_owned(), self.class.clone());
        if let Some(code) = self.exit_code {
            attrs.insert(EXIT_CODE.to_owned(), code.to_string());
        }
        if let Some((peak, limit)) = self.scope {
            attrs.insert(SCOPE_PEAK_BYTES.to_owned(), peak.to_string());
            if let Some(limit) = limit {
                attrs.insert(SCOPE_LIMIT_BYTES.to_owned(), limit.to_string());
            }
        }
        if !self.message.is_empty() {
            attrs.insert(STATUS_MESSAGE.to_owned(), self.message.clone());
        }
        attrs
    }
}

/// Control characters become spaces and the result is cut to the 256-byte
/// attribute bound on a character boundary.
fn one_line(message: &str) -> String {
    let mut line = String::new();
    for c in message.trim().chars() {
        let c = if c.is_control() { ' ' } else { c };
        if line.len() + c.len_utf8() > 256 {
            break;
        }
        line.push(c);
    }
    line
}

thread_local! {
    static NOTED: RefCell<Option<RoleFailure>> = const { RefCell::new(None) };
}

/// Record why this thread's in-flight role tick failed. Called by the site
/// that observed the cause; a later note replaces an earlier one. Harmless
/// when no tick span is open (a pre-launch failure journals no span).
pub fn note_role_failure(failure: RoleFailure) {
    NOTED.with(|slot| *slot.borrow_mut() = Some(failure));
}

/// Drop any note left behind, so a tick starts clean.
pub(super) fn clear() {
    NOTED.with(|slot| slot.borrow_mut().take());
}

/// Take this thread's note.
pub(super) fn take() -> Option<RoleFailure> {
    NOTED.with(|slot| slot.borrow_mut().take())
}

/// The failure a closing tick reports: the noted one for a `Failure`, the
/// explicit [`UNCLASSIFIED`] fallback when nothing was noted, and `None` for
/// every other outcome (their `loom.admission.reason` already names them).
#[must_use]
pub fn for_outcome(outcome: &RoleTickOutcome, noted: Option<RoleFailure>) -> Option<RoleFailure> {
    match outcome {
        RoleTickOutcome::Failure(_) => Some(noted.unwrap_or_else(|| {
            RoleFailure::new(
                UNCLASSIFIED,
                None,
                "role tick failed after its launch; no cause was recorded",
            )
        })),
        _ => None,
    }
}

/// The failure a tick the version roll stopped reports for `role_tick.outcome`
/// (#12481): [`ROLL_INTERRUPTED`] for a `Failure` (whatever class a site noted
/// is a consequence of the stop), `None` for every other outcome.
#[must_use]
pub fn for_roll_stopped(outcome: &RoleTickOutcome) -> Option<RoleFailure> {
    matches!(outcome, RoleTickOutcome::Failure(_)).then(|| {
        RoleFailure::new(
            ROLL_INTERRUPTED,
            None,
            "role tick was stopped by a version roll; not a launch failure",
        )
    })
}

/// The tick that failed before its launch, for `role_tick.outcome` (#12028):
/// the noted class for a `Failure`, else the [`UNCLASSIFIED_PRE_LAUNCH`]
/// fallback; `None` for every other outcome.
#[must_use]
pub fn for_unlaunched(
    outcome: &RoleTickOutcome,
    noted: Option<RoleFailure>,
) -> Option<RoleFailure> {
    match outcome {
        RoleTickOutcome::Failure(_) => Some(noted.unwrap_or_else(|| {
            RoleFailure::new(
                UNCLASSIFIED_PRE_LAUNCH,
                None,
                "role tick failed before its launch; no cause was recorded",
            )
        })),
        _ => None,
    }
}

/// The fixed classes of the refusals that return a `RoleTickOutcome::Failure`
/// before a role launches (#12028). Each pairs a closed-vocabulary class with
/// a fixed message, so nothing from the free-form failure text can reach the
/// exported record.
pub mod pre_launch {
    use super::{note_role_failure, RoleFailure};

    /// One pre-launch refusal site's class and fixed message.
    #[derive(Debug, Clone, Copy)]
    pub struct PreLaunch {
        pub class: &'static str,
        pub message: &'static str,
    }

    const fn site(class: &'static str, message: &'static str) -> PreLaunch {
        PreLaunch { class, message }
    }

    pub const SPAWN_BIN_UNRESOLVED: PreLaunch =
        site("spawn-bin-unresolved", "role launcher script could not be resolved");
    pub const RESUME_REFUSED: PreLaunch =
        site("resume-refused", "roll resume refused: the binding moved to another runtime");
    pub const RESUME_SESSION_UNUSABLE: PreLaunch = site(
        "resume-session-unusable",
        "roll resume refused: the saved session id is not usable",
    );
    pub const WRITE_SCOPE_REFUSED: PreLaunch = site(
        "write-scope-refused",
        "this installation may not write to the workspace repository",
    );
    pub const SELECTION_PREPARE_FAILED: PreLaunch = site(
        "selection-prepare-failed",
        "the private account selection could not be prepared",
    );
    pub const LOGS_DIR_FAILED: PreLaunch =
        site("logs-dir-failed", "the role logs directory could not be created");
    pub const LOG_OPEN_FAILED: PreLaunch =
        site("log-open-failed", "the role log could not be opened");
    pub const LOG_HANDLE_FAILED: PreLaunch =
        site("log-handle-failed", "the role log handle could not be cloned");
    pub const PAUSED_FOR_ROLL: PreLaunch = site(
        "paused-for-roll",
        "launch refused: the daemon is pausing every agent for a version roll",
    );
    pub const HELD_FOR_DISK: PreLaunch =
        site("held-for-disk", "launch refused: a volume is below the disk admission floor");

    /// Every pre-launch site, for the contract tests.
    pub const ALL: &[PreLaunch] = &[
        SPAWN_BIN_UNRESOLVED,
        RESUME_REFUSED,
        RESUME_SESSION_UNUSABLE,
        WRITE_SCOPE_REFUSED,
        SELECTION_PREPARE_FAILED,
        LOGS_DIR_FAILED,
        LOG_OPEN_FAILED,
        LOG_HANDLE_FAILED,
        PAUSED_FOR_ROLL,
        HELD_FOR_DISK,
    ];

    /// Note `site` as the cause of the in-flight tick's failure.
    pub fn note(site: PreLaunch) {
        note_role_failure(RoleFailure::new(site.class, None, site.message));
    }
}

/// The fixed classes of a failed step-engine step, one per failing branch of
/// `step_spawn::capture::tick_outcome` (#12480). Each pairs a closed-vocabulary
/// class with a fixed message, so neither the free-form failure text nor the
/// exit code can reach the class.
pub mod step {
    use super::RoleFailure;

    /// One failed-step branch's class and fixed message.
    #[derive(Debug, Clone, Copy)]
    pub struct StepSite {
        pub class: &'static str,
        pub message: &'static str,
    }

    pub const TIMED_OUT: StepSite = StepSite {
        class: "step-timed-out",
        message: "step killed at its role timeout",
    };
    pub const CANCELLED: StepSite = StepSite {
        class: "step-cancelled",
        message: "step cancelled by an operator or a roll",
    };
    pub const OUTCOME_FAILED: StepSite = StepSite {
        class: "step-outcome-failed",
        message: "step session reported a failed outcome",
    };
    pub const EXIT_NONZERO: StepSite = StepSite {
        class: "step-exit-nonzero",
        message: "step exited with a non-zero status",
    };
    pub const STATUS_UNKNOWN: StepSite = StepSite {
        class: "step-status-unknown",
        message: "step exited with no status and no outcome line",
    };

    pub const NO_PR: StepSite = StepSite {
        class: "step-no-pr",
        message: "builder step exited cleanly but opened no PR",
    };
    pub const NO_OUTCOME_LINE: StepSite = StepSite {
        class: "step-no-outcome-line",
        message: "step exited cleanly but wrote no outcome line",
    };
    /// #13521: the same clean exit with no line, but the step opened a PR.
    pub const NO_OUTCOME_LINE_PR_OPENED: StepSite = StepSite {
        class: "step-no-outcome-line-pr-opened",
        message: "step exited cleanly and opened a PR but wrote no outcome line",
    };
    /// #13521: the same clean exit with no line and no PR, but the harness
    /// ended the run on the model's output-length cap, so the session never
    /// reached its turn's end.
    pub const NO_OUTCOME_LINE_LENGTH_CAPPED: StepSite = StepSite {
        class: "step-no-outcome-line-length-capped",
        message: "step ended on the model's output-length cap and wrote no outcome line",
    };
    /// #17036: the session pushed its branch and exited with no PR; before
    /// the claim was released, the daemon opened one from that branch.
    pub const PR_RECOVERED: StepSite = StepSite {
        class: "step-pr-recovered",
        message: "builder step pushed its branch without a PR; the daemon opened it",
    };
    /// #17036: the same branch, and the adopt path refused — the work stays
    /// on the branch, out of review.
    pub const NO_PR_PUSHED_BRANCH: StepSite = StepSite {
        class: "step-no-pr-pushed-branch",
        message: "builder step pushed its branch but opened no PR, and none could be opened",
    };
    /// #13966: the step died because its api-key seat was exhausted — the
    /// provider refused the launch and the seat is marked to its reset.
    pub const PROVIDER_EXHAUSTED: StepSite = StepSite {
        class: "step-provider-exhausted",
        message: "step ended on provider exhaustion; its api-key seat is marked to the reset",
    };
    /// #16599: the step ended on its provider's rate limit — the harness
    /// retried the refusal and never recovered. Charged like an exhausted
    /// seat (#13966): the item is not at fault.
    pub const RATE_LIMITED: StepSite = StepSite {
        class: "step-rate-limited",
        message: "step ended on a provider rate limit; its api-key seat is marked past the limit",
    };
    /// #16273: the step's scope killed it at its `MemoryMax` — the kernel's
    /// OOM kill, or a SIGKILL behind a limit the scope touched. Sized by
    /// [`super::RoleFailure::memory_ceiling`] (the peak and the limit ride
    /// the failure), never by [`StepSite::failure`].
    pub const MEMORY_CEILING: StepSite = StepSite {
        class: "memory-ceiling",
        message: "step was killed at its scope's memory ceiling",
    };

    /// Every step class, for the contract tests.
    pub const ALL: &[StepSite] = &[
        TIMED_OUT,
        CANCELLED,
        OUTCOME_FAILED,
        EXIT_NONZERO,
        STATUS_UNKNOWN,
        NO_PR,
        NO_OUTCOME_LINE,
        NO_OUTCOME_LINE_PR_OPENED,
        NO_OUTCOME_LINE_LENGTH_CAPPED,
        PR_RECOVERED,
        NO_PR_PUSHED_BRANCH,
        PROVIDER_EXHAUSTED,
        RATE_LIMITED,
        MEMORY_CEILING,
    ];

    impl StepSite {
        /// The failure this site reports, with the exit code when it has one.
        #[must_use]
        pub fn failure(self, exit_code: Option<i32>) -> RoleFailure {
            RoleFailure::new(self.class, exit_code, self.message)
        }
    }
}

#[cfg(test)]
mod tests;
