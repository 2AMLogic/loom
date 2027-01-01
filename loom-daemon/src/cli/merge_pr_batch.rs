//! `loom-daemon merge-pr batch-publish` (#17954, contract ADR-0029): one step
//! of the merge-batch lifecycle, run by the Champion merge pass before it
//! merges PRs one at a time.
//!
//! With `champion.mergeBatch` unset the verb reads nothing and prints
//! `LOOM-MERGE-BATCH DISABLED`: the pass behaves exactly as it did. With it on,
//! the step publishes a candidate from the PRs the pass offers, or looks after
//! the one in flight. It never merges anything. Every outcome is one stdout
//! line ([`Report::line`]) and exit 0, and ordinary merging continues whatever
//! the line says: a reserved member is refused by `merge-pr.sh` by its own
//! `loom:sequenced` gate.

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::fleet_sync::FloorKnowledge;
use crate::forge_merge_queue::mode::{resolve_merge_mode, MergeMode};
use crate::forge_pull_listing::RestPull;
use crate::merge_pr::batch::config::{self, RouteFacts, Settings};
use crate::merge_pr::batch::gh_forge::{self, GhForge};
use crate::merge_pr::batch::publish::{self, Pass, Report};
use crate::merge_pr::batch::Identity;

#[derive(clap::Args)]
pub(crate) struct BatchPublishArgs {
    /// A PR this Champion pass found passing every merge criterion, with the
    /// head it was judged at: `N@<40-hex head>`. Repeatable. Only these PRs
    /// can become members of a new batch.
    #[arg(long = "passed", value_name = "N@SHA")]
    passed: Vec<String>,

    /// OWNER/REPO. Omit to resolve it from the working directory's remote.
    #[arg(long, value_name = "OWNER/REPO")]
    repo: Option<String>,
}

fn parse_passed(raw: &[String]) -> std::result::Result<Vec<(u32, String)>, String> {
    raw.iter()
        .map(|entry| {
            let (number, head) = entry
                .split_once('@')
                .ok_or_else(|| format!("`--passed {entry}` is not `N@<head sha>`"))?;
            let number = number
                .trim_start_matches('#')
                .parse::<u32>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("`--passed {entry}` names no PR number"))?;
            if !crate::merge_pr::sequence::is_full_sha(head) {
                return Err(format!("`--passed {entry}` needs a full 40-hex head"));
            }
            Ok((number, head.to_string()))
        })
        .collect()
}

fn git_config(root: &Path, key: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["config", "--get", key])
        .current_dir(root)
        .output()
        .ok()?;
    let value = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !value.is_empty()).then_some(value)
}

impl BatchPublishArgs {
    pub(crate) fn run(self) -> Result<()> {
        let root = std::env::current_dir()?;
        let report = match parse_passed(&self.passed) {
            Ok(passed) => {
                let gh = PathBuf::from(crate::gh_invocation::gh_bin());
                step(&root, &gh, self.repo, &passed, false)
            }
            Err(e) => match config::resolve(&root) {
                Ok(s) if !s.enabled && !s.configured => Report::Disabled,
                _ => Report::Refused(e),
            },
        };
        println!("{}", report.line());
        Ok(())
    }
}

/// Whether the open PRs show a batch somebody has to look after: a candidate,
/// or a reservation that may be one's.
fn slot_in_use(open: &[RestPull]) -> bool {
    open.iter().any(|pr| {
        pr.head_ref
            .as_deref()
            .is_some_and(crate::merge_pr::batch::is_candidate_branch)
            || pr
                .labels
                .iter()
                .any(|l| l == crate::merge_pr::labels::SEQUENCED)
    })
}

/// The daemon's own caller, once per reconciliation pass and repository. No
/// Champion step is dispatched for a candidate or a reserved member, so
/// without this an expired, rejected or disabled batch would hold its members
/// until unrelated work arrived. It publishes too, from what earlier Champion
/// passes offered ([`publish::Forge::offers`]).
///
/// A repository that never configured batching costs nothing beyond the `open`
/// listing the pass already has. One whose key was removed while a batch was
/// in flight is still cleaned up, because the listing shows it.
pub(crate) fn maintain(gh: &Path, root: &Path, open: Option<&[RestPull]>) {
    let in_use = open.is_some_and(slot_in_use);
    let configured = config::resolve(root).map_or(true, |s| s.configured);
    if !in_use && !configured {
        return;
    }
    let report = step(root, gh, None, &[], in_use);
    match report {
        Report::Disabled => {}
        report => log::info!("merge batch: {}: {}", root.display(), report.line()),
    }
}

