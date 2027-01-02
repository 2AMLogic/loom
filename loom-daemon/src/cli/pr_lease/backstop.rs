//! The PR-lease half of the Judge no-verdict backstop (#11855): `release`
//! records a Judge pass that ended without a verdict. `claim` enforces
//! the hold, and `check` reports it. The rules live in
//! [`crate::judge_backstop`]. `backstop-clear` (#15096) is the operator's
//! release for those holds: it rewrites the records themselves.
//!
//! The same records feed the per-head bound (#15967): a Doctor's release
//! records a pass that did not push, at its lease's head, too
//! ([`release_fields`]), and the release that brings a head's count to the
//! limit applies the operator hold (`Ctx::no_change_hold`).

use std::path::PathBuf;

use crate::comment_trust::records::AUTHOR_JQ;
use crate::comment_trust::TrustPolicy;
use crate::forge_call_stats::ops;
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget};
use crate::judge_backstop::{self as backstop, CiRead, CiState};
use crate::step_role::StepRole;
use crate::verdict_gate::independent::{second_review_debt, Reviewer, SecondReviewDebt};
use chrono::{DateTime, Utc};

use super::{Ctx, Gh, Role, RoleLeaseRow};

/// `claim` or `check`: a Judge held by the backstop. Like 4 and 5, the prompt's
/// `[[ $? =~ ^[02]$ ]]` reads it as "stand down; next PR".
pub(crate) const EXIT_BACKSTOP: i32 = 6;

/// `backstop-clear`: a read, the write target or a record rewrite failed.
/// Deliberately not one of the lease-state codes (0/3/4/5/6/8) a caller may
/// branch on: this verb has no lease state, only done-or-failed.
pub(crate) const EXIT_CLEAR_FAILED: i32 = 1;

impl Gh {
    /// `(open, head sha, labels)` for `pr`; `None` when unreadable.
    pub(crate) fn pr_head(&self, pr: u64) -> Option<(bool, String, Vec<String>)> {
        let out = self
            .inv("pr_lease.pr_head", AccessIntent::Read, ops::PR_VIEW_STATE)
            .args([
                "api",
                &format!("repos/{{owner}}/{{repo}}/pulls/{pr}"),
                "--jq",
                "{state: .state, head: .head.sha, labels: [.labels[].name]}",
            ])
            .run();
        let v: serde_json::Value = serde_json::from_slice(&out.ok_output()?.stdout).ok()?;
        let open = v.get("state")?.as_str()? == "open";
        let head = v.get("head")?.as_str()?.to_string();
        let labels = v
            .get("labels")?
            .as_array()?
            .iter()
            .filter_map(|l| l.as_str().map(str::to_string))
            .collect();
        Some((open, head, labels))
    }

    /// The complete thread's expected comment count. Like verdict proof,
    /// fall back to the issue object when the pull count is unavailable.
    fn pr_comments(&self, pr: u64) -> Option<usize> {
        let read_count = |resource, op| {
            let out = self
                .inv("pr_lease.pr_comments", AccessIntent::Read, op)
                .args([
                    "api",
                    &format!("repos/{{owner}}/{{repo}}/{resource}/{pr}"),
                    "--jq",
                    ".comments",
                ])
                .run();
            let count = String::from_utf8_lossy(&out.ok_output()?.stdout);
            count.trim().parse().ok()
        };
        read_count("pulls", ops::PR_VIEW_STATE)
            .or_else(|| read_count("issues", ops::ISSUE_VIEW_STATE))
    }

    /// `pr`'s comment thread for the two-runtime proof (#17488): how many
    /// rows the whole listing holds and its trusted rows in the REST shape
    /// `verdict_gate::independent` reads (`id`, `body`, author). `None` when
    /// unreadable, or when a row repeats or names no id (overlapping pages).
    fn proof_comments(
        &self,
        pr: u64,
        policy: &TrustPolicy,
    ) -> Option<(usize, Vec<serde_json::Value>)> {
        let jq = format!(r#".[] | {{id: .id, body: .body, {AUTHOR_JQ}}}"#);
        let slug = self.read_slug();
        let target = slug
            .as_deref()
            .and_then(|s| GhTarget::repo(s).ok())
            .unwrap_or(GhTarget::None);
        let repo_path = slug.unwrap_or_else(|| "{owner}/{repo}".to_string());
        let out = self
            .inv_at("pr_lease.proof_comments", AccessIntent::Read, ops::COMMENT_LIST, target)
            .args([
                "api",
                &format!("repos/{repo_path}/issues/{pr}/comments"),
                "--paginate",
                "--jq",
                &jq,
            ])
            .run();
        let out = out.ok_output()?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut rows = Vec::new();
        let mut ids = std::collections::BTreeSet::new();
        for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
            let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
            if !v["body"].is_string()
                || !ids.insert(v.get("id").and_then(serde_json::Value::as_u64)?)
            {
                return None;
            }
            rows.push(v);
        }
        Some((rows.len(), policy.filter(rows)))
    }

    /// The complete, trusted thread. An unknown count, an overlapping page or
    /// a listing that disagrees with the count cannot establish missing evidence.
    pub(super) fn complete_proof_comments(
        &self,
        pr: u64,
        policy: &TrustPolicy,
    ) -> Result<Vec<serde_json::Value>, String> {
        let count = self
            .pr_comments(pr)
            .ok_or("the PR's comment count could not be read")?;
        let (rows, trusted) = self
            .proof_comments(pr, policy)
            .ok_or("the PR's trusted comments could not be read")?;
        if rows != count {
            return Err(format!("the comment listing holds {rows} rows of the PR's {count}"));
        }
        Ok(trusted)
    }

    /// The verdict writer confirms an approval by editing its comment. A
    /// complete listing can still contain the old body for that same id.
    fn read_proof_comment(&self, id: u64, policy: &TrustPolicy) -> Option<serde_json::Value> {
        let repo = self.read_slug()?;
        let target = GhTarget::repo(&repo).ok()?;
        let out = self
            .inv_at("pr_lease.proof_comment", AccessIntent::Read, ops::COMMENT_LIST, target)
            .args(["api", &format!("repos/{repo}/issues/comments/{id}")])
            .run();
        let row: serde_json::Value = serde_json::from_slice(&out.ok_output()?.stdout).ok()?;
        (row["id"].as_u64() == Some(id) && row["body"].is_string() && policy.trusts_json(&row))
            .then_some(row)
    }

