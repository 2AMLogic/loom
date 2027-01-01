//! Steps that ended and still await the outcome ledger (#11909).
//!
//! A step's end ([`SweepRegistry::end_step`]) runs under the registry lock,
//! often inside the reaper. It queues the step here; the work finder's step
//! tick drains the queue with the lock released, classifies each step and
//! records it (`step_dispatch::step_end`).
//!
//! **The post-state is the restore's read.** A dead step's claim release
//! (`restore_to_ready/step_restore.rs`) reads the item once, then writes the
//! restore. The ledger's post-state must be computed from that read, before
//! the write: a read after it would always see the claim gone. So the release
//! notes its post-state here ([`note_post`]), keyed by the step's sweep id,
//! and the tick takes it ([`take_post`]). The tick runs after both, so the
//! order of the end and the release does not matter (the reaper releases
//! then ends; startup adoption ends then releases).
//! The release notes its read before it decides anything: for the role
//! steps (`restore_role_step`) `note_step_post` precedes the release plan,
//! so the post-state is noted even when the plan then leaves the claim
//! untouched (its `Nothing` plan fires when the claim label is already
//! gone — the step released it, or another role advanced the item — or
//! when the item is frozen); the Builder's `restore_builder_step` notes
//! its read unconditionally too. The steps with no noted read are three:
//! the `skip_label_flip` early return, a `ChampionMerge` step (no claim
//! label), and a step whose item is held elsewhere — the reaper and startup
//! adoption check `step_claim_held_elsewhere` before `restore_step_claim`.
//! In these cases the tick reads the item itself. The guarded release for
//! a daemon roll records its Forge results in the pause manifest.
//! The queue is per workspace root and
//! in-memory: a step that ended just before a restart is not recorded, which
//! costs at most one cooldown the ledger would have armed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::step_role::StepRole;

/// How the step's process ended, as the reaper observed it (#15413).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Termination {
    /// It exited with this status. A signal death arrives here as the
    /// reaper's `128 + signal`; no signal is inferred from an ordinary
    /// numeric exit.
    Status(i32),
    /// It exited but no status was observed (for example after adoption).
    #[default]
    StatusUnavailable,
    /// Killed at its role's timeout.
    TimedOut,
    /// Cancelled by an operator or a roll.
    Cancelled,
}

impl From<super::capture::StepEnd> for Termination {
    fn from(end: super::capture::StepEnd) -> Self {
        use super::capture::StepEnd;
        match end {
            StepEnd::Exited(Some(code)) => Self::Status(code),
            StepEnd::Exited(None) => Self::StatusUnavailable,
            StepEnd::TimedOut => Self::TimedOut,
            StepEnd::Cancelled => Self::Cancelled,
        }
    }
}

/// What is known about one attempt's end and where its output lives
/// (#15413), carried with the queued step to the failed-Builder notice.
/// Never a transcript: a raw log can hold credentials, so the notice points
/// at it instead.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AttemptEvidence {
    pub termination: Termination,
    /// The worker host the step ran on (`host_identity`).
    pub host: String,
    /// How long the process ran, sampled when it ended (before any forge
    /// call), so a slow forge does not inflate the displayed runtime.
    pub ran_for: Duration,
    /// The step's log, relative to the workspace root when it is under it.
    pub log: String,
    /// An untyped fast exit 78 with no outcome line
    /// ([`super::capture::never_started_reason`] answered `launch_rejected`):
    /// the coarse launch rejection, when no typed reason was reported.
    pub launch_rejected: bool,
    /// The step died at its scope's memory ceiling (#16273): the scope's
    /// peak, limit and `memory.events` at the death, read by the end
    /// ([`super::capture::step_memory_ceiling`]). The ledger names the
    /// ceiling and the peak from it, in its reason and in the park comment.
    pub memory_ceiling: Option<crate::ram_peaks::ScopeMemory>,
    /// The runtime the step's launch reported (`# LOOM_RUNTIME_RESOLVED`):
    /// which route the attempt ran on. `None` when none was reported, so a
    /// launch that never started is attributed to no route (#16802).
    pub runtime: Option<String>,
    /// What the claim release did with a clean-exit Builder step's pushed
    /// branch that had no PR (#17036); `None` for every other step.
    pub pr_recovery: Option<PrRecovery>,
    /// An open PR observed on the Builder branch by the optional tracing
    /// read (#18123). Recovery and verified issue links take precedence.
    pub open_branch_pr: Option<u32>,
    /// Release evidence at launch, retained until the Champion rung is written.
    pub hold_observation: Option<crate::step_dispatch::reeval_ladder::HoldObservation>,
    /// #16601: the cooldown the rate limit put on the key the launch ran
    /// against (`ProviderRefusal::RateLimited`'s own), which the relaunch
    /// waits for. `None` for every other end, and for a rate limit whose
    /// feedback recorded no mark.
    pub rate_limit: Option<RateLimitCooldown>,
}