/// One lifecycle step for the checkout at `root`. `in_use`: the slot is known
/// to be taken, so it is read even where nothing configures batching.
fn step(
    root: &Path,
    gh: &Path,
    repo: Option<String>,
    passed: &[(u32, String)],
    in_use: bool,
) -> Report {
    let settings = config::resolve(root).map(|s| Settings {
        configured: s.configured || in_use,
        ..s
    });
    // Off and never configured: today's behaviour, with no forge read.
    if matches!(&settings, Ok(s) if !s.enabled && !s.configured) {
        return Report::Disabled;
    }
    let gh_text = gh.to_string_lossy().to_string();
    let Some(nwo) = repo.or_else(|| crate::forge_cmd::repo_nwo_in(&gh_text, Some(root))) else {
        return Report::Waiting("the repository could not be resolved (pass --repo)".into());
    };
    let mode = resolve_merge_mode(root)
        .map(|resolved| resolved.mode)
        .map_err(|e| e.to_string());
    let queue_mode = matches!(mode, Ok(MergeMode::Queue));
    let (host, default_branch) = match gh_forge::repository_target(gh, root, &nwo) {
        Ok(target) => target,
        Err(e) => return Report::Waiting(format!("the repository target is unreadable: {e}")),
    };
    let forge = GhForge::new(gh, "git", root, &nwo, &host, &default_branch, queue_mode);
    // Before the remote is read: another repository's ref is not this slot.
    if let Err(e) = forge.verify_target() {
        return Report::Refused(e);
    }
    let route = if settings.as_ref().is_ok_and(|s: &Settings| s.enabled) {
        let floor = match crate::fleet_sync::offline_floor::offline_floor(root).knowledge {
            FloorKnowledge::Set(floor) => Some(floor),
            FloorKnowledge::NoStore | FloorKnowledge::Unknown(_) => None,
        };
        config::route(&RouteFacts {
            forge: crate::forge_cmd::detect_forge(Some(root)).as_str(),
            mode,
            rules: gh_forge::read_rules(gh, root, &nwo, &default_branch),
            floor: floor.as_deref(),
            own_version: env!("CARGO_PKG_VERSION"),
            first_batch_aware: crate::install_compat::REQUIRES_DAEMON,
        })
    } else {
        Err("batching is off".to_string())
    };
    let identity = Identity {
        name: git_config(root, "user.name").unwrap_or_else(|| "loom-daemon".to_string()),
        email: git_config(root, "user.email")
            .unwrap_or_else(|| "loom-daemon@users.noreply.github.com".to_string()),
    };
    publish::run(
        &forge,
        &Pass {
            git_bin: "git",
            root,
            default_branch: &default_branch,
            identity,
            settings,
            route,
            passed,
            now: chrono::Utc::now(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::{parse_passed, slot_in_use};

    #[test]
    fn an_open_candidate_or_a_reservation_keeps_the_slot_looked_after() {
        let listing = |head: &str, label: &str| {
            let row = serde_json::json!([{
                "number": 7, "state": "open", "draft": false,
                "head": {"ref": head, "sha": "a".repeat(40)}, "base": {"ref": "main"},
                "labels": [{"name": label}],
            }]);
            crate::forge_pull_listing::parse_rest_pulls(&row.to_string()).unwrap()
        };
        assert!(slot_in_use(&listing("loom/batch/main", "loom:review-requested")));
        assert!(slot_in_use(&listing("feature/issue-7", "loom:sequenced")));
        assert!(!slot_in_use(&listing("feature/issue-7", "loom:pr")));
        assert!(!slot_in_use(&[]));
    }

    #[test]
    fn passed_entries_need_a_number_and_a_full_head() {
        let head = "a".repeat(40);
        assert_eq!(
            parse_passed(&[format!("12@{head}"), format!("#7@{head}")]),
            Ok(vec![(12, head.clone()), (7, head.clone())])
        );
        for bad in ["12", "12@abc1234", "0@{head}", "x@{head}", "@{head}"] {
            let entry = bad.replace("{head}", &head);
            assert!(parse_passed(std::slice::from_ref(&entry)).is_err(), "{entry}");
        }
    }
}