    pub(crate) fn second_review_debt(
        &self,
        pr: u64,
        policy: &TrustPolicy,
        head: &str,
        reviewer: &Reviewer<'_>,
    ) -> SecondReviewDebt {
        use crate::verdict_gate::independent::pending_approval_by;

        let mut trusted = match self.complete_proof_comments(pr, policy) {
            Ok(rows) => rows,
            Err(why) => return SecondReviewDebt::Unread(why),
        };
        let mut uncertain = None;
        for row in &mut trusted {
            let Some(id) = row["id"]
                .as_u64()
                .filter(|_| pending_approval_by(row, head, reviewer))
            else {
                continue;
            };
            match self.read_proof_comment(id, policy) {
                Some(current) if !pending_approval_by(&current, head, reviewer) => *row = current,
                _ => uncertain = Some(id),
            }
        }
        let debt = second_review_debt(Some(&trusted), head, reviewer);
        match (debt, uncertain) {
            (SecondReviewDebt::Wanted, Some(id)) => SecondReviewDebt::Unread(format!(
                "could not verify confirmation of approval comment {id}"
            )),
            (debt, _) => debt,
        }
    }

    /// `sha`'s CI as the backstop sees it ([`backstop::ci_state`]).
    pub(crate) fn ci_state(&self, sha: &str) -> CiState {
        self.ci_state_required(sha, &[])
    }

    /// `sha`'s CI as a release of PR `pr` grades it for the no-verdict
    /// exemption: [`Self::ci_state`], except that a pass which stood down for
    /// pending CI (`skipped`) on CI that reads settled also has the base
    /// branch's required contexts read (#16721). One that never registered
    /// is what the pass's `wait-checks` snapshot waited on, and past the 6 h
    /// cap it is stuck, not settling: [`CiState::Stuck`] exempts nothing, so
    /// such a PR is cooled like any other no-verdict pass instead of being
    /// redrawn every tick (sky130-ble-baseband PR #301: 46 Judge steps in a
    /// day). Every other release reads what it read before; a failed read
    /// keeps the first answer.
    pub(crate) fn release_ci_state(&self, pr: u64, sha: &str, skipped: bool) -> CiState {
        let state = self.ci_state(sha);
        if !skipped || state != CiState::Settled {
            return state;
        }
        let required = self.required_contexts(pr).unwrap_or_default();
        if required.is_empty() {
            return state;
        }
        self.ci_state_required(sha, &required)
    }

    /// The status-check contexts the rulesets in force on PR `pr`'s base
    /// branch require; `None` when either read fails.
    fn required_contexts(&self, pr: u64) -> Option<Vec<String>> {
        let out = self
            .inv("pr_lease.pr_base", AccessIntent::Read, ops::PR_VIEW_STATE)
            .args([
                "api",
                &format!("repos/{{owner}}/{{repo}}/pulls/{pr}"),
                "--jq",
                "{base: .base.ref}",
            ])
            .run();
        let v: serde_json::Value = serde_json::from_slice(&out.ok_output()?.stdout).ok()?;
        let base = v
            .get("base")?
            .as_str()
            .filter(|b| !b.is_empty())?
            .to_string();
        let out = self
            .inv(
                "pr_lease.required_contexts",
                AccessIntent::Read,
                ops::PROTECTION_READ_EFFECTIVE_RULES,
            )
            .args([
                "api",
                &format!("repos/{{owner}}/{{repo}}/rules/branches/{base}"),
            ])
            .run();
        let body = String::from_utf8_lossy(&out.ok_output()?.stdout).into_owned();
        crate::merge_pr::stale_checks::fetch::ruleset_contexts(&body).ok()
    }

    fn ci_state_required(&self, sha: &str, required: &[String]) -> CiState {
        backstop::ci_state_required(sha, Utc::now(), required, |kind, path| {
            self.read_ci(kind, path)
        })
    }

    /// One page of a head's CI (`path` relative to `repos/{o}/{r}/`): a
    /// check-run page or the legacy commit status, as [`Self::ci_state`]
    /// reads it; `None` when unreadable.
    pub(crate) fn read_ci(&self, kind: CiRead, path: &str) -> Option<serde_json::Value> {
        let (name, op) = match kind {
            CiRead::CheckRuns => ("pr_lease.checks_pending", ops::CI_CHECK_RUNS_FOR_SHA),
            CiRead::CommitStatus => ("pr_lease.commit_status", ops::CI_COMMIT_STATUS),
        };
        let out = self
            .inv(name, AccessIntent::Read, op)
            .args(["api", &format!("repos/{{owner}}/{{repo}}/{path}")])
            .run();
        serde_json::from_slice(&out.ok_output()?.stdout).ok()
    }

    /// `sha`'s CI fingerprint as the per-head bound records it
    /// ([`backstop::head_ci`], #15967); `None` when unreadable. The repo is
    /// named explicitly, so the read answers from any working directory.
    pub(crate) fn head_ci(&self, sha: &str) -> Option<backstop::HeadCi> {
        let base = self
            .read_slug()
            .map_or_else(|| "repos/{owner}/{repo}".to_string(), |s| format!("repos/{s}"));
        backstop::head_ci(sha, |kind, path| {
            let (name, op) = match kind {
                CiRead::CheckRuns => ("pr_lease.checks_pending", ops::CI_CHECK_RUNS_FOR_SHA),
                CiRead::CommitStatus => ("pr_lease.commit_status", ops::CI_COMMIT_STATUS),
            };
            let out = self
                .inv(name, AccessIntent::Read, op)
                .args(["api", &format!("{base}/{path}")])
                .run();
            serde_json::from_slice(&out.ok_output()?.stdout).ok()
        })
    }

    /// Add `label` to `pr` (a PR's labels are issue labels); whether it held.
    pub(crate) fn add_label(&self, pr: u64, label: &str) -> bool {
        let Ok(nwo) = self.write_repo.as_ref() else {
            return false;
        };
        self.inv("pr_lease.add_label", AccessIntent::Write, ops::ISSUE_EDIT_LABELS)
            .args([
                "api",
                "-X",
                "POST",
                &format!("repos/{nwo}/issues/{pr}/labels"),
                "-f",
                &format!("labels[]={label}"),
                "--silent",
            ])
            .run()
            .into_result()
            .is_ok_and(|o| o.status.success())
    }

    /// Remove `label` from `pr`; whether it is now off. The name goes in the
    /// URL path (percent-encoded): `DELETE …/issues/{pr}/labels` with no name
    /// removes **every** label. A 404 means the label was already absent, the
    /// desired end state.
    pub(crate) fn remove_label(&self, pr: u64, label: &str) -> bool {
        let Ok(nwo) = self.write_repo.as_ref() else {
            return false;
        };
        let path =
            format!("repos/{nwo}/issues/{pr}/labels/{}", super::super::labels_migrate::enc(label));
        match self
            .inv("pr_lease.remove_label", AccessIntent::Write, ops::ISSUE_EDIT_LABELS)
            .args(["api", "-X", "DELETE", &path, "--silent"])
            .run()
            .into_result()
        {
            Ok(o) if o.status.success() => true,
            Ok(o) => String::from_utf8_lossy(&o.stderr).contains("404"),
            Err(_) => false,
        }
    }

