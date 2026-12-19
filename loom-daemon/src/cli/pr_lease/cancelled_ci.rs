//! #17037: what a Judge's `ci-pending` release does about a head that only
//! unreplaced completed cancellations hold — the rules and the loop this
//! bounds are [`crate::judge_backstop`]'s ("Unreplaced cancellations").
//!
//! [`Ctx::cancelled_ci`] runs once this identity's lease rows are released,
//! and nothing it does changes the release or its exit code: a read that
//! fails, or a write the forge refuses, leaves the PR on the pending-CI
//! handback for the next pass. A pass that finds the head held by
//! cancellations alone spends the head's **one rerun** — the record is
//! posted first, then the rerun is requested, so a release that dies between
//! the two never buys a second — and a pass that finds that record and the
//! same cancellations still standing **parks the PR**: `loom:blocked`, a
//! `by=judge` park record, one note. A cancellation no run can address buys
//! nothing with a rerun and parks at once; one whose rerun GitHub refused
//! spends the allowance all the same and parks too.

use std::collections::BTreeSet;

use super::*;
use crate::forge_rerun::{Outcome as Rerun, What};
use crate::judge_backstop::{self as rules, CiRead};
use crate::park_record::apply::{compose_body, BLOCKED_LABEL};

/// The `by=` of the park record.
const PARK_BY: &str = "judge";

impl Gh {
    /// The unreplaced completed cancellations at `sha`
    /// ([`rules::cancelled_only`]): every check-run page up to
    /// [`rules::MAX_CHECK_RUN_PAGES`], then the legacy commit status; `None`
    /// when a page cannot be read.
    pub(crate) fn cancelled_only(&self, sha: &str) -> Option<Vec<rules::Cancelled>> {
        let base = format!("commits/{sha}/check-runs?per_page={}", rules::CI_PAGE);
        let mut pages = Vec::new();
        let mut read = 0usize;
        for page in 1..=rules::MAX_CHECK_RUN_PAGES {
            let path = if page == 1 {
                base.clone()
            } else {
                format!("{base}&page={page}")
            };
            let v = self.read_ci(CiRead::CheckRuns, &path)?;
            read += rules::check_runs_listed(&v);
            let more = rules::more_check_runs(&v, read);
            pages.push(v);
            if !more {
                break;
            }
        }
        let status = self.read_ci(
            CiRead::CommitStatus,
            &format!("commits/{sha}/status?per_page={}", rules::CI_PAGE),
        );
        rules::cancelled_only(&pages, status.as_ref())
    }

    /// Whether a **trusted** comment on `pr` is the rerun record for `head`
    /// ([`rules::rerun_requested`]); `None` when the comments cannot be read
    /// — an unknown record never spends an allowance.
    pub(crate) fn rerun_requested(
        &self,
        pr: u64,
        policy: &TrustPolicy,
        head: &str,
    ) -> Option<bool> {
        let jq = format!(
            r#".[] | select(.body != null and (.body | contains("{RERUN_PREFIX}"))) | {{id: .id, updated_at: .updated_at, body: .body, {AUTHOR_JQ}}}"#,
            RERUN_PREFIX = rules::RERUN_PREFIX,
        );
        let slug = self.read_slug();
        let target = slug
            .as_deref()
            .and_then(|s| GhTarget::repo(s).ok())
            .unwrap_or(GhTarget::None);
        let repo_path = slug.unwrap_or_else(|| "{owner}/{repo}".to_string());
        let read: GhInvocation =
            self.inv_at("pr_lease.comments", AccessIntent::Read, ops::COMMENT_LIST, target);
        let out = read
            .args([
                "api",
                &format!("repos/{repo_path}/issues/{pr}/comments"),
                "--paginate",
                "--jq",
                &jq,
            ])
            .run();
        let trusted = policy.trusted_ndjson(&out.ok_output()?.stdout);
        Some(
            parse_role_lease_rows(&trusted)
                .iter()
                .any(|r| rules::rerun_requested(&r.body, head)),
        )
    }

    /// The PR description, for the park record; `None` when unreadable.
    fn pr_body(&self, pr: u64) -> Option<String> {
        let out = self
            .inv("pr_lease.pr_body", AccessIntent::Read, ops::ISSUE_VIEW_STATE)
            .args([
                "api",
                &format!("repos/{{owner}}/{{repo}}/pulls/{pr}"),
                "--jq",
                ".body",
            ])
            .run();
        let body = String::from_utf8_lossy(&out.ok_output()?.stdout)
            .trim_end()
            .to_string();
        Some(body)
    }

    /// Replace the PR description; whether the forge took it.
    fn set_pr_body(&self, pr: u64, body: &str) -> bool {
        let Ok(nwo) = self.write_repo.as_ref() else {
            return false;
        };
        self.inv("pr_lease.set_pr_body", AccessIntent::Write, ops::ISSUE_EDIT_BODY)
            .args([
                "api",
                "-X",
                "PATCH",
                &format!("repos/{nwo}/pulls/{pr}"),
                "-f",
                &format!("body={body}"),
                "--silent",
            ])
            .run()
            .into_result()
            .is_ok_and(|o| o.status.success())
    }
}

/// The note a pass posts as it spends the head's rerun: the record, then the
/// reason in prose.
fn rerun_note(head: &str, cancelled: &[rules::Cancelled], runs: &[String]) -> String {
    let reruns = runs.join(" --failed`, `loom-daemon forge rerun ");
    format!(
        "{}\n**Judge: CI re-run requested (#17037).** {} ended `cancelled` at `{}` and nothing \
         replaced {}, so a Judge pass cannot settle this head. The one rerun allowed for this \
         head was requested (`loom-daemon forge rerun {reruns} --failed`); if the check is \
         cancelled again with nothing queued or running, the next pass parks this PR.\n",
        rules::rerun_record(head, runs),
        names_of(cancelled),
        short(head),
        plural(cancelled.len(), "it", "them"),
    )
}

