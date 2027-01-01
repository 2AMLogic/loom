//! Non-preemptive PR preference. Origin is a trusted historical fact; this
//! queue is only a plan. Role-specific live claims, checks and permissions
//! still decide whether a row can advance.
use std::path::Path;

use serde_json::{json, Value};

use crate::comment_trust::TrustPolicy;
use crate::provenance::origin::WorkOrigin;

mod ci_gate;
#[cfg(test)]
mod ci_gate_tests;
mod listing;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod workflow_shaped_tests;
pub use ci_gate::{
    cached_answer as ci_pending_cached, cached_facts as ci_gate_cached_facts, ci_pending,
    CiGateFacts,
};
pub use listing::{
    ci_pending_at_sha, ci_pending_head, fetch_queue, has_judge_fallback, has_judge_work,
    CiGateReading,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PrRole {
    Judge,
    Doctor,
    Champion,
}

impl PrRole {
    /// The role's name, as the role runner spells it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Judge => "judge",
            Self::Doctor => "doctor",
            Self::Champion => "champion",
        }
    }

    /// The role spelled as [`Self::as_str`] spells it; `None` for a role
    /// without a PR queue.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Judge, Self::Doctor, Self::Champion]
            .into_iter()
            .find(|r| r.as_str() == name)
    }
}

pub fn prefer_human_prs(root: &Path) -> bool {
    preference(&crate::config_resolver::resolve_effective_config(root))
}

