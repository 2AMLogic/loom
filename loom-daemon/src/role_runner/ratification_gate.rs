//! The ratification gate as Loom reads it (#15870): what must be true, at a
//! PR's **current head**, for the PR to count as ratified — the same three
//! facts the central `2am/ratification` evaluator (2AMLogic/2am
//! `infra/cloudflare/github-write/src/ratification.js`) checks, evaluated
//! here so `loom-daemon ratification-lane status` can tell an operator
//! *before* they act what the gate will say, and why.
//!
//! The gate passes when, all at the same head:
//!
//! 1. the ee key's effective marker carries an approving verdict (`approve`);
//! 2. the market key's does (`competitive` / `adequate-for-catalog`);
//! 3. an **operator** other than the PR's author has a standing `APPROVED`
//!    GitHub review on that head.
//!
//! # Fail closed
//!
//! - A marker is whatever [`super::ratification_lane::resolve_status`] found
//!   in the PR's *trusted* comment history; the caller applied the trust
//!   policy, so a marker from an untrusted account is never seen here.
//! - A key with no marker, a legacy marker (it carries no verdict), or a
//!   non-approving verdict holds the gate.
//! - Operator approval is a **GitHub review**, never a comment: prose that
//!   says "approve" is not a review. Only `APPROVED` / `CHANGES_REQUESTED` /
//!   `DISMISSED` change an operator's standing review (`COMMENTED` and
//!   `PENDING` do not, as on GitHub); the newest of those in the forge's
//!   listing counts, and only while it is `APPROVED` *and* names the head. A
//!   push makes it stale: the gate holds again until re-approval.
//!
//! # The author/operator collision
//!
//! GitHub refuses an approving review on the reviewer's own pull request
//! (`HTTP 422: Can not approve your own pull request`). When the PR's author
//! is an operator ([`TrustPolicy::is_operator`]), that account can therefore
//! never supply fact 3 on this PR — and with a sole operator, nobody can.
//! The gate says so ([`GateReport::collision`]) instead of silently waiting
//! on an approval that cannot be recorded, and names the path: the same
//! commit, opened as a PR by a non-operator identity (the Builder lane),
//! with the keys and the operator review recorded there. This module adds no
//! approval authority: who is an operator is the trust policy's existing
//! rule.

use serde_json::Value;

use crate::comment_trust::{Author, TrustPolicy};
use crate::dep_recheck::extract::normalise_login;

use super::ratification_lane::{Key, LaneStatus};

/// The operator review the gate counts at a head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorApproval {
    /// The approving operator's login, as the forge spells it.
    pub login: String,
    /// The review's `id` and `html_url`, when the listing carried them.
    pub review_id: Option<u64>,
    pub url: Option<String>,
}

/// The PR's author is an operator, so that account's own approval can never
/// be recorded on this PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityCollision {
    /// The author's login, as the forge spells it (empty when the forge gave
    /// none).
    pub author: String,
}

/// What the gate is still waiting on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitingOn {
    /// The key has no marker at this head, or its effective marker's verdict
    /// is not an approving one — the verdict, when a marker carries one.
    Key { key: Key, verdict: Option<String> },
    /// No operator other than the PR's author has a standing `APPROVED`
    /// review on this head.
    OperatorApproval,
}

/// The gate's answer at one head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateVerdict {
    /// Both keys approve and an operator other than the author approved
    /// this head.
    Pass,
    /// What is missing, in gate order: ee, market, operator.
    Hold(Vec<WaitingOn>),
}

/// The whole evaluation, for the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateReport {
    /// The operator review counted at the head, when there is one.
    pub operator: Option<OperatorApproval>,
    /// Set whenever the PR's author is an operator.
    pub collision: Option<IdentityCollision>,
    pub verdict: GateVerdict,
}

/// Evaluate the gate for the head [`LaneStatus`] resolved.
///
/// `author` is the PR's author as the forge reported it and `reviews` the
/// PR's review listing (oldest first), both read from the forge — never from
/// a comment. `policy` decides who is an operator.
#[must_use]
pub fn evaluate_gate(
    status: &LaneStatus,
    author: &Author,
    reviews: &[Value],
    policy: &TrustPolicy,
) -> GateReport {
    let mut waiting = Vec::new();
    for key in [Key::Ee, Key::Market] {
        let verdict = status
            .key(key)
            .effective
            .as_ref()
            .and_then(|m| m.verdict.clone());
        if !verdict
            .as_deref()
            .is_some_and(|v| key.approving_tokens().contains(&v))
        {
            waiting.push(WaitingOn::Key { key, verdict });
        }
    }
    let operator = operator_approval(&status.head_sha, author, reviews, policy);
    if operator.is_none() {
        waiting.push(WaitingOn::OperatorApproval);
    }
    let verdict = if waiting.is_empty() {
        GateVerdict::Pass
    } else {
        GateVerdict::Hold(waiting)
    };
    let collision = policy.is_operator(author).then(|| IdentityCollision {
        author: author.login.clone().unwrap_or_default(),
    });
    GateReport {
        operator,
        collision,
        verdict,
    }
}

/// The operator approval that counts at `head`. For every operator other
/// than `author`, their newest `APPROVED` / `CHANGES_REQUESTED` / `DISMISSED`
/// review in the forge's listing is their standing review; it counts while
/// it is `APPROVED` and names `head`. The author's own review never counts,
/// whoever they are: GitHub refuses it, and it is no independent approval.
/// Of several, the newest standing approval is the one named.
fn operator_approval(
    head: &str,
    author: &Author,
    reviews: &[Value],
    policy: &TrustPolicy,
) -> Option<OperatorApproval> {
    let author_login = author.login.as_deref().map(normalise_login);
    let mut standing: std::collections::BTreeMap<String, (usize, &Value)> = Default::default();
    for (i, r) in reviews.iter().enumerate() {
        if !matches!(
            r.get("state").and_then(Value::as_str),
            Some("APPROVED" | "CHANGES_REQUESTED" | "DISMISSED")
        ) || !policy.is_operator_json(r)
        {
            continue;
        }
        let who = Author::from_json(r);
        let Some(login) = who
            .login
            .as_deref()
            .map(normalise_login)
            .filter(|l| !l.is_empty())
        else {
            continue;
        };
        standing.insert(login, (i, r));
    }
    standing
        .into_iter()
        .filter(|(login, _)| author_login.as_deref() != Some(login.as_str()))
        .filter_map(|(_, (i, r))| {
            let approved = r.get("state").and_then(Value::as_str) == Some("APPROVED")
                && r.get("commit_id")
                    .and_then(Value::as_str)
                    .is_some_and(|c| c.eq_ignore_ascii_case(head));
            approved.then(|| {
                (
                    i,
                    OperatorApproval {
                        login: r
                            .pointer("/user/login")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        review_id: r.get("id").and_then(Value::as_u64),
                        url: r
                            .get("html_url")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    },
                )
            })
        })
        .max_by_key(|(i, _)| *i)
        .map(|(_, approval)| approval)
}
