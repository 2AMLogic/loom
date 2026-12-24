//! Reduce CI evidence only after establishing which push and publisher it belongs to.

use std::collections::{BTreeMap, BTreeSet};

use chrono::DateTime;
use serde_json::{json, Value};

use super::record::Landed;
use super::verdict::{self, CiVerdict, Required};
use crate::forge_merge_queue::authz::REQUIRED_CHECK_CONTEXT;
use crate::forge_wait_checks::no_run::ACTIONS_APP_ID;
use crate::forge_wait_checks::reads::{GhReads, ReadError};
use crate::forge_wait_checks::requirements::RequiredCheck;
use crate::merge_pr::{check_runs_rollup, superseded_runs};

pub(super) fn read(
    reads: &mut GhReads,
    sha: &str,
    required: &[RequiredCheck],
    landing: Option<&Landed>,
) -> Option<CiVerdict> {
    let payload = reads.check_runs(sha).ok()?;
    let rows = complete(&payload, "check_runs")?;
    let workflows = reads.workflow_runs(sha).ok()?;
    let workflows = complete(&workflows, "workflow_runs")?;
    let mut suites = Vec::new();
    // Third-party check suites carry their own push before/after and head
    // branch. Actions suites also serve PR and merge_group runs and need the
    // workflow event instead.
    if landing.is_some() {
        let apps: BTreeSet<_> = rows
            .iter()
            .filter(|row| {
                required.iter().any(|check| {
                    row["name"].as_str() == Some(&check.context)
                        && check.accepts_publisher(row["app"]["id"].as_i64())
                })
            })
            .filter_map(|row| row["app"]["id"].as_u64())
            .filter(|app| *app != ACTIONS_APP_ID)
            .collect();
        for app in apps {
            let payload = reads.actions_suites(sha, app).ok()?;
            suites.extend(complete(&payload, "check_suites")?.iter().cloned());
        }
    }
    // Legacy commit statuses carry neither a branch event nor a publisher
    // App ID. Only an unbound requirement on the revert head can use them.
    let statuses = if landing.is_none() && required.iter().any(|r| r.accepts_publisher(None)) {
        match reads.statuses(sha) {
            Ok(status) => status["statuses"].as_array()?.clone(),
            Err(ReadError::Denied {
                denial: crate::forge_denial::Denial::Permission,
                ..
            }) => vec![],
            Err(_) => return None,
        }
    } else {
        vec![]
    };
    decide(sha, required, landing, rows, workflows, &suites, &statuses)
}

fn complete<'a>(payload: &'a Value, key: &str) -> Option<&'a Vec<Value>> {
    let rows = payload[key].as_array()?;
    (payload["total_count"].as_u64()? == rows.len() as u64).then_some(rows)
}