pub fn preference(config: &Value) -> bool {
    config
        .pointer("/planning/preferHumanPrs")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub fn has_label(row: &Value, label: &str) -> bool {
    row["labels"].as_array().is_some_and(|labels| {
        labels
            .iter()
            .any(|l| l.as_str().or_else(|| l["name"].as_str()) == Some(label))
    })
}

/// The row's priority level (#11103): `loom:very-important`, then
/// `loom:important`, else default.
pub fn priority_level(row: &Value) -> crate::priority_pick::Level {
    let labels: Vec<&str> = row["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l.as_str().or_else(|| l["name"].as_str()))
        .collect();
    crate::priority_pick::Level::of(&labels)
}

fn fallback(row: &Value) -> bool {
    row["labels"].as_array().is_some_and(|labels| {
        labels.iter().all(|l| {
            !l.as_str()
                .or_else(|| l["name"].as_str())
                .unwrap_or("")
                .starts_with("loom:")
        })
    })
}

/// An unlabeled PR a Loom Builder would have opened (#9389): no `loom:*`
/// label, head branch `feature/issue-<N>`, and the head branch lives in the
/// base repository. Such a PR lost its `loom:review-requested` label (or never
/// got one), so Judge discovers it whatever the labeled queue holds.
///
/// PR metadata is untrusted. Same-repo is the forge's own repository identity
/// (`head.repo` vs `base.repo`), never the branch name or `head.label`: a fork
/// can name its branch `feature/issue-7`. A missing identity (deleted fork,
/// reduced row) is not same-repo.
pub fn workflow_shaped(row: &Value) -> bool {
    let issue_branch = row["head"]["ref"]
        .as_str()
        .and_then(crate::worktree_ops::naming::issue_digits_from_branch)
        .is_some();
    let (head, base) = (&row["head"]["repo"], &row["base"]["repo"]);
    let same_repo = match (head["id"].as_u64(), base["id"].as_u64()) {
        (Some(h), Some(b)) => h == b,
        (None, None) => match (head["full_name"].as_str(), base["full_name"].as_str()) {
            (Some(h), Some(b)) => !h.is_empty() && h.eq_ignore_ascii_case(b),
            _ => false,
        },
        _ => false,
    };
    fallback(row) && issue_branch && same_repo
}

/// The fallback rows that join a busy labeled queue and open Judge's
/// role-runner gate: trusted interactive ones when preference is on, and
/// [`workflow_shaped`] ones always (a lost-PR safety net, not a preference).
fn joins_busy_queue(row: &Value, prefer: bool, trust: &TrustPolicy) -> bool {
    workflow_shaped(row)
        || (prefer && WorkOrigin::trusted_pr(row, trust) == WorkOrigin::Interactive)
}

/// Whether `park` is the one park Champion's queue keeps (#11861): the
/// blocked hold beside `loom:pr` is Champion's own merge-risk or critical-file
/// hold, which only Champion releases. The queue requires `loom:pr` for
/// Champion, so a blocked PR without approval never reaches it.
fn champion_reads_hold(role: PrRole, park: &str) -> bool {
    role == PrRole::Champion && crate::work_finder::BLOCKED_HOLD_NAMES.contains(&park)
}

/// The row field `fetch_queue` sets on a Champion-held PR on its round trip
/// (#11861), for the role reading the queue: out at Doctor
/// (`loom:changes-requested` + `loom:blocked`,
/// `crate::champion_hold::doctor_may_work`) or handed back to Judge
/// (`loom:review-requested` / `loom:reviewing` + `loom:blocked`,
/// `crate::champion_hold::judge_may_review`), each with a standing trusted
/// hold marker; Doctor's also with no park record in the PR body newer than
/// the hold (#17037).
pub const CHAMPION_HOLD_FIELD: &str = "championHold";

/// Whether Doctor's or Judge's queue keeps `park` on `row` (#11861): the
/// blocked hold on a PR `fetch_queue` verified as Champion's own hold on its
/// round trip. `loom:blocked` stays on; Doctor fixes and re-requests review,
/// Judge's approval makes it `loom:pr` + `loom:blocked` again.
fn round_trip_reads_hold(role: PrRole, row: &Value, park: &str) -> bool {
    matches!(role, PrRole::Doctor | PrRole::Judge)
        && row[CHAMPION_HOLD_FIELD] == true
        && crate::work_finder::BLOCKED_HOLD_NAMES.contains(&park)
}

/// A label set no verdict transition may leave behind (#15185): a terminal
/// verdict label beside `loom:review-requested` says two opposite things at
/// once — the PR is reviewed and awaiting review. Every verdict transition
/// removes `loom:review-requested` while adding its verdict label
/// ([`gate::transition`]'s script twin), so the pair is always the debris of
/// a half-applied one. Returns the contradicting verdict label.
fn contradictory_review_request(row: &Value) -> Option<&'static str> {
    if !has_label(row, "loom:review-requested") {
        return None;
    }
    ["loom:pr", "loom:changes-requested"]
        .into_iter()
        .find(|l| has_label(row, l))
}

/// The row's head branch is a merge-batch candidate branch. A row that names
/// no head branch is an ordinary PR.
fn batch_candidate(row: &Value) -> bool {
    row.pointer("/head/ref")
        .or_else(|| row.get("headRefName"))
        .and_then(Value::as_str)
        .is_some_and(crate::merge_pr::batch::is_candidate_branch)
}

/// Stable role baseline followed by one shared preference. Inputs are REST
/// pull objects, newest first, with `mergeable` resolved for Doctor conflicts.
/// Deliberately retain `loom:reviewing` for Judge's existing stale-claim probe;
/// an apparent claim is not evidence that its holder is alive.
pub fn ordered_queue(
    rows: Vec<Value>,
    role: PrRole,
    prefer: bool,
    trust: &TrustPolicy,
) -> Vec<Value> {
    let labeled_review = rows.iter().any(|r| has_label(r, "loom:review-requested"));
    let mut candidates: Vec<_> = rows
        .into_iter()
        .filter(|r| {
            r["state"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("open"))
                && r["draft"] != true
                && r["isDraft"] != true
                // The parks: `loom:blocked`, `loom:operator` (#11861: no role
                // acts on an item a human must decide, PR or issue) and
                // `loom:frozen` (#11743), plus the retired names. One
                // exception: Champion keeps a `loom:pr` + `loom:blocked` PR,
                // the shape of its own merge-risk or critical-file hold, which
                // it re-evaluates and releases (`crate::champion_hold`); and
                // Doctor and Judge keep a verified Champion hold on its round
                // trip (fixes, then re-review).
                && !crate::work_finder::PARK_LABELS.iter().any(|l| {
                    has_label(r, l)
                        && !champion_reads_hold(role, l)
                        && !round_trip_reads_hold(role, r, l)
                })
        })
        .collect();
    candidates.retain(|r| match role {
        PrRole::Judge => {
            if let Some(verdict_label) = contradictory_review_request(r) {
                // #15185: a half-applied verdict transition. Serving it
                // re-dispatches Judge onto an already-reviewed PR until
                // someone repairs the set, so the queue refuses it and says
                // why. Which label is the debris is decided by the newest
                // verdict marker's freshness for this head: a
                // current one means `loom:review-requested` was left behind;
                // a stale one (what verdict-staleness-guard.sh re-queues)
                // means the verdict label was.
                eprintln!(
                    "pr-queue: PR #{} carries {} together with loom:review-requested — a \
                     half-applied verdict transition (#15185); not serving it for review. The \
                     newest verdict marker decides the repair: current for this head — remove \
                     loom:review-requested; stale — remove {verdict_label}.",
                    r["number"].as_u64().unwrap_or_default(),
                    verdict_label
                );
                false
            } else {
                !has_label(r, "loom:treating")
                    && (has_label(r, "loom:review-requested")
                        || (fallback(r) && (!labeled_review || joins_busy_queue(r, prefer, trust))))
            }
        }
        PrRole::Doctor => {
            !has_label(r, "loom:treating")
                && (has_label(r, "loom:changes-requested")
                    || (has_label(r, "loom:pr")
                        && (r["mergeable"] == false || r["mergeable"] == "CONFLICTING")))
        }
        PrRole::Champion => has_label(r, "loom:pr"),
    });
    // A merge-batch candidate (#17954, ADR-0029 §8) is reviewed like any PR
    // and nothing else: it is withdrawn rather than repaired, and it never
    // lands through an ordinary merge.
    candidates.retain(|r| role == PrRole::Judge || !batch_candidate(r));
    // Match existing role tie-breaks: review/repair listing order; approved
    // conflicts before feedback; Champion oldest first. Sorting is stable.
    match role {
        PrRole::Doctor => candidates.sort_by_key(|r| has_label(r, "loom:changes-requested")),
        PrRole::Champion => {
            candidates.sort_by(|a, b| a["created_at"].as_str().cmp(&b["created_at"].as_str()))
        }
        PrRole::Judge => {}
    }
    candidates.sort_by_key(|r| {
        // Priority level, highest first (#11103): very important, then
        // important, then everything else.
        let level = std::cmp::Reverse(priority_level(r));
        let human = !(prefer && WorkOrigin::trusted_pr(r, trust) == WorkOrigin::Interactive);
        // Doctor historically applied priority inside each queue. Disabled
        // preference reproduces that ordering exactly.
        let baseline = if role == PrRole::Doctor && !prefer {
            has_label(r, "loom:changes-requested")
        } else {
            false
        };
        // #9389: a workflow-shaped fallback row admitted to a busy queue only
        // by its shape goes behind every labeled row, so it cannot delay
        // enrolled review work. Interactive fallback keeps its preference.
        let shape_only = role == PrRole::Judge && labeled_review && human && fallback(r);
        (baseline, shape_only, level, human)
    });
    for row in &mut candidates {
        let origin = WorkOrigin::trusted_pr(row, trust);
        let mode = if role == PrRole::Judge && fallback(row) {
            "fallback"
        } else {
            "workflow"
        };
        let level = priority_level(row);
        let reason = if level > crate::priority_pick::Level::Default {
            "priority"
        } else if prefer && origin == WorkOrigin::Interactive {
            "interactive"
        } else {
            "ordinary"
        };
        row["origin"] = json!(origin);
        row["mode"] = json!(mode);
        row["priorityReason"] = json!(reason);
        row["priorityLevel"] = json!(level.rank());
    }
    candidates
}
