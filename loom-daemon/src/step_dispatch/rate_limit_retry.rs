//! The relaunch a rate-limited step waits for (#16601).
//!
//! A step whose launch ended on a provider rate limit (`rate_limited`,
//! #16599) is charged nothing, and before this module nothing else happened
//! either: the item's claim went back to its ready label, any host could
//! draw it, and the next launch started from scratch — elsewhere, without
//! the uncommitted work the refused session had left in its worktree.
//!
//! # The rule
//!
//! The ended step's provider feedback names the key it ran against and the
//! cooldown the rate limit put on it (`RateLimitCooldown`). The outcome
//! ledger records a [`Relaunch`] for the `(item, step)` pair and arms that
//! cooldown on it ([`CooldownCause::RateLimitRetry`]), so:
//!
//! - until the key's deadline no draw on this host relaunches the step — not
//!   on another key of the same runtime, not on another runtime;
//! - the fleet-dispatch captain holds the item for this host until the same
//!   deadline (`fleet_dispatch::table`), so no other host draws it either,
//!   and a host that is lost frees it with its row;
//! - after the deadline the pair is drawn again, and its launch is the
//!   relaunch: on this host, where the refused session's worktree is, on the
//!   runtime it ran on ([`RelaunchPlan::Pinned`]) — never in a private clone,
//!   which cannot see that worktree ([`CONTAINMENT_NOTE`]).
//!
//! # The budget
//!
//! At most [`SAME_RUNTIME_RELAUNCHES`] consecutive relaunches of one runtime
//! may end on a rate limit before that runtime is given up: the next
//! relaunch is the preference walk's next eligible runtime, excluding every
//! runtime already given up ([`RelaunchPlan::Fallback`]), still on the host
//! checkout. A relaunch on the new runtime that ends on a rate limit starts
//! that runtime's own count. When the walk has no runtime left to offer the
//! retry is abandoned and the refusal takes the ordinary unavailable-runtime
//! handling — a cooldown, no retry loop — and the worktree is left as it is.
//!
//! # What ends a retry
//!
//! - an ended step on the pair whose outcome is not `rate_limited`: the
//!   relaunch ran, or something else did, and finished;
//! - [`Relaunch::expired`]: [`RETRY_LIFETIME`] since the first refusal, so a
//!   runtime that never comes back cannot pin the item to its host for good;
//! - an abandoned fallback, above.
//!
//! A spawn-time refusal (a pinned runtime with no free seat, say) ends
//! nothing: it is a wait like any other, paced by the ledger's own cooldowns.
//!
//! [`CooldownCause::RateLimitRetry`]: super::outcome_ledger::CooldownCause::RateLimitRetry

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::outcome_ledger::{DEFAULT_REFUSAL_COOLDOWN, MAX_SHORT_COOLDOWN};
use crate::sweep_registry::step_spawn::ended::RateLimitCooldown;

/// Relaunches of one runtime that may end on a rate limit in a row before
/// the next eligible runtime is tried for the same step.
pub const SAME_RUNTIME_RELAUNCHES: u32 = 3;

/// How long a retry may stand, counted from the refusal that armed it.
pub const RETRY_LIFETIME: Duration = MAX_SHORT_COOLDOWN;

/// The wait a rate limit arms when its mark recorded no deadline.
pub const UNDEADLINED_WAIT: Duration = DEFAULT_REFUSAL_COOLDOWN;

/// The obligation a relaunch barred from private-clone containment carries
/// in its admission rejection, so the spawn can tell a runtime that cannot
/// see the worktree from one that is merely busy.
pub const CONTAINMENT_NOTE: &str =
    "a relaunch must see the worktree its rate-limited launch left its edits in, which a \
     private-clone session cannot (#16601)";

/// Seconds until a key marked until `resets_at` is selectable again at
/// `now` (Unix seconds): the mark's own deadline, or
/// [`UNDEADLINED_WAIT`] when it recorded none, never past
/// [`MAX_SHORT_COOLDOWN`] and never negative. Pure.
#[must_use]
pub fn wait_secs(resets_at: Option<u64>, now: i64) -> u64 {
    let deadline = resets_at.map_or_else(
        || now.saturating_add(i64::try_from(UNDEADLINED_WAIT.as_secs()).unwrap_or(i64::MAX)),
        |at| i64::try_from(at).unwrap_or(i64::MAX),
    );
    let secs = deadline.saturating_sub(now).max(0);
    u64::try_from(secs)
        .unwrap_or(u64::MAX)
        .min(MAX_SHORT_COOLDOWN.as_secs())
}