/// The cooldown a terminal rate limit put on the key a launch ran against
/// (#16601): what the provider's exit-time feedback bad-marked
/// (`api_keys_pool::BadMark`), carried beside [`ProviderRefusal::RateLimited`]
/// so the relaunch can wait for it instead of for a fixed delay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitCooldown {
    /// The pool key the refused launch ran against.
    pub key: String,
    /// Unix seconds after which the key is selectable again; `None` when the
    /// mark holds it until an explicit unmark.
    pub resets_at: Option<u64>,
}

/// What became of a clean-exit Builder step's pushed, PR-less branch
/// (#17036), as its claim release decided it. One value, and every token the
/// ledger, the captain release and the role attempt record for it comes from
/// here ([`ProviderRefusal`]'s shape), so no two of them can disagree about
/// one step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrRecovery {
    /// The branch had no PR; the daemon opened `pr` from it before the
    /// claim was released.
    Opened(u32),
    /// The branch had no PR and the adopt path refused or failed: the work
    /// stays on the branch, out of review.
    Refused,
}

impl PrRecovery {
    /// The PR the daemon opened.
    #[must_use]
    pub fn opened_pr(self) -> Option<u32> {
        match self {
            Self::Opened(pr) => Some(pr),
            Self::Refused => None,
        }
    }

    /// The ledger's outcome ([`crate::step_dispatch::outcome_ledger`]): an
    /// opened PR is the Builder's verdict, under its own token; a recovery
    /// that was refused is a failure whose reason names the branch.
    #[must_use]
    pub fn ledger_outcome(self) -> crate::step_dispatch::outcome_ledger::StepOutcome {
        use crate::step_dispatch::outcome_ledger::{self, OutcomeClass, StepOutcome};
        match self {
            Self::Opened(_) => {
                StepOutcome::new(OutcomeClass::Verdict, outcome_ledger::PR_RECOVERED)
            }
            Self::Refused => StepOutcome::new(OutcomeClass::Failed, outcome_ledger::PUSHED_NO_PR),
        }
    }

    /// The captain release outcome and reason (#12450): a PR the daemon
    /// opened is progress, never a no-progress release. A refused recovery
    /// changes nothing there, so `None`.
    #[must_use]
    pub fn release_outcome(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Opened(_) => Some((
                super::capture::StepOutcomeClass::Verdict.as_str(),
                crate::step_dispatch::outcome_ledger::PR_RECOVERED,
            )),
            Self::Refused => None,
        }
    }

    /// The role attempt's failure site
    /// ([`crate::observability::lifecycle::step`]).
    #[must_use]
    pub fn step_site(self) -> crate::observability::lifecycle::step::StepSite {
        use crate::observability::lifecycle::step;
        match self {
            Self::Opened(_) => step::PR_RECOVERED,
            Self::Refused => step::NO_PR_PUSHED_BRANCH,
        }
    }
}

/// Why a step's launch was refused by its provider, as its exit-time
/// feedback classified it (#13966, #16599). One value, and every token the
/// ledger, the captain, the lease reap and the role attempt record for it
/// comes from here, so no two of them can disagree about one step. The
/// step's `loom.sweep` close reads the same value (`span::step_failure`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderRefusal {
    /// The seat's allowance is used up to its reset: the launch died on an
    /// empty credential (#13966).
    Exhausted,
    /// The provider's transient request limit ended the launch — the
    /// harness retried it and never recovered (#16599).
    RateLimited,
}

impl ProviderRefusal {
    /// The word the daemon log and the failure detail carry.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Exhausted => "exhausted",
            Self::RateLimited => "rate-limited",
        }
    }

    /// The ledger's refusal reason ([`crate::step_dispatch::outcome_ledger`]):
    /// an uncharged refusal for both.
    #[must_use]
    pub fn ledger_reason(self) -> &'static str {
        match self {
            Self::Exhausted => crate::step_dispatch::outcome_ledger::PROVIDER_EXHAUSTED,
            Self::RateLimited => crate::step_dispatch::outcome_ledger::RATE_LIMITED,
        }
    }

    /// The captain release outcome ([`crate::fleet_dispatch::table`]): the
    /// row ends and nothing is held.
    #[must_use]
    pub fn release_outcome(self) -> &'static str {
        match self {
            Self::Exhausted => crate::fleet_dispatch::table::PROVIDER_EXHAUSTED_OUTCOME,
            Self::RateLimited => crate::fleet_dispatch::table::RATE_LIMITED_OUTCOME,
        }
    }

    /// The lease reap reason ([`crate::pr_lease_reap`]): the run died on the
    /// provider, not on the PR.
    #[must_use]
    pub fn reap_reason(self) -> &'static str {
        match self {
            Self::Exhausted => crate::pr_lease_reap::REASON_PROVIDER_EXHAUSTED,
            Self::RateLimited => crate::pr_lease_reap::REASON_RATE_LIMITED,
        }
    }

    /// The role attempt's failure site
    /// ([`crate::observability::lifecycle::step`]).
    #[must_use]
    pub fn step_site(self) -> crate::observability::lifecycle::step::StepSite {
        use crate::observability::lifecycle::step;
        match self {
            Self::Exhausted => step::PROVIDER_EXHAUSTED,
            Self::RateLimited => step::RATE_LIMITED,
        }
    }
}