/// The note a pass posts as it parks the PR.
fn park_note(head: &str, cancelled: &[rules::Cancelled], why: &str) -> String {
    format!(
        "<!-- loom:judge-ci-park sha={head} -->\n**Judge parked this PR (#17037).** {} ended \
         `cancelled` at `{}` and nothing is queued or running to replace {}: {why}. A Judge pass \
         cannot settle this head, so the PR leaves the review queue. Re-run the workflow or push \
         a change, then remove `{BLOCKED_LABEL}`.\n",
        names_of(cancelled),
        short(head),
        plural(cancelled.len(), "it", "them"),
    )
}

fn names_of(cancelled: &[rules::Cancelled]) -> String {
    cancelled
        .iter()
        .map(|c| format!("`{}`", c.name))
        .collect::<Vec<_>>()
        .join(", ")
}

fn plural(n: usize, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 {
        one
    } else {
        many
    }
}

fn short(head: &str) -> String {
    head.chars().take(12).collect()
}

impl Ctx {
    /// #17037: a Judge that released with `--skip-reason ci-pending` on an
    /// open PR still awaiting review, whose head only unreplaced completed
    /// cancellations hold. `state` is the PR as the release read it.
    pub(crate) fn cancelled_ci(
        &self,
        skip_reason: Option<&str>,
        state: Option<&(bool, String, Vec<String>)>,
    ) {
        if self.me.role != Role::Judge || !rules::skipped_for_pending_ci(skip_reason) {
            return;
        }
        let Some((true, head, labels)) = state else {
            return;
        };
        // Parked already, or no longer awaiting a verdict: nothing to settle.
        if labels.iter().any(|l| l == BLOCKED_LABEL) || !rules::ended_without_verdict(true, labels)
        {
            return;
        }
        let Some(cancelled) = self.gh.cancelled_only(head) else {
            return;
        };
        match self.gh.rerun_requested(self.pr(), &self.policy, head) {
            // The allowance is spent and the cancellations still stand.
            Some(true) => {
                self.park_cancelled(
                    head,
                    &cancelled,
                    "the one rerun allowed for this head did not replace it",
                );
                return;
            }
            // Unreadable: an unknown record spends nothing; the next pass reads again.
            None => {
                self.say(&format!(
                    "CI_CANCELLED: {} ended cancelled at head {} but the rerun record could not \
                     be read; nothing spent (#17037)",
                    names_of(&cancelled),
                    short(head)
                ));
                return;
            }
            Some(false) => {}
        };
        let Ok(nwo) = self.gh.write_repo.as_ref() else {
            return;
        };
        let runs: Vec<String> = cancelled
            .iter()
            .filter_map(|c| c.run_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        // Nothing to address with a rerun: the allowance buys nothing, so the
        // PR is parked at once.
        if runs.is_empty() {
            self.park_cancelled(head, &cancelled, "no workflow run behind it could be re-run");
            return;
        }
        // The record first: a release that dies before its rerun spends the
        // allowance rather than buying a second one.
        if self
            .gh
            .post(self.pr(), &rerun_note(head, &cancelled, &runs))
            .is_none()
        {
            return;
        }
        let rerun_ok = runs.iter().any(|run| {
            run.parse::<u64>().is_ok_and(|id| {
                matches!(
                    crate::forge_rerun::rerun(
                        &self.gh.bin,
                        Some(&self.gh.root),
                        nwo,
                        What::Failed(id)
                    ),
                    Rerun::Ok(_)
                )
            })
        });
        if rerun_ok {
            self.say(&format!(
                "CI_CANCELLED: {} ended cancelled at head {}; the head's one rerun requested \
                 (run {}) (#17037)",
                names_of(&cancelled),
                short(head),
                runs.join(",")
            ));
        } else {
            self.park_cancelled(head, &cancelled, "the rerun GitHub was asked for was refused");
        }
    }

    /// Park the PR for a person: the park record in the body first, then
    /// `loom:blocked`, then the note (`park-record apply`'s own order).
    fn park_cancelled(&self, head: &str, cancelled: &[rules::Cancelled], why: &str) {
        let pr = self.pr();
        let names = cancelled
            .iter()
            .map(|c| c.name.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join(", ");
        let reason = format!("CI check {names} cancelled at head {}; {why}", short(head));
        let Some(body) = self.gh.pr_body(pr) else {
            self.say(&format!(
                "CI_CANCELLED: could not read PR #{pr} to park it for the cancelled check \
                 ({names}); nothing applied (#17037)"
            ));
            return;
        };
        let at = (self.now)().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        // A failed body write leaves no label-only park (#10152).
        if let Some(next) = compose_body(&body, &[], Some(PARK_BY), &at, Some(&reason)) {
            if !self.gh.set_pr_body(pr, &next) {
                self.say(&format!(
                    "CI_CANCELLED: the park record for #{pr} could not be written; no label \
                     applied (#17037)"
                ));
                return;
            }
        }
        let labeled = self.gh.add_label(pr, BLOCKED_LABEL);
        let noted = self.gh.post(pr, &park_note(head, cancelled, why)).is_some();
        let state = match (labeled, noted) {
            (true, true) => "parked".to_string(),
            (true, false) => format!("`{BLOCKED_LABEL}` applied, but the note could not be posted"),
            (false, true) => format!("the `{BLOCKED_LABEL}` label could not be added"),
            (false, false) => "neither the label nor the note could be written".to_string(),
        };
        self.say(&format!(
            "CI_CANCELLED: {names} still cancelled at head {} with the rerun spent; {state} \
             (#17037)",
            short(head)
        ));
    }
}