/// The relaunch a rate-limited end left an `(item, step)` pair waiting for
/// (#16601): kept on the pair's ledger entry, so it survives a restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relaunch {
    /// The runtime the refused launch ran on, pinned until `relaunches`
    /// reaches [`SAME_RUNTIME_RELAUNCHES`]. `None` when the launch reported
    /// none: the relaunch is the fallback walk at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    /// Relaunches on `runtime` that ended on a rate limit, not counting the
    /// launch that first put the runtime on the retry.
    pub relaunches: u32,
    /// Runtimes whose budget is spent, left out of the fallback walk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded: Vec<String>,
    /// The pool key the refused launch ran against.
    pub key: String,
    /// Unix seconds after which that key is selectable again; `None` when its
    /// mark recorded no deadline, and the relaunch waits
    /// [`UNDEADLINED_WAIT`] instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
    /// The refusal that armed the retry, which bounds its life
    /// ([`RETRY_LIFETIME`]).
    pub armed_at: DateTime<Utc>,
}

impl Relaunch {
    /// The retry a rate-limited end arms on a pair that has none, or whose
    /// last one is over: `runtime` is pinned, nothing has relaunched yet.
    #[must_use]
    pub fn first(runtime: Option<&str>, cooldown: &RateLimitCooldown, now: DateTime<Utc>) -> Self {
        Self {
            runtime: runtime.map(str::to_string),
            relaunches: 0,
            excluded: Vec::new(),
            key: cooldown.key.clone(),
            resets_at: cooldown.resets_at,
            armed_at: now,
        }
    }

    /// The retry after a launch on `runtime` the provider rate-limited
    /// again. One more relaunch of the pinned runtime, or — when the
    /// fallback walk had moved the relaunch to another runtime — that
    /// runtime's count starting at the relaunch just spent on it. The wait
    /// follows the new mark; the lifetime stays counted from the refusal
    /// that armed the retry ([`Self::armed_at`]).
    #[must_use]
    pub fn refused_again(&self, runtime: Option<&str>, cooldown: &RateLimitCooldown) -> Self {
        let mut next = self.clone();
        next.key = cooldown.key.clone();
        next.resets_at = cooldown.resets_at;
        if runtime.is_some() && self.runtime.as_deref() == runtime {
            next.relaunches = self.relaunches.saturating_add(1);
        } else {
            next.runtime = runtime.map(str::to_string);
            next.relaunches = u32::from(runtime.is_some());
        }
        next.retire_spent_runtime();
        next
    }

    /// Move a pinned runtime whose budget is spent into [`Self::excluded`],
    /// once, so the fallback walk leaves it out.
    fn retire_spent_runtime(&mut self) {
        if self.relaunches < SAME_RUNTIME_RELAUNCHES {
            return;
        }
        if let Some(runtime) = self.runtime.take() {
            if !self.excluded.contains(&runtime) {
                self.excluded.push(runtime);
            }
        }
    }

    /// What the next launch of the pair is (#16601).
    #[must_use]
    pub fn plan(&self) -> RelaunchPlan {
        match &self.runtime {
            Some(runtime) if self.relaunches < SAME_RUNTIME_RELAUNCHES => RelaunchPlan::Pinned {
                runtime: runtime.clone(),
            },
            _ => RelaunchPlan::Fallback {
                excluded: self.excluded.clone(),
            },
        }
    }

    /// When the refused key is selectable again: its mark's deadline, or
    /// [`UNDEADLINED_WAIT`] after the refusal that armed the retry.
    #[must_use]
    pub fn until(&self) -> DateTime<Utc> {
        self.resets_at
            .and_then(|at| {
                DateTime::<Utc>::from_timestamp(i64::try_from(at).unwrap_or(i64::MAX), 0)
            })
            .unwrap_or_else(|| {
                self.armed_at
                    + chrono::Duration::from_std(UNDEADLINED_WAIT)
                        .unwrap_or_else(|_| chrono::Duration::zero())
            })
    }

    /// Whether the retry outlived [`RETRY_LIFETIME`] at `now`.
    #[must_use]
    pub fn expired(&self, now: DateTime<Utc>) -> bool {
        let life =
            chrono::Duration::from_std(RETRY_LIFETIME).unwrap_or_else(|_| chrono::Duration::zero());
        now >= self.armed_at + life
    }
}

/// How the pair's next launch is placed (#16601).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelaunchPlan {
    /// On the runtime the refused launch ran on, within its budget.
    Pinned { runtime: String },
    /// On the preference walk's next eligible runtime, leaving out every
    /// runtime whose budget is spent.
    Fallback { excluded: Vec<String> },
}

impl RelaunchPlan {
    /// The runtime this plan pins the launch to, when it pins one.
    #[must_use]
    pub fn pinned(&self) -> Option<&str> {
        match self {
            Self::Pinned { runtime } => Some(runtime),
            Self::Fallback { .. } => None,
        }
    }