    /// The open PRs carrying `label`, by number, newest first: one paged
    /// `pulls?state=open` read (the REST listing has no label filter, so the
    /// `--jq` filters client-side, the `pr_planning` shape). `Err` names why
    /// a failed read failed, so the operator's stand-down is diagnosable.
    pub(crate) fn open_prs_with_label(&self, label: &str) -> Result<Vec<u64>, String> {
        let jq = format!(r#".[] | select(any(.labels[].name; . == "{label}")) | .number"#);
        let slug = self.read_slug();
        let target = slug
            .as_deref()
            .and_then(|s| GhTarget::repo(s).ok())
            .unwrap_or(GhTarget::None);
        let repo_path = slug.unwrap_or_else(|| "{owner}/{repo}".to_string());
        // Built through the gh facade (`Gh::inv_at` -> `GhInvocation`), so the
        // `--paginate` read is counted and page-walkable; the explicit type
        // also lets the per-file paginate-site lint see the facade.
        let read: GhInvocation =
            self.inv_at("pr_lease.prs_labelled", AccessIntent::Read, ops::PR_LIST_OPEN, target);
        let out = read
            .args([
                "api",
                &format!(
                    "repos/{repo_path}/pulls?state=open&sort=created&direction=desc&per_page=100"
                ),
                "--paginate",
                "--jq",
                &jq,
            ])
            .run();
        let out = match out.into_result() {
            Ok(o) if o.status.success() => o,
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                let line = err
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("");
                return Err(super::bounded_reason(line));
            }
            Err(u) => return Err(super::bounded_reason(&u.to_string())),
        };
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect())
    }
}

/// The fields a Judge or Doctor release appends to its marker: the no-change
/// record when the pass left the PR where its lease found it, else nothing
/// (a verdict landed, the PR closed, or its state could not be read). A Judge
/// leaves it waiting for review with no verdict; a Doctor leaves it open and
/// unparked at the head its lease recorded at claim (`claimed_head`, #15967)
/// — the head is what proves no fix was pushed, since a Doctor with nothing
/// to repair may hand the PR straight back to review. A pass that deferred because
/// the head's checks are still running (`ci_exempts`, asked only once a
/// record is otherwise due; [`CiState::exempts`]) is not a blocked pass: CI
/// settling changes neither the head nor the labels, so a record would hold
/// the PR from Judge long after CI went green. `refused` is the
/// gate-refusal token of the release's skip reason, if any.
///
/// A Judge on a held approval (`loom:pr` + `loom:blocked`, #17488) is the
/// protected second review, whose pass leaves the same labels whether it
/// approved or not: `second` is asked what the pass still owed at its
/// claim-time head, and only a confirmed miss is recorded. An older lease
/// without a head cannot prove a second-review miss.
pub(crate) fn release_fields(
    role: Role,
    state: Option<(bool, String, Vec<String>)>,
    refused: Option<&str>,
    ci_exempts: impl FnOnce(&str) -> bool,
    claimed_head: Option<&str>,
    second: impl FnOnce(&str) -> SecondReviewDebt,
) -> String {
    let Some((open, head, labels)) = state else {
        return String::new();
    };
    let at_claimed_head = claimed_head.is_some_and(|claimed| claimed.eq_ignore_ascii_case(&head));
    if role == Role::Judge && claimed_head.is_some() && !at_claimed_head {
        return String::new();
    }
    if role == Role::Judge && backstop::ended_without_verdict(open, &labels) {
        // A pass a gate refused (#13135) is recorded as such whatever CI is
        // doing: it reached a verdict, so CI settling is not why it ended.
        return match refused {
            Some(token) => backstop::refused_fields(&head, &labels, token),
            None if ci_exempts(&head) => String::new(),
            None => backstop::released_fields(&head, &labels),
        };
    }
    // #17488: the independent second review of a protected hold.
    if role == Role::Judge && backstop::second_review_pending(open, &labels) {
        if !at_claimed_head || second(&head) != SecondReviewDebt::Wanted {
            return String::new();
        }
        return match refused {
            Some(token) => backstop::second_review_refused_fields(&head, &labels, token),
            None if ci_exempts(&head) => String::new(),
            None => backstop::second_review_fields(&head, &labels),
        };
    }
    // #15967: a Doctor that neither pushed nor handed the PR back.
    if role == Role::Doctor
        && at_claimed_head
        && backstop::doctor_ended_without_change(open, &labels)
    {
        return backstop::doctor_released_fields(&head, &labels);
    }
    String::new()
}

/// The fields the reap of a terminated Judge or Doctor appends (#11931): the
/// no-change record, `reaped=<reason>` added, when the PR is where the lease
/// found it; else nothing. Unlike [`release_fields`] there is no CI
/// exemption: a pass the role runner killed at its timeout ceiling spent the
/// whole ceiling, and is exactly the re-run the backstop exists to bound.
/// A pass that never reached a review (`seat_busy`, a rejected launch, an
/// exhausted provider, a sandbox that refused every tool call (#16163), a
/// Judge whose gate failed before its claim (#17488);
/// [`crate::pr_lease_reap::reason_never_reviewed`]) is
/// not recorded (#14951): a runtime fault is not a no-change review.
pub(crate) fn reaped_release_fields(
    role: Role,
    state: Option<(bool, String, Vec<String>)>,
    reason: &str,
    claimed_head: Option<&str>,
    second: impl FnOnce(&str) -> SecondReviewDebt,
) -> String {
    let Some((open, head, labels)) = state else {
        return String::new();
    };
    let held = role == Role::Judge && backstop::second_review_pending(open, &labels);
    if crate::pr_lease_reap::reason_never_reviewed(reason) {
        // #17488: on a held approval the reason is still said, so the PR
        // shows a dispatch that never reached the review; no record counts it.
        return if held {
            backstop::unattempted_fields(reason)
        } else {
            String::new()
        };
    }
    let at_claimed_head = claimed_head.is_some_and(|claimed| claimed.eq_ignore_ascii_case(&head));
    if role == Role::Judge && claimed_head.is_some() && !at_claimed_head {
        return String::new();
    }
    if role == Role::Judge && backstop::ended_without_verdict(open, &labels) {
        return backstop::reaped_fields(&head, &labels, reason);
    }
    if held {
        return if at_claimed_head && second(&head) == SecondReviewDebt::Wanted {
            backstop::second_review_reaped_fields(&head, &labels, reason)
        } else {
            String::new()
        };
    }
    // #15967: a Doctor that neither pushed nor handed the PR back.
    if role == Role::Doctor
        && at_claimed_head
        && backstop::doctor_ended_without_change(open, &labels)
    {
        return backstop::doctor_reaped_fields(&head, &labels, reason);
    }
    String::new()
}

