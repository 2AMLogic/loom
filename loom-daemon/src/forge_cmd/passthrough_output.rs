//! Observe the actual targets of a traced passthrough without changing its result.
use super::{forge_inv, gh_bin};
use crate::gh_invocation::AccessIntent;
use crate::telemetry::trace::journal::forge_output::{self, ForgeOutput};

fn view(entity: &str, selector: &str, repo: Option<&str>, fields: &str) -> Option<Vec<u8>> {
    let mut inv = forge_inv("forge.passthrough_resolve", AccessIntent::Read, &gh_bin())
        .args([entity, "view"]);
    if let Some(repo) = repo {
        inv = inv.args(["--repo", repo]);
    }
    if !selector.is_empty() {
        inv = inv.arg(selector);
    }
    match inv.args(["--json", fields]).run() {
        crate::cmd_out::CmdOutcome::Ran(out) if out.status.success() => Some(out.stdout),
        _ => None,
    }
}

pub(super) fn record_simple(entity: &str, args: &[String], stdout: Option<&str>) {
    if !matches!(args.first().map(String::as_str), Some("comment" | "create"))
        || !forge_output::has_ambient_context()
    {
        return;
    }
    let resolve = |selector: &str, repo: Option<&str>| {
        let doc: serde_json::Value =
            serde_json::from_slice(&view("pr", selector, repo, "number")?).ok()?;
        doc["number"].as_u64()
    };
    for output in forge_output::parse_passthrough_outputs(entity, args, stdout, &resolve) {
        forge_output::record_ambient(&output);
    }
}

#[derive(serde::Deserialize)]
struct Label {
    name: String,
}

#[derive(serde::Deserialize)]
pub(super) struct Snapshot {
    number: u64,
    url: String,
    state: String,
    labels: Vec<Label>,
}

impl Snapshot {
    fn read(entity: &str, selector: &str, repo: Option<&str>) -> Option<Self> {
        serde_json::from_slice(&view(entity, selector, repo, "number,url,state,labels")?).ok()
    }
    fn has(&self, label: &str) -> bool {
        self.labels
            .iter()
            .any(|l| l.name.eq_ignore_ascii_case(label))
    }
}

pub(super) fn before_write(entity: &str, args: &[String]) -> Vec<Snapshot> {
    let Some((op, rest)) = args.split_first() else {
        return vec![];
    };
    let observed = match (entity, op.as_str()) {
        ("pr", "merge") => !rest
            .iter()
            .any(|a| matches!(a.as_str(), "--auto" | "--disable-auto")),
        ("pr" | "issue", "edit") => ["--add-label", "--remove-label"]
            .iter()
            .any(|flag| !forge_output::collect_label_flags(rest, flag).is_empty()),
        _ => false,
    };
    if !observed || forge_output::informational(rest) || !forge_output::has_ambient_context() {
        return vec![];
    }
    let (mut targets, repo) = forge_output::passthrough_selectors(rest);
    if targets.is_empty() && entity == "pr" {
        targets.push("");
    }
    targets
        .into_iter()
        .filter_map(|s| Snapshot::read(entity, s, repo))
        .collect()
}

pub(super) fn record_changes(entity: &str, args: &[String], before: Vec<Snapshot>, success: bool) {
    for previous in before {
        // A branch selector (including the current branch) may have disappeared
        // during a merge. The forge URL pins both its repository and its number.
        let Some(current) = Snapshot::read(entity, &previous.url, None) else {
            continue;
        };
        if current.url != previous.url || current.number != previous.number {
            continue;
        }
        let resolve = |_: &str, _: Option<&str>| Some(previous.number);
        for candidate in forge_output::parse_passthrough_outputs(entity, args, None, &resolve) {
            match candidate {
                ForgeOutput::Merged(n)
                    if n == current.number
                        && success
                        && previous.state == "OPEN"
                        && current.state == "MERGED" =>
                {
                    forge_output::record_ambient(&ForgeOutput::Merged(n));
                }
                ForgeOutput::Labels {
                    item,
                    mut added,
                    mut removed,
                } if item == current.number => {
                    // An issue edit can change some selectors before failing on another.
                    added.retain(|l| !previous.has(l) && current.has(l));
                    removed.retain(|l| previous.has(l) && !current.has(l));
                    forge_output::record_labels(item, added, removed);
                }
                _ => {}
            }
        }
    }
}