    /// The runtimes the walk must leave out.
    #[must_use]
    pub fn excluded(&self) -> &[String] {
        match self {
            Self::Pinned { .. } => &[],
            Self::Fallback { excluded } => excluded,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn cooldown(resets_at: Option<u64>) -> RateLimitCooldown {
        RateLimitCooldown {
            key: "zai-1".to_string(),
            resets_at,
        }
    }

    #[test]
    fn the_wait_is_the_key_s_own_deadline() {
        assert_eq!(wait_secs(Some(1_200), 1_000), 200);
        // A deadline already past waits nothing.
        assert_eq!(wait_secs(Some(900), 1_000), 0);
        // No deadline: the fixed default, never the 24 h ceiling.
        assert_eq!(wait_secs(None, 1_000), UNDEADLINED_WAIT.as_secs());
        // Never past the ceiling, whatever the mark says.
        assert_eq!(wait_secs(Some(u64::MAX), 1_000), MAX_SHORT_COOLDOWN.as_secs());
    }

    #[test]
    fn the_runtime_is_pinned_until_its_budget_is_spent() {
        let now = Utc::now();
        let first = Relaunch::first(Some("claude"), &cooldown(Some(1_000)), now);
        assert_eq!(
            first.plan(),
            RelaunchPlan::Pinned {
                runtime: "claude".into()
            }
        );
        assert_eq!(first.until().timestamp(), 1_000);
        let again = first.refused_again(Some("claude"), &cooldown(Some(2_000)));
        assert_eq!(again.relaunches, 1);
        assert_eq!(
            again.plan(),
            RelaunchPlan::Pinned {
                runtime: "claude".into()
            }
        );
        assert_eq!(again.until().timestamp(), 2_000, "the wait follows the latest mark");
        let third = again
            .refused_again(Some("claude"), &cooldown(Some(3_000)))
            .refused_again(Some("claude"), &cooldown(Some(4_000)));
        assert_eq!(third.relaunches, SAME_RUNTIME_RELAUNCHES);
        assert_eq!(
            third.plan(),
            RelaunchPlan::Fallback {
                excluded: vec!["claude".into()]
            },
            "three relaunches on the same runtime give it up"
        );
    }

    #[test]
    fn a_fallback_runtime_counts_its_own_relaunches() {
        let now = Utc::now();
        let mut retry = Relaunch::first(Some("claude"), &cooldown(None), now);
        for _ in 0..SAME_RUNTIME_RELAUNCHES {
            retry = retry.refused_again(Some("claude"), &cooldown(None));
        }
        assert_eq!(retry.excluded, vec!["claude".to_string()]);
        // The fallback walk landed on codex, which the provider limited too.
        let moved = retry.refused_again(Some("codex"), &cooldown(None));
        assert_eq!(moved.runtime.as_deref(), Some("codex"));
        assert_eq!(moved.relaunches, 1, "the relaunch just spent counts on codex");
        assert_eq!(moved.excluded, vec!["claude".to_string()]);
        assert_eq!(
            moved.plan(),
            RelaunchPlan::Pinned {
                runtime: "codex".into()
            }
        );
        let spent = moved
            .clone()
            .refused_again(Some("codex"), &cooldown(None))
            .refused_again(Some("codex"), &cooldown(None));
        assert_eq!(
            spent.excluded,
            vec!["claude".to_string(), "codex".to_string()],
            "each given-up runtime is left out once"
        );
        assert_eq!(
            spent.plan(),
            RelaunchPlan::Fallback {
                excluded: spent.excluded.clone()
            }
        );
    }

    #[test]
    fn a_launch_that_reported_no_runtime_falls_back_at_once() {
        let now = Utc::now();
        let retry = Relaunch::first(None, &cooldown(None), now);
        assert_eq!(
            retry.plan(),
            RelaunchPlan::Fallback {
                excluded: Vec::new()
            }
        );
        assert_eq!(retry.until(), now + chrono::Duration::from_std(UNDEADLINED_WAIT).unwrap());
    }

    #[test]
    fn the_retry_outlives_no_lifetime() {
        let now = Utc::now();
        let retry = Relaunch::first(Some("claude"), &cooldown(Some(1_000)), now);
        assert!(!retry.expired(now));
        let life = chrono::Duration::from_std(RETRY_LIFETIME).unwrap();
        assert!(!retry.expired(now + life - chrono::Duration::seconds(1)));
        assert!(retry.expired(now + life));
    }

    #[test]
    fn a_relaunch_round_trips_through_its_ledger_entry() {
        let now = Utc::now();
        let retry = Relaunch::first(Some("claude"), &cooldown(Some(1_000)), now);
        let json = serde_json::to_string(&retry).unwrap();
        assert_eq!(serde_json::from_str::<Relaunch>(&json).unwrap(), retry);
    }
}
