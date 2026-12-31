//! Builder escalation to Codex after two failed GLM attempts on one issue
//! (#16802; operator ruling 2026-12-04).
//!
//! A Builder step on the GLM-first route (OpenCode on a Z.ai seat, the
//! GLM-first ruling of 2AMLogic/.loom#600) that failed was simply redrawn on
//! the same route. On 2026-12-04 most OpenCode Builder failures were Z.ai
//! quota refusals, on every host: Builders starved while Codex seats still had
//! headroom.
//!
//! # The rule
//!
//! The outcome ledger counts, per issue, the Builder attempts that ran on the
//! GLM route ([`GLM_ROUTE`]) and failed ([`counts`]). Once the streak holds
//! [`THRESHOLD`] failures, the issue's next Builder draw is pinned to Codex
//! ([`ESCALATION_ROUTE`]): the preference walk runs over that one tap, so a
//! host with no Codex headroom refuses the step ([`WAIT_REASON`]) and the
//! draw asks again later. Claude is never in the walked list, so an
//! escalation can never land on it. The first two attempts draw as before.
//!
//! # What counts
//!
//! A Builder step whose recorded runtime is the GLM route and whose outcome is
//! a failure: every `failed` reason (a crash, a timeout, an unclassified exit,
//! the memory ceiling) and the two provider refusals the ledger otherwise
//! charges nothing for (`provider_exhausted`, `rate_limited`). A spawn-time
//! refusal ran no session, so it has no runtime and adds zero. A `noop` (the
//! Builder's own `.no-changes-needed` conclusion) and a state refusal are the
//! role doing its job, not a failed attempt: they neither count nor reset.
//!
//! # What resets the streak
//!
//! - a verdict on the issue (any role: a Builder that opened a PR, a Curator
//!   that rewrote its scope), with the rest of the item's ledger history;
//! - a new issue body, or a new head on the open PR built from the issue's
//!   Builder branch ([`Inputs`]): the work is no longer what failed. The
//!   inputs are compared at each counted failure (a change between two
//!   failures restarts the streak at one) and when the pin is decided (a
//!   change after the threshold unpins the draw). An input that could not be
//!   read proves nothing: the streak stands.
//!
//! An operator pin (`LOOM_RUNTIME_BUILDER`, `LOOM_RUNTIME`) still wins
//! outright: it disables the preference walk the pin rides on, as it does for
//! every preference list.
//!
//! # Cost
//!
//! The forge is asked for an issue's inputs only when it matters: two REST
//! reads per counted failure, and two per Builder draw of an issue whose
//! streak already reached the threshold.

use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::outcome_ledger::{OutcomeClass, StepOutcome, PROVIDER_EXHAUSTED, RATE_LIMITED};
use crate::step_role::StepRole;

/// Failed GLM-route Builder attempts on one issue before its next draw is
/// pinned to Codex.
pub const THRESHOLD: u32 = 2;

/// The runtime of the GLM-first Builder route.
pub const GLM_ROUTE: &str = "opencode";

/// The runtime an escalated Builder draw is pinned to. Never Claude: the
/// scarcer subscription pool.
pub const ESCALATION_ROUTE: &str = "codex";

/// The spawn refusal of an escalated Builder draw no Codex seat could serve
/// (#16802): a wait, not a fault of the item. The step is drawn again once the
/// ledger's refusal cooldown ends, still pinned to Codex.
pub const WAIT_REASON: &str = "codex_unavailable";

/// The `pr_head` of an issue whose forge read verified there is no open PR on
/// its Builder branch, as distinct from an unreadable answer (`None`).
pub const NO_PR: &str = "";

/// The inputs a Builder attempt on an issue ran against. Each field is
/// `Some` when it was read (an empty body has a digest of its own; a verified
/// absent PR is `Some("")`, [`NO_PR`]) and `None` when it could not be read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inputs {
    /// The digest of the issue body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// The head SHA of the open PR built from the issue's Builder branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_head: Option<String>,
}

impl Inputs {
    /// Whether an input read on both sides differs. An unread input on either
    /// side proves nothing.
    #[must_use]
    pub fn changed(&self, other: &Self) -> bool {
        differs(self.body.as_deref(), other.body.as_deref())
            || differs(self.pr_head.as_deref(), other.pr_head.as_deref())
    }

    /// Whether neither input was read.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.body.is_none() && self.pr_head.is_none()
    }
}

fn differs(a: Option<&str>, b: Option<&str>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a != b)
}

/// The streak of failed GLM-route Builder attempts on one issue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Streak {
    /// Consecutive counted failures, saturating at `u32::MAX`.
    pub failures: u32,
    /// The inputs at the last counted failure.
    #[serde(default)]
    pub inputs: Inputs,
}