/// One ended step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndedStep {
    pub sweep_id: String,
    /// The number the step ran on (the PR for a PR step).
    pub item: u32,
    pub role: StepRole,
    pub log_path: PathBuf,
    pub ran_for: Duration,
    /// Killed at its role's timeout.
    pub timed_out: bool,
    /// The exit-time provider feedback classified the launch's failure as a
    /// provider refusal (#13966, #16599): the launch died on its api-key
    /// seat, so the ledger records a refusal, never a run or a cooldown.
    /// Whether the model was reached first does not matter — the provider,
    /// not the item, ended the run.
    pub provider_refusal: Option<ProviderRefusal>,
    /// The launcher's own typed preflight-rejection reason for THIS attempt
    /// (#14634): a `preflight_<stage>` token from the worker launcher's
    /// per-spawn socket (or the coarse `preflight_rejected`), accepted only
    /// when the worker exited 78 and wrote no outcome line. The step-log
    /// marker is diagnostic, never the classifier input. The report is
    /// spent only where the ledger would otherwise have recorded
    /// `unclassified`; ownership release, the `failed` class and the
    /// fast-fail ladder are unchanged.
    pub launch_rejection: Option<&'static str>,
    /// The step's own Codex terminal record said the runtime's sandbox
    /// refused every tool call (`SANDBOX_UNAVAILABLE`, #14455): nothing ran,
    /// so the ledger records `failed` / `sandbox_unavailable` and charges the
    /// item nothing.
    pub sandbox_unavailable: bool,
    /// The termination and log pointer the failed-Builder notice shows (#15413).
    pub attempt: AttemptEvidence,
}

type Queue = HashMap<PathBuf, Vec<EndedStep>>;
type Posts = HashMap<(PathBuf, String), Option<crate::step_dispatch::outcome_ledger::PostState>>;

fn posts() -> &'static Mutex<Posts> {
    static POSTS: OnceLock<Mutex<Posts>> = OnceLock::new();
    POSTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Note the post-state a step's claim release read (`None`: the read
/// failed), before its restore write.
pub(crate) fn note_post(
    root: &Path,
    sweep_id: &str,
    post: Option<crate::step_dispatch::outcome_ledger::PostState>,
) {
    let mut p = posts()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if p.len() >= 4 * MAX_QUEUED {
        p.clear();
    }
    p.insert((root.to_path_buf(), sweep_id.to_string()), post);
}

/// The post-state noted for `sweep_id`: `Some(read)` when its release took
/// one (`read` is `None` for a failed read), `None` when none was noted.
/// A noted failed read is not final (#14899): `step_end::settle` reads the
/// item itself when the note is absent *or* failed, so only no successful
/// read at all classifies `probe_failed`.
#[must_use]
pub fn take_post(
    root: &Path,
    sweep_id: &str,
) -> Option<Option<crate::step_dispatch::outcome_ledger::PostState>> {
    posts()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&(root.to_path_buf(), sweep_id.to_string()))
}

/// As [`take_post`], but leaves the noted post-state for the tick (#14234):
/// the step's span close reads it before the classifier runs, and
/// [`take_post`] must still hand it to `step_end::settle` afterwards.
#[must_use]
pub(crate) fn peek_post(
    root: &Path,
    sweep_id: &str,
) -> Option<Option<crate::step_dispatch::outcome_ledger::PostState>> {
    posts()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(root.to_path_buf(), sweep_id.to_string()))
        .copied()
}

fn queue() -> &'static Mutex<Queue> {
    static QUEUE: OnceLock<Mutex<Queue>> = OnceLock::new();
    QUEUE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// At most this many ended steps wait per root; older ones are dropped.
const MAX_QUEUED: usize = 256;

pub fn push(root: &Path, step: EndedStep) {
    let mut q = queue()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let list = q.entry(root.to_path_buf()).or_default();
    list.push(step);
    if list.len() > MAX_QUEUED {
        list.remove(0);
    }
}

/// Every step of `root` that ended since the last call.
#[must_use]
pub fn take(root: &Path) -> Vec<EndedStep> {
    queue()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(root)
        .unwrap_or_default()
}