/// The typed outcome a Champion release records (#12616), as the pair its
/// marker's fields and the step's journal (#14639) both carry: the step's
/// `CHAMPION-STEP` outcome word (`none` when it wrote no line — a step that
/// died), and for a `requeued` / `skipped` outcome the gate it stopped at,
/// `reason=<token>` (#12715; `unspecified` when it named none). Anything but
/// `[A-Za-z0-9_-]` is dropped so the word cannot break the marker. `None`
/// when this release records no typed outcome: another role, a promotion
/// step, or a merge (the marker keeps only its identity).
///
/// A session passes the word it is ending with; the daemon's reap of a
/// Champion merge step's lease passes the word it read in that step's log
/// (#17033), or nothing for a step that wrote no line.
pub(crate) fn champion_outcome(
    role: Role,
    step: Option<StepRole>,
    outcome: Option<&str>,
    stop_reason: Option<&str>,
) -> Option<(String, Option<String>)> {
    if role != Role::Champion || step == Some(StepRole::ChampionPromote) {
        return None;
    }
    let token = |raw: Option<&str>, max: usize| -> String {
        raw.unwrap_or_default()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .take(max)
            .collect()
    };
    let word = token(outcome, 32);
    match word.as_str() {
        "merged" => None,
        "" => Some(("none".to_string(), None)),
        w @ ("requeued" | "skipped") => {
            let reason = token(stop_reason, 32);
            let reason = if reason.is_empty() {
                "unspecified"
            } else {
                &reason
            };
            Some((w.to_string(), Some(reason.to_string())))
        }
        w => Some((w.to_string(), None)),
    }
}

/// The marker fields of [`champion_outcome`]'s pair.
pub(crate) fn format_champion_outcome(word: &str, reason: Option<&str>) -> String {
    match (word, reason) {
        (w, Some(r)) => format!(" outcome={w} reason={r}"),
        ("none", None) => " outcome=none".to_string(),
        (w, None) => format!(" outcome={w}"),
    }
}

/// The bounded reap reason shared by the Champion marker and its visible prose.
pub(crate) fn champion_reap_reason(reason: &str) -> String {
    let token: String = reason
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(32)
        .collect();
    if token.is_empty() {
        "unknown".to_string()
    } else {
        token
    }
}

/// When the backstop's hold on this PR ends, from its trusted lease `rows`
/// and its live `(open, head, labels)`; `None` when not held. Pure.
#[cfg(test)]
pub(crate) fn hold(
    rows: &[RoleLeaseRow],
    state: Option<(bool, String, Vec<String>)>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    hold_with_reason(rows, state, now).map(|(until, _)| until)
}

/// [`hold`] plus the gate-refusal token behind it, when the hold is the
/// short cool-down of a gate-refused pass (#13135).
pub(crate) fn hold_with_reason(
    rows: &[RoleLeaseRow],
    state: Option<(bool, String, Vec<String>)>,
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, Option<String>)> {
    let (open, head, labels) = state?;
    if !open {
        return None;
    }
    backstop::hold_from_lease_rows(rows, &head, &labels, now)
}

/// The comment ids `backstop-clear` rewrites on a PR whose current head is
/// `head`: every trusted in-window no-change record at that head — a Judge's
/// plain, `reaped=` and `refused=` alike, and a Doctor's (#15967) — whatever
/// its label digest (a digest-mismatched record would hold the PR again if
/// its labels reverted). A record at another head, or out of window, is left
/// alone. Pure.
#[must_use]
pub(crate) fn clearable(rows: &[RoleLeaseRow], head: &str, now: DateTime<Utc>) -> Vec<u64> {
    let head = head.to_ascii_lowercase();
    let window = chrono::Duration::hours(backstop::WINDOW_HOURS);
    rows.iter()
        .filter(|r| backstop::parse(&r.body).is_some_and(|nv| nv.head == head))
        .filter(|r| now - r.updated_at < window)
        .map(|r| r.id)
        .collect()
}

/// Whether `lease pr check --role judge` would report this PR
/// `held-backstop`: an active no-verdict hold and no live Judge lease (a
/// live lease takes precedence over the hold). Pure.
pub(crate) fn held_backstop(
    rows: &[RoleLeaseRow],
    state: Option<(bool, String, Vec<String>)>,
    now: DateTime<Utc>,
    ttl: chrono::Duration,
) -> bool {
    hold_with_reason(rows, state, now).is_some()
        && super::live_leases(rows, Role::Judge, now, ttl).is_empty()
}

/// Which PRs one `backstop-clear` run covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClearTarget {
    /// `--pr N`: clear this PR's records whatever holds it.
    Pr(u64),
    /// `--all`: clear only PRs `check` would answer `held-backstop`.
    All,
}

/// One PR's share of `backstop-clear`: rewrite its in-window no-change
/// records at its current head ([`clear_record`]), and lift the per-head
/// bound's hold with them ([`release_cleared_hold`], #15967). `only_if_held`
/// (the `--all` shape) rewrites nothing unless the PR is [`held_backstop`],
/// the condition `lease pr check --role judge` reports. Only trusted rows
/// were read (`Gh::read_rows_retrying_why`), so an untrusted author's record
/// is never rewritten; `Err` names why nothing could be done.
fn clear_pr(
    gh: &Gh,
    policy: &TrustPolicy,
    pr: u64,
    only_if_held: bool,
    ttl: chrono::Duration,
) -> Result<usize, String> {
    let rows = gh.read_rows_retrying_why(pr, policy)?;
    let state = gh.pr_head(pr);
    let Some((open, head, labels)) = state.as_ref() else {
        return Err(format!("could not read PR #{pr}'s head; nothing rewritten"));
    };
    if !*open || (only_if_held && !held_backstop(&rows, state.clone(), Utc::now(), ttl)) {
        return Ok(0);
    }
    let mut cleared = 0;
    for id in clearable(&rows, head, Utc::now()) {
        let Some(row) = rows.iter().find(|r| r.id == id) else {
            continue;
        };
        let Some(body) = backstop::clear_record(&row.body) else {
            continue;
        };
        match gh.patch(id, &body) {
            Ok(()) => cleared += 1,
            // The comment is gone (404): it can no longer hold anything.
            Err(true) => {}
            Err(false) => return Err(format!("could not rewrite comment {id}")),
        }
    }
    release_cleared_hold(gh, pr, labels, &rows)?;
    super::no_verdict::clear(gh, pr, head)?;
    Ok(cleared)
}