fn on_landed_branch(row: &Value, landed: &Landed) -> bool {
    let stamps = row["created_at"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .zip(DateTime::parse_from_rfc3339(&landed.merged_at).ok());
    row["head_sha"].as_str() == Some(&landed.commit)
        && row["head_branch"].as_str() == Some(&landed.base)
        && stamps.is_some_and(|(created, merged)| created >= merged)
}

fn decide(
    sha: &str,
    required: &[RequiredCheck],
    landing: Option<&Landed>,
    rows: &[Value],
    workflows: &[Value],
    suites: &[Value],
    statuses: &[Value],
) -> Option<CiVerdict> {
    let workflows: Vec<_> = workflows
        .iter()
        .filter(|wf| {
            wf["head_sha"].as_str() == Some(sha)
                && landing
                    .is_none_or(|l| wf["event"].as_str() == Some("push") && on_landed_branch(wf, l))
        })
        .collect();
    let mut publishers: BTreeMap<u64, u64> = workflows
        .iter()
        .filter_map(|wf| Some((wf["check_suite_id"].as_u64()?, ACTIONS_APP_ID)))
        .collect();
    if let Some(l) = landing {
        for suite in suites.iter().filter(|s| {
            on_landed_branch(s, l)
                && s["after"].as_str() == Some(sha)
                && s["before"]
                    .as_str()
                    .is_some_and(|b| super::revert::is_sha40(b) && b != sha)
        }) {
            if let (Some(id), Some(app)) = (suite["id"].as_u64(), suite["app"]["id"].as_u64()) {
                if app != ACTIONS_APP_ID {
                    publishers.insert(id, app);
                }
            }
        }
    }
    let scoped: Vec<_> = rows
        .iter()
        .filter(|r| {
            r["head_sha"].as_str() == Some(sha)
                && (landing.is_none()
                    || check_runs_rollup::check_suite_id(r)
                        .and_then(|id| publishers.get(&id).copied())
                        .is_some_and(|app| Some(app) == r["app"]["id"].as_u64()))
        })
        .cloned()
        .collect();
    let workflows = json!({"total_count":workflows.len(), "workflow_runs":workflows});
    let mut runs = json!({"total_count":scoped.len(), "check_runs":scoped});
    if superseded_runs::needs_runs(&scoped) {
        // Run ownership is read from every head row, before the publisher
        // scope or any twin drop (#17279): a run owning a row is never jobless.
        let replaced = superseded_runs::superseded_suites(&workflows, sha, rows).ok()?;
        superseded_runs::drop_superseded(&mut runs, &replaced);
    }
    check_runs_rollup::fail_stranded_rows(&mut runs, &workflows, sha);

    let mut failed = BTreeSet::new();
    let mut waiting = BTreeSet::new();
    let mut any = false;
    for check in required
        .iter()
        .filter(|r| r.context != REQUIRED_CHECK_CONTEXT)
    {
        any = true;
        let rows: Vec<_> = runs["check_runs"]
            .as_array()?
            .iter()
            .filter(|row| {
                row["name"].as_str() == Some(&check.context)
                    && check.accepts_publisher(row["app"]["id"].as_i64())
            })
            .collect();
        let statuses: Vec<_> = statuses
            .iter()
            .filter(|row| {
                landing.is_none()
                    && check.accepts_publisher(None)
                    && row["context"].as_str() == Some(&check.context)
            })
            .collect();
        let rollup = crate::forge_wait_checks::verdict::fold(
            &json!({"check_runs":rows, "total_count":rows.len()}),
            &json!({"statuses":statuses}),
        )
        .ok()?;
        match verdict::decide(&rollup, &Required::Known(vec![check.context.clone()])) {
            CiVerdict::Green => {}
            CiVerdict::Red(_) => {
                failed.insert(check.context.clone());
            }
            _ => {
                waiting.insert(check.context.clone());
            }
        }
    }
    Some(if !failed.is_empty() {
        CiVerdict::Red(failed.into_iter().collect())
    } else if !waiting.is_empty() {
        CiVerdict::Unsettled(waiting.into_iter().collect::<Vec<_>>().join(", "))
    } else if any {
        CiVerdict::Green
    } else {
        CiVerdict::NoRequired
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn landing() -> Landed {
        Landed {
            commit: "b".repeat(40),
            merged_at: "2026-12-21T01:00:00Z".into(),
            tied_at: "2026-12-21T01:02:00Z".into(),
            base: "main".into(),
            required: None,
            required_failures: 0,
            failed: vec![],
        }
    }

    fn job(suite: u64, app: u64, conclusion: &str) -> Value {
        json!({"name":"CI", "app":{"id":app}, "check_suite":{"id":suite}, "head_sha":"b".repeat(40),
            "status":"completed", "conclusion":conclusion})
    }

    fn workflow(id: u64, event: &str, branch: &str, created: &str) -> Value {
        json!({"check_suite_id":id, "event":event, "head_branch":branch, "head_sha":"b".repeat(40),
               "created_at":created, "id":id,"workflow_id":5,"status":"completed","conclusion":"success"})
    }

    #[test]
    fn only_the_main_push_and_required_publisher_decide_the_landing() {
        let landed = landing();
        let check = RequiredCheck {
            context: "CI".into(),
            app_id: Some(ACTIONS_APP_ID as i64),
        };
        let workflows = vec![
            workflow(1, "merge_group", "main", &landed.merged_at),
            workflow(2, "push", "release", &landed.merged_at),
            workflow(3, "push", "main", "2026-12-21T00:30:00Z"),
            workflow(4, "push", "main", &landed.merged_at),
        ];
        let mut rows: Vec<_> = (1..=3)
            .map(|id| job(id, ACTIONS_APP_ID, "success"))
            .collect();
        rows.push(job(5, 777, "failure"));
        let suites = vec![json!({"id":5, "app":{"id":777}, "before":"a".repeat(40),
            "after":landed.commit,"head_sha":landed.commit,"head_branch":"main","created_at":landed.merged_at})];
        let verdict = |rows: &[Value]| {
            decide(
                &landed.commit,
                std::slice::from_ref(&check),
                Some(&landed),
                rows,
                &workflows,
                &suites,
                &[],
            )
            .unwrap()
        };
        assert!(matches!(verdict(&rows), CiVerdict::Unsettled(_)));
        rows.push(job(4, ACTIONS_APP_ID, "failure"));
        assert_eq!(verdict(&rows), CiVerdict::Red(vec!["CI".into()]));
        rows[4] = job(4, ACTIONS_APP_ID, "success");
        assert_eq!(verdict(&rows), CiVerdict::Green);
    }

    #[test]
    fn legacy_status_and_another_publishers_success_cannot_fill_a_missing_bound_check() {
        let landed = landing();
        let req = [1, 2].map(|id| RequiredCheck {
            context: "CI".into(),
            app_id: Some(id),
        });
        let rows = [job(10, 1, "success")];
        let statuses = [json!({"context":"CI", "state":"success"})];
        assert!(matches!(
            decide(&landed.commit, &req, None, &rows, &[], &[], &statuses),
            Some(CiVerdict::Unsettled(_))
        ));
    }
}
