//! Route a positively oversized PR back to Doctor. Size is a property of the
//! current pull, so a failed page read never authorizes either write.

use super::{pr_number, CommentSink, GhPrSource, PrSource};
use crate::cli::pr_lease::{with_doctor_reconciliation_lease, write_target, Gh};
use crate::forge_pull_listing::{changed_file_count, file_limit_message, MAX_CHANGED_FILES};
use serde_json::Value;

struct Oversized {
    count: usize,
    changes_requested: bool,
    remove: Vec<&'static str>,
}

fn marker(head: &str) -> String {
    format!("<!-- loom:ratification-file-limit head={head} -->")
}

fn current(source: &GhPrSource<'_>, pr: u64, head: &str) -> Result<Option<Oversized>, String> {
    let pull = source.pull_doc(pr)?;
    if pull["state"] != "open" || pull.pointer("/head/sha").and_then(Value::as_str) != Some(head) {
        return Ok(None);
    }
    let count = changed_file_count(&pull).ok_or("changed_files missing from the PR record")?;
    if count <= MAX_CHANGED_FILES {
        return Ok(None);
    }
    let labels = crate::verdict_gate::label_names(&pull).ok_or("unreadable PR labels")?;
    if crate::work_finder::is_frozen(&labels)
        || crate::work_finder::is_operator_hold(&labels)
        || labels.iter().any(|label| {
            label.starts_with("loom:operator")
                || matches!(label.as_str(), "external" | "loom:reviewing" | "loom:treating")
        })
    {
        return Ok(None);
    }
    let remove: Vec<_> = ["loom:pr", "loom:review-requested"]
        .into_iter()
        .filter(|name| labels.iter().any(|l| l == name))
        .collect();
    // The blocked label is shared by several independent holds. Doctor's
    // held-PR path accepts changes-requested under a standing Champion hold
    // and honours independent parks and the rework cap (#11861).
    Ok(Some(Oversized {
        count,
        remove,
        changes_requested: labels.iter().any(|l| l == "loom:changes-requested"),
    }))
}

fn notice_missing(source: &GhPrSource<'_>, pr: u64, head: &str) -> Result<bool, String> {
    let mark = marker(head);
    Ok(!source
        .trusted_comments(pr)?
        .iter()
        .any(|c| c.body.lines().next() == Some(mark.as_str())))
}

pub(super) fn reconcile(
    source: &GhPrSource<'_>,
    pr: u64,
    head: &str,
    sink: &dyn CommentSink,
) -> Result<(), String> {
    let Some(plan) = current(source, pr, head)? else {
        return Ok(());
    };
    if crate::gitea_read::on_gitea(source.root)
        || (plan.remove.is_empty() && !notice_missing(source, pr, head)?)
    {
        return Ok(());
    }
    let repo = write_target(source.root)?;
    if !repo.eq_ignore_ascii_case(source.nwo) {
        return Err("write scope does not match the PR repository".into());
    }
    let gh = Gh {
        bin: crate::gh_invocation::gh_bin().into(),
        root: source.root.to_owned(),
        write_repo: Ok(repo),
    };
    // Two hosts can both have seen the missing marker. Only the lease winner
    // re-reads the thread and writes. A busy Doctor gets the next tick.
    with_doctor_reconciliation_lease(&gh, pr_number(pr)?, source.policy, || {
        apply(source, pr, head, sink, |remove| {
            let endpoint = format!("repos/{}/issues/{pr}/labels", source.nwo);
            // Add first so even a partial handoff always has a queue label.
            let added = crate::cli::forge_verdict_cmd::add_labels(
                &endpoint,
                &["loom:changes-requested"],
                source.root,
            );
            if !added.succeeded() {
                return Err("could not add loom:changes-requested".into());
            }
            for name in remove {
                let Some(live) = current(source, pr, head)? else {
                    return Ok(());
                };
                if !live.changes_requested {
                    return Err("could not confirm loom:changes-requested on the PR".into());
                }
                if live.remove.contains(&name)
                    && !crate::cli::forge_verdict_cmd::remove_label(&endpoint, name, source.root)
                        .succeeded()
                {
                    return Err(format!("could not remove {name}"));
                }
            }
            Ok(())
        })
    })
    .unwrap_or(Ok(()))
}

pub(super) fn apply(
    source: &GhPrSource<'_>,
    pr: u64,
    head: &str,
    sink: &dyn CommentSink,
    edit: impl FnOnce(Vec<&'static str>) -> Result<(), String>,
) -> Result<(), String> {
    let notice = notice_missing(source, pr, head)?;
    let Some(plan) = current(source, pr, head)? else {
        return Ok(());
    };
    if notice {
        let body = format!("{}\n\n{}\n\nHead: `{head}`.\n\n<!-- loom:verdict-sha sha={head} verdict=changes-requested -->", marker(head), file_limit_message(plan.count));
        sink.post(pr, &body)?;
    }
    if !plan.remove.is_empty() {
        // A crash or an ambiguous POST leaves the trusted notice on the PR.
        // Retry the label handoff independently, using fresh head and holds.
        if let Some(live) = current(source, pr, head)? {
            if !live.remove.is_empty() {
                edit(live.remove)?;
            }
        }
    }
    Ok(())
}