/// Lift the daemon's standing hold even when its no-change records have
/// aged out of the cooldown window. The initial trusted listing includes
/// both record types. A failed write must remain visible to the operator.
fn release_cleared_hold(
    gh: &Gh,
    pr: u64,
    labels: &[String],
    rows: &[RoleLeaseRow],
) -> Result<(), String> {
    let Some((id, _)) = backstop::standing_hold(rows.iter().map(|r| (r.id, r.body.as_str())))
    else {
        return Ok(());
    };
    let body = rows
        .iter()
        .find(|r| r.id == id)
        .and_then(|r| backstop::release_hold(&r.body, backstop::released::CLEARED))
        .ok_or_else(|| format!("could not mark hold comment {id} released"))?;
    if labels.iter().any(|l| l == backstop::OPERATOR_LABEL)
        && !gh.remove_label(pr, backstop::OPERATOR_LABEL)
    {
        return Err(format!("could not remove {}", backstop::OPERATOR_LABEL));
    }
    match gh.patch(id, &body) {
        Ok(()) | Err(true) => Ok(()),
        Err(false) => Err(format!("could not mark hold comment {id} released")),
    }
}

/// `backstop-clear` over an already-resolved checkout (tests enter here;
/// [`backstop_clear`] resolves the checkout and builds `gh`). Prints one
/// `BACKSTOP_CLEAR pr=<n> cleared=<k>` line per PR (always for an explicit
/// `--pr`, only when something cleared under `--all`), and returns the exit
/// code: 0 done, [`EXIT_CLEAR_FAILED`] when any read or rewrite failed —
/// a later PR still runs, so one bad PR cannot hide the rest.
pub(crate) fn backstop_clear_on(
    gh: &Gh,
    policy: &TrustPolicy,
    target: ClearTarget,
    ttl: chrono::Duration,
) -> i32 {
    let prs = match target {
        ClearTarget::Pr(pr) => vec![pr],
        ClearTarget::All => {
            // The `held-backstop` condition only exists while the backstop
            // is on (`check` reports `free` with it off); nothing is held.
            if !backstop::enabled() {
                eprintln!(
                    "lease pr backstop-clear: the backstop is off ({}=0); nothing is held",
                    backstop::DISABLE_ENV
                );
                return super::EXIT_HELD;
            }
            match gh.open_prs_with_label(backstop::REVIEW_LABEL) {
                Ok(prs) => prs,
                Err(why) => {
                    eprintln!(
                        "lease pr backstop-clear: could not list open {} PRs: {why}",
                        backstop::REVIEW_LABEL
                    );
                    return EXIT_CLEAR_FAILED;
                }
            }
        }
    };
    let only_if_held = target == ClearTarget::All;
    let mut failed = false;
    let mut total = 0;
    for pr in prs {
        match clear_pr(gh, policy, pr, only_if_held, ttl) {
            Ok(cleared) => {
                if cleared > 0 || matches!(target, ClearTarget::Pr(_)) {
                    println!("BACKSTOP_CLEAR pr={pr} cleared={cleared}");
                }
                total += cleared;
            }
            Err(why) => {
                eprintln!("lease pr backstop-clear: PR #{pr}: {why}");
                failed = true;
            }
        }
    }
    if target == ClearTarget::All {
        eprintln!("lease pr backstop-clear: cleared {total} no-verdict record(s) in total");
    }
    if failed {
        EXIT_CLEAR_FAILED
    } else {
        super::EXIT_HELD
    }
}

/// The CLI verb's entry: resolve the checkout, vet the write target, and run
/// [`backstop_clear_on`]. `loom-tools` refuses this verb
/// (`PrLeaseAction::run_tools`): it is an operator write verb of
/// `loom-daemon`.
pub(crate) fn backstop_clear(args: &super::BackstopClearArgs) -> i32 {
    let root = match crate::repo_root::resolve_repo_root(&args.workspace.to_string_lossy()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("lease pr backstop-clear: not inside a Loom checkout ({e})");
            return EXIT_CLEAR_FAILED;
        }
    };
    use crate::forge_cmd::{detect_forge, ForgeType};
    if detect_forge(Some(&root)) == ForgeType::Gitea {
        eprintln!(
            "lease pr backstop-clear: PR leases are GitHub-only; on Gitea there is nothing to clear"
        );
        return super::EXIT_HELD;
    }
    let gh = Gh {
        bin: PathBuf::from(std::env::var("LOOM_GH_BIN").unwrap_or_else(|_| "gh".into())),
        root: root.clone(),
        write_repo: super::write_target(&root),
    };
    if let Err(why) = &gh.write_repo {
        eprintln!("lease pr backstop-clear: refusing to write here (#9548): {why}");
        return EXIT_CLEAR_FAILED;
    }
    let policy = TrustPolicy::for_root(&root);
    let ttl_minutes = crate::claim_reconciliation::resolve_lease_ttl_minutes();
    let target = match (args.pr, args.all) {
        (Some(pr), _) => ClearTarget::Pr(pr),
        (None, true) => ClearTarget::All,
        (None, false) => {
            eprintln!("lease pr backstop-clear: pass --pr N or --all");
            return EXIT_CLEAR_FAILED;
        }
    };
    backstop_clear_on(&gh, &policy, target, chrono::Duration::seconds((ttl_minutes * 60.0) as i64))
}

impl Ctx {
    /// Active hold for an enabled Judge. Callers consult this when the role's lease is free.
    pub(super) fn backstop_hold(
        &self,
        rows: &[RoleLeaseRow],
    ) -> Option<(DateTime<Utc>, Option<String>)> {
        if self.me.role != Role::Judge || !backstop::enabled() {
            return None;
        }
        hold_with_reason(rows, self.gh.pr_head(self.pr()), (self.now)())
    }