impl Streak {
    /// The streak after one more counted failure that ran against `inputs`:
    /// when the inputs moved since the last failure, the streak starts over.
    #[must_use]
    pub fn after_failure(&self, inputs: &Inputs) -> Self {
        if self.failures > 0 && !self.inputs.changed(inputs) {
            // Continuing the streak: an input this failure could not read
            // keeps what an earlier failure did read, so a transient forge
            // error never makes the streak immune to a later change.
            return Self {
                failures: self.failures.saturating_add(1),
                inputs: Inputs {
                    body: inputs.body.clone().or_else(|| self.inputs.body.clone()),
                    pr_head: inputs
                        .pr_head
                        .clone()
                        .or_else(|| self.inputs.pr_head.clone()),
                },
            };
        }
        Self {
            failures: 1,
            inputs: inputs.clone(),
        }
    }

    /// Whether the streak has earned the Codex pin for a draw against `inputs`.
    #[must_use]
    pub fn earned(&self, inputs: &Inputs) -> bool {
        self.failures >= THRESHOLD && !self.inputs.changed(inputs)
    }

    /// The pin this streak earned.
    #[must_use]
    pub fn escalation(&self) -> Escalation {
        Escalation {
            from: GLM_ROUTE.to_string(),
            failures: self.failures,
        }
    }
}

/// The Codex pin of one Builder draw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Escalation {
    /// The GLM route the counted failures ran on.
    pub from: String,
    /// The consecutive counted failures behind the pin.
    pub failures: u32,
}

/// Whether a step that ran on `runtime` and ended `outcome` is a failed
/// GLM-route Builder attempt (module docs, "What counts"). Pure.
#[must_use]
pub fn counts(step: StepRole, runtime: Option<&str>, outcome: &StepOutcome) -> bool {
    if step != StepRole::Builder || runtime != Some(GLM_ROUTE) {
        return false;
    }
    match outcome.class {
        OutcomeClass::Failed => true,
        OutcomeClass::Refused => {
            matches!(outcome.reason.as_str(), PROVIDER_EXHAUSTED | RATE_LIMITED)
        }
        OutcomeClass::Verdict | OutcomeClass::Noop => false,
    }
}

/// Whether a failed launch admission under an escalation is the pinned Codex
/// tap failing to serve it: the preference walk's own fail-closed refusal, or
/// the Codex pool's pre-spawn gate. Any other failure belongs to a runtime the
/// pin did not choose (an operator pin's) and keeps its own refusal. Pure.
#[must_use]
pub fn is_codex_wait(outcome: &crate::role_runner::RoleTickOutcome) -> bool {
    is_codex_wait_unless_pinned(outcome, false)
}

/// [`is_codex_wait`] given whether an operator pin decided the launch: a pin
/// rode the static path, so a Codex pool refusal under it is the pin's own,
/// not the escalation's wait.
#[must_use]
pub fn is_codex_wait_unless_pinned(
    outcome: &crate::role_runner::RoleTickOutcome,
    operator_pinned: bool,
) -> bool {
    if operator_pinned {
        return false;
    }
    use crate::role_runner::{CredentialPool, RoleTickOutcome};
    match outcome {
        // #17963: a Codex seat that lacks a declared capability is not a wait
        // for Codex headroom, whatever walk reported it; escalation never
        // lifts the capability check.
        RoleTickOutcome::RuntimeRejected(rejection)
            if crate::runtime_preference::is_capability_missing(rejection) =>
        {
            false
        }
        RoleTickOutcome::RuntimeRejected(rejection) => {
            rejection.source == crate::runtime_admission::RuntimeSource::Preference
        }
        RoleTickOutcome::PoolExhausted { pool, .. } => *pool == CredentialPool::CodexAccounts,
        _ => false,
    }
}

/// The first 16 hex characters of `text`'s SHA-256 digest.
fn digest(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))[..16].to_string()
}

/// The inputs of issue `item` in `slug`, read through `gh_bin`: the digest of
/// its body and the head of the open PR on its Builder branch. An unreadable
/// answer leaves its field `None`; a verified absent PR is `Some(NO_PR)`.
/// Nothing here fails.
pub fn inputs_at(gh_bin: &Path, root: &Path, slug: &str, item: u32) -> Inputs {
    use crate::claim_reconciliation::gh_call;
    let issue_path = format!("repos/{slug}/issues/{item}");
    let body = gh_call::ok_stdout(
        gh_call::read("glm.issue_inputs", gh_bin, root).args(["api", &issue_path]),
    )
    .and_then(|out| serde_json::from_slice::<serde_json::Value>(&out).ok())
    .map(|issue| {
        digest(
            issue
                .get("body")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(""),
        )
    });
    let pr_head = slug.split_once('/').and_then(|(owner, _)| {
        let branch = crate::work_finder::landed_prefilter::builder_branch(item);
        let pulls = format!("repos/{slug}/pulls?state=open&head={owner}:{branch}&per_page=1");
        let out = gh_call::ok_stdout(
            gh_call::read("glm.pr_head_inputs", gh_bin, root).args(["api", &pulls]),
        )?;
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&out).ok()?;
        match rows.first() {
            None => Some(NO_PR.to_owned()),
            Some(row) => row
                .pointer("/head/sha")
                .and_then(serde_json::Value::as_str)
                .filter(|sha| !sha.is_empty())
                .map(str::to_owned),
        }
    });
    Inputs { body, pr_head }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "glm_escalation_tests.rs"]
mod tests;