    /// `claim`'s backstop check: `Some(exit)` when this Judge must stand down.
    pub(crate) fn backstop_refusal(
        &self,
        rows: &[RoleLeaseRow],
        state: Option<(bool, String, Vec<String>)>,
    ) -> Option<i32> {
        if self.me.role != Role::Judge || !backstop::enabled() {
            return None;
        }
        let (until, refused) = hold_with_reason(rows, state, (self.now)())?;
        let why = match refused {
            Some(token) => format!(
                "the last pass was refused by a gate (`{token}`), not a looping pass (#13135)"
            ),
            None => "Judge passes at this head and label set already ended without a verdict \
                     (#11855)"
                .to_string(),
        };
        self.say(&format!(
            "BACKSTOP: {why}; held until {} — stand down, next PR (a push or a change to the \
             PR's `loom:*` label set releases it — removing and re-adding the same label does \
             not; {}=0 disables)",
            until.to_rfc3339(),
            backstop::DISABLE_ENV
        ));
        Some(EXIT_BACKSTOP)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// [`backstop::ci_state`] with `Gh::ci_state`'s op names and full paths.
    fn ci_state(
        sha: &str,
        now: DateTime<Utc>,
        mut get: impl FnMut(&str, &str) -> Option<serde_json::Value>,
    ) -> CiState {
        backstop::ci_state(sha, now, |kind, path| {
            let op = match kind {
                CiRead::CheckRuns => "pr_lease.checks_pending",
                CiRead::CommitStatus => "pr_lease.commit_status",
            };
            get(op, &format!("repos/{{owner}}/{{repo}}/{path}"))
        })
    }

    fn ci_pending(
        sha: &str,
        now: DateTime<Utc>,
        get: impl FnMut(&str, &str) -> Option<serde_json::Value>,
    ) -> bool {
        ci_state(sha, now, get) == CiState::Young
    }

    const HEAD: &str = "3333333333333333333333333333333333333333";
    const OTHER: &str = "4444444444444444444444444444444444444444";

    fn state(labels: &[&str]) -> Option<(bool, String, Vec<String>)> {
        Some((true, HEAD.into(), labels.iter().map(|l| (*l).to_string()).collect()))
    }

    /// An ordinary review never asks what the protected second review is
    /// owed: the two label shapes exclude each other.
    fn unasked(_: &str) -> SecondReviewDebt {
        panic!("the protected second review was asked of an ordinary review")
    }

    fn row(id: u64, at: DateTime<Utc>, fields: &str) -> RoleLeaseRow {
        RoleLeaseRow {
            id,
            updated_at: at,
            body: format!("<!-- loom:pr-lease-released role=judge host=h sweep=s{id}{fields} -->"),
        }
    }

    #[test]
    fn a_seat_busy_exit_does_not_stamp_a_judge_no_verdict() {
        let waiting = ["loom:review-requested", "loom:reviewing"];
        assert_eq!(
            reaped_release_fields(Role::Judge, state(&waiting), "seat_busy", None, unasked),
            ""
        );
        assert!(reaped_release_fields(Role::Judge, state(&waiting), "exited", None, unasked)
            .contains("verdict=none"));
    }

    #[test]
    fn a_pass_that_never_reached_a_review_does_not_stamp_a_judge_no_verdict() {
        use crate::pr_lease_reap::{
            REASON_LAUNCH_REJECTED, REASON_PROVIDER_EXHAUSTED, REASON_RATE_LIMITED,
            REASON_SANDBOX_UNAVAILABLE,
        };
        let waiting = ["loom:review-requested", "loom:reviewing"];
        for reason in [
            REASON_LAUNCH_REJECTED,
            REASON_PROVIDER_EXHAUSTED,
            REASON_RATE_LIMITED,
            REASON_SANDBOX_UNAVAILABLE,
        ] {
            assert_eq!(
                reaped_release_fields(Role::Judge, state(&waiting), reason, None, unasked),
                "",
                "{reason}"
            );
        }
        // A Judge that ran and ended without a verdict still counts toward the hold.
        for reason in ["exited", "timeout"] {
            let fields = reaped_release_fields(Role::Judge, state(&waiting), reason, None, unasked);
            assert_eq!(
                fields,
                format!(" head={HEAD} verdict=none labels=review-requested reaped={reason}")
            );
        }
    }

    #[test]
    fn only_a_judge_release_without_a_verdict_is_stamped() {
        let waiting = ["loom:review-requested", "loom:reviewing"];
        let stamped = release_fields(Role::Judge, state(&waiting), None, |_| false, None, unasked);
        assert_eq!(stamped, format!(" head={HEAD} verdict=none labels=review-requested"));
        assert_eq!(
            release_fields(Role::Doctor, state(&waiting), None, |_| false, None, unasked),
            ""
        );
        assert_eq!(
            release_fields(Role::Judge, state(&["loom:pr"]), None, |_| false, None, unasked),
            ""
        );
        assert_eq!(release_fields(Role::Judge, None, None, |_| false, None, unasked), "");
    }

    #[test]
    fn a_pass_deferred_on_pending_checks_is_not_stamped() {
        let waiting = ["loom:review-requested", "loom:reviewing"];
        let mut asked = None;
        let fields = release_fields(
            Role::Judge,
            state(&waiting),
            None,
            |head| {
                asked = Some(head.to_string());
                true
            },
            None,
            unasked,
        );
        assert_eq!(fields, "");
        assert_eq!(asked.as_deref(), Some(HEAD));
        // Never asked when no record would be written anyway.
        let fields = release_fields(
            Role::Judge,
            state(&["loom:pr"]),
            None,
            |_| panic!("asked"),
            None,
            unasked,
        );
        assert_eq!(fields, "");
    }

    /// #15967: a Doctor's release records a no-change pass only for an open,
    /// unparked PR left at the head its lease found; CI is never consulted
    /// for a Doctor.
    #[test]
    fn a_doctor_release_is_stamped_only_without_a_push_or_a_park() {
        let unmoved = ["loom:changes-requested", "loom:treating"];
        let fields = release_fields(
            Role::Doctor,
            state(&unmoved),
            None,
            |_| panic!("asked"),
            Some(HEAD),
            unasked,
        );
        assert_eq!(fields, format!(" head={HEAD} verdict=none labels=changes-requested"));
        // Case never matters for the lease's head; a hand-back to review at
        // the same head is a pass that changed nothing too.
        assert!(release_fields(
            Role::Doctor,
            state(&unmoved),
            None,
            |_| panic!("asked"),
            Some(&HEAD.to_ascii_uppercase()),
            unasked
        )
        .contains("verdict=none"));
        assert!(release_fields(
            Role::Doctor,
            state(&["loom:review-requested"]),
            None,
            |_| panic!("asked"),
            Some(HEAD),
            unasked
        )
        .contains("labels=review-requested"));
        for (labels, claimed) in [
            (unmoved.as_slice(), Some(OTHER)),
            (unmoved.as_slice(), None),
            (&["loom:changes-requested", "loom:blocked"][..], Some(HEAD)),
        ] {
            assert_eq!(
                release_fields(
                    Role::Doctor,
                    state(labels),
                    None,
                    |_| panic!("asked"),
                    claimed,
                    unasked
                ),
                "",
                "{labels:?} claimed={claimed:?}"
            );
        }
        let closed =
            Some((false, HEAD.to_string(), unmoved.iter().map(|l| (*l).to_string()).collect()));
        assert_eq!(
            release_fields(Role::Doctor, closed, None, |_| panic!("asked"), Some(HEAD), unasked),
            ""
        );
        // A Doctor's reap of a pass that ran is a no-change record too.
        assert_eq!(
            reaped_release_fields(Role::Doctor, state(&unmoved), "timeout", Some(HEAD), unasked),
            format!(" head={HEAD} verdict=none labels=changes-requested reaped=timeout")
        );
        assert_eq!(
            reaped_release_fields(Role::Doctor, state(&unmoved), "timeout", None, unasked),
            ""
        );
        assert_eq!(
            reaped_release_fields(Role::Doctor, state(&unmoved), "seat_busy", Some(HEAD), unasked),
            ""
        );
    }

    const HELD: [&str; 2] = ["loom:blocked", "loom:pr"];

    /// #17488: a Judge on a held approval — the protected second review —
    /// records a pass only when the trusted comments say the review is still
    /// owed at the PR's head: neither the first runtime's approval nor a
    /// failed read is a miss, and the first review of a held PR is ordinary.
    #[test]
    fn a_second_review_is_recorded_only_when_the_proof_says_it_is_owed() {
        let owed = |head: &str| {
            assert_eq!(head, HEAD);
            SecondReviewDebt::Wanted
        };
        let settled: fn(&str) -> SecondReviewDebt = |_| SecondReviewDebt::Settled;
        let unread: fn(&str) -> SecondReviewDebt =
            |_| SecondReviewDebt::Unread("listing incomplete".into());
        let fields = release_fields(Role::Judge, state(&HELD), None, |_| false, Some(HEAD), owed);
        assert_eq!(fields, format!(" head={HEAD} verdict=none labels=blocked,pr review=second"));
        // The claim label is no part of the digest.
        assert_eq!(
            release_fields(
                Role::Judge,
                state(&["loom:pr", "loom:reviewing", "loom:blocked"]),
                None,
                |_| false,
                Some(HEAD),
                owed
            ),
            fields
        );
        // Settled or unread: nothing, and CI is never consulted.
        for answer in [settled, unread] {
            assert_eq!(
                release_fields(
                    Role::Judge,
                    state(&HELD),
                    None,
                    |_| panic!("CI asked"),
                    Some(HEAD),
                    answer
                ),
                ""
            );
            assert_eq!(
                reaped_release_fields(Role::Judge, state(&HELD), "exited", Some(HEAD), answer),
                ""
            );
        }
        // Pending CI exempts like any pass.
        let mut asked = None;
        assert_eq!(
            release_fields(
                Role::Judge,
                state(&HELD),
                None,
                |head| {
                    asked = Some(head.to_string());
                    true
                },
                Some(HEAD),
                owed
            ),
            ""
        );
        assert_eq!(asked.as_deref(), Some(HEAD));
        // A gate-refused verdict is recorded as refused, CI notwithstanding.
        assert_eq!(
            release_fields(
                Role::Judge,
                state(&HELD),
                Some("stale-read"),
                |_| panic!("CI asked"),
                Some(HEAD),
                owed
            ),
            format!(" head={HEAD} verdict=none labels=blocked,pr refused=stale-read review=second")
        );
        // A reap of a pass that ran, with the review still owed.
        assert_eq!(
            reaped_release_fields(Role::Judge, state(&HELD), "timeout", Some(HEAD), owed),
            format!(" head={HEAD} verdict=none labels=blocked,pr reaped=timeout review=second")
        );
        // A legacy or moved lease cannot charge a miss to the live head.
        for claimed in [None, Some(OTHER)] {
            assert_eq!(
                release_fields(
                    Role::Judge,
                    state(&HELD),
                    None,
                    |_| panic!("CI asked"),
                    claimed,
                    unasked
                ),
                ""
            );
            assert_eq!(
                reaped_release_fields(Role::Judge, state(&HELD), "exited", claimed, unasked),
                ""
            );
        }
        // A closed PR, an unreadable one, a Doctor: nothing.
        let closed =
            Some((false, HEAD.to_string(), HELD.iter().map(|l| (*l).to_string()).collect()));
        assert_eq!(
            release_fields(Role::Judge, closed, None, |_| false, None, |_| panic!("asked")),
            ""
        );
        assert_eq!(
            release_fields(Role::Judge, None, None, |_| false, None, |_| panic!("asked")),
            ""
        );
        assert_eq!(
            release_fields(
                Role::Doctor,
                state(&HELD),
                None,
                |_| false,
                Some(OTHER),
                |_| panic!("asked")
            ),
            ""
        );
        assert_eq!(
            reaped_release_fields(Role::Doctor, state(&HELD), "timeout", Some(OTHER), |_| panic!(
                "asked"
            )),
            ""
        );
    }

    /// #17488: a reap whose reason says the session never reached the review
    /// leaves that reason on a held approval's record and nothing else: no
    /// `verdict=none`, so no hold counts it. An ordinary review is untouched.
    #[test]
    fn an_unattempted_second_review_leaves_its_reason_and_no_record() {
        use crate::pr_lease_reap::{
            REASON_ALREADY_JUDGED, REASON_LAUNCH_REJECTED, REASON_PROBE_FAILED,
            REASON_PROVIDER_EXHAUSTED, REASON_SPAWN_FAILED,
        };
        let unasked = |_: &str| -> SecondReviewDebt {
            panic!("the proof was asked of a pass that never ran")
        };
        for reason in [
            REASON_PROBE_FAILED,
            REASON_ALREADY_JUDGED,
            REASON_SPAWN_FAILED,
            REASON_LAUNCH_REJECTED,
            REASON_PROVIDER_EXHAUSTED,
            crate::session_exec::refusal::SEAT_BUSY_REASON,
        ] {
            let fields = reaped_release_fields(Role::Judge, state(&HELD), reason, None, unasked);
            assert_eq!(fields, format!(" reaped={}", reason.replace('_', "")), "the reason, said");
            assert_eq!(
                backstop::parse(&format!(
                    "{}host=h sweep=s{fields} -->",
                    backstop::RELEASED_JUDGE_PREFIX
                )),
                None,
                "no record: nothing counts it"
            );
            // An ordinary review keeps writing nothing at all.
            let waiting = ["loom:review-requested", "loom:reviewing"];
            assert_eq!(
                reaped_release_fields(Role::Judge, state(&waiting), reason, None, unasked),
                "",
                "{reason}"
            );
            assert_eq!(
                reaped_release_fields(Role::Doctor, state(&HELD), reason, Some(HEAD), unasked),
                "",
                "{reason}"
            );
        }
        assert!(crate::pr_lease_reap::reason_never_reviewed(REASON_PROBE_FAILED));
    }

    #[test]
    fn stamped_releases_hold_the_pr_and_plain_ones_do_not() {
        let now = Utc.with_ymd_and_hms(2026, 10, 14, 6, 0, 0).unwrap();
        let fields = release_fields(
            Role::Judge,
            state(&["loom:review-requested"]),
            None,
            |_| false,
            None,
            unasked,
        );
        let earlier = now - chrono::Duration::minutes(10);
        let plain = [row(1, earlier, "")];
        assert_eq!(hold(&plain, state(&["loom:review-requested"]), now), None);
        let stamped = [row(1, earlier, &fields)];
        assert_eq!(
            hold(&stamped, state(&["loom:review-requested", "loom:reviewing"]), now),
            Some(earlier + chrono::Duration::hours(1))
        );
        // A closed PR, or one whose state is unreadable, is never held.
        assert_eq!(hold(&stamped, None, now), None);
        let closed = Some((false, HEAD.to_string(), vec!["loom:review-requested".to_string()]));
        assert_eq!(hold(&stamped, closed, now), None);
    }

    fn runs(total: usize, page: usize, pending_at: Option<&str>) -> serde_json::Value {
        let mut rows: Vec<serde_json::Value> = (0..page)
            .map(|_| serde_json::json!({"status": "completed", "started_at": "2026-10-14T05:00:00Z"}))
            .collect();
        if let Some(at) = pending_at {
            rows.pop();
            rows.push(serde_json::json!({"status": "in_progress", "started_at": at}));
        }
        serde_json::json!({"total_count": total, "check_runs": rows})
    }

    fn status(statuses: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"state": "pending", "statuses": statuses})
    }

    /// Answers `ci_pending`'s reads from `pages` (check-run page N at index
    /// N-1) and `combined`, recording every path asked.
    fn read_ci(
        pages: &[serde_json::Value],
        combined: Option<serde_json::Value>,
        now: DateTime<Utc>,
    ) -> (bool, Vec<String>) {
        let mut asked = Vec::new();
        let pending = ci_pending(HEAD, now, |op, path| {
            asked.push(format!("{op} {path}"));
            if path.contains("/status?") {
                return combined.clone();
            }
            let page = path
                .split("&page=")
                .nth(1)
                .map_or(1, |n| n.parse::<usize>().unwrap());
            pages.get(page - 1).cloned()
        });
        (pending, asked)
    }

    #[test]
    fn a_pending_run_past_the_first_hundred_is_read() {
        let now = Utc.with_ymd_and_hms(2026, 10, 14, 6, 0, 0).unwrap();
        let pages = [
            runs(150, 100, None),
            runs(150, 50, Some("2026-10-14T05:30:00Z")),
        ];
        let (pending, asked) = read_ci(&pages, None, now);
        assert!(pending, "the in-progress run on page 2 exempts the pass");
        let base = format!("repos/{{owner}}/{{repo}}/commits/{HEAD}/check-runs?per_page=100");
        assert_eq!(
            asked,
            vec![
                format!("pr_lease.checks_pending {base}"),
                format!("pr_lease.checks_pending {base}&page=2"),
            ],
            "stops at the exempting page, before the statuses"
        );
        // All 150 completed: both pages read, then the statuses; not pending.
        let pages = [runs(150, 100, None), runs(150, 50, None)];
        let (pending, asked) = read_ci(&pages, Some(status(serde_json::json!([]))), now);
        assert!(!pending);
        assert_eq!(asked.len(), 3);
        assert!(asked[2].starts_with("pr_lease.commit_status "));
        assert!(asked[2].ends_with(&format!("commits/{HEAD}/status?per_page=100")));
    }

    #[test]
    fn check_run_paging_is_bounded() {
        let now = Utc.with_ymd_and_hms(2026, 10, 14, 6, 0, 0).unwrap();
        let pages: Vec<_> = (0..20).map(|_| runs(2000, 100, None)).collect();
        let (pending, asked) = read_ci(&pages, None, now);
        assert!(!pending);
        assert_eq!(asked.len(), backstop::MAX_CHECK_RUN_PAGES + 1, "capped pages + statuses");
        // A short page ends the paging even when total_count says more.
        let (_, asked) = read_ci(&[runs(500, 40, None)], None, now);
        assert_eq!(asked.len(), 2);
    }

    /// #11972: stuck CI (pending, but all of it past the window or
    /// unstamped) is told apart from settled CI, and only a `ci-pending`
    /// skip is exempted by settled CI.
    #[test]
    fn ci_state_tells_stuck_from_settled() {
        let now = Utc.with_ymd_and_hms(2026, 10, 14, 6, 0, 0).unwrap();
        let one =
            |run: serde_json::Value| serde_json::json!({"total_count": 1, "check_runs": [run]});
        let state = |page: serde_json::Value, combined: Option<serde_json::Value>| {
            ci_state(HEAD, now, |_, path| {
                if path.contains("/status?") {
                    combined.clone()
                } else {
                    Some(page.clone())
                }
            })
        };
        let queued = one(serde_json::json!({"status": "queued", "started_at": null}));
        assert_eq!(state(queued, None), CiState::Stuck);
        let stale =
            one(serde_json::json!({"status": "in_progress", "started_at": "2026-10-13T20:00:00Z"}));
        assert_eq!(state(stale, None), CiState::Stuck);
        let young =
            one(serde_json::json!({"status": "in_progress", "started_at": "2026-10-14T05:30:00Z"}));
        assert_eq!(state(young, None), CiState::Young);
        assert_eq!(state(runs(1, 1, None), None), CiState::Settled);
        // A stale pending legacy status is stuck too.
        let stale_status = status(serde_json::json!([
            {"state": "pending", "context": "b", "created_at": "2026-10-13T20:00:00Z"},
        ]));
        assert_eq!(state(runs(1, 1, None), Some(stale_status)), CiState::Stuck);
        for skipped in [false, true] {
            assert!(CiState::Young.exempts(skipped));
            assert!(!CiState::Stuck.exempts(skipped));
            assert_eq!(CiState::Settled.exempts(skipped), skipped);
        }
    }

    #[test]
    fn a_pending_legacy_status_exempts_the_pass() {
        let now = Utc.with_ymd_and_hms(2026, 10, 14, 6, 0, 0).unwrap();
        let done = [runs(1, 1, None)];
        let young = status(serde_json::json!([
            {"state": "success", "context": "a", "created_at": "2026-10-14T05:00:00Z"},
            {"state": "pending", "context": "b", "created_at": "2026-10-14T05:45:00Z"},
        ]));
        assert!(read_ci(&done, Some(young), now).0);
        // A pending status stuck past the window, or none pending at all,
        // does not exempt; nor does the bare combined `pending` GitHub
        // reports for a commit with no statuses.
        let stale = status(serde_json::json!([
            {"state": "pending", "context": "b", "created_at": "2026-10-13T20:00:00Z"},
        ]));
        assert!(!read_ci(&done, Some(stale), now).0);
        assert!(!read_ci(&done, Some(status(serde_json::json!([]))), now).0);
        // Unreadable check runs still consult the statuses.
        let young = status(serde_json::json!([
            {"state": "pending", "context": "b", "created_at": "2026-10-14T05:45:00Z"},
        ]));
        assert!(read_ci(&[], Some(young), now).0);
        assert!(!read_ci(&[], None, now).0);
    }
}
