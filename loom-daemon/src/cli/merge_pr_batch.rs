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
use crate::merge_pr::batch::config::{self, RouteFacts, Settings};
use crate::merge_pr::batch::gh_forge::{read_rules, GhForge};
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
        println!("{}", self.step(&root).line());
        Ok(())
    }

    fn step(&self, root: &Path) -> Report {
        let settings = config::resolve(root);
        // Off and never configured: today's behaviour, with no forge read.
        if matches!(&settings, Ok(s) if !s.enabled && !s.configured) {
            return Report::Disabled;
        }
        let passed = match parse_passed(&self.passed) {
            Ok(passed) => passed,
            Err(e) => return Report::Refused(e),
        };
        let gh = PathBuf::from(crate::gh_invocation::gh_bin());
        let gh_text = gh.to_string_lossy().to_string();
        let Some(nwo) = self
            .repo
            .clone()
            .or_else(|| crate::forge_cmd::repo_nwo_in(&gh_text, Some(root)))
        else {
            return Report::Waiting("the repository could not be resolved (pass --repo)".into());
        };
        let default_branch = match crate::merge_pr::consolidate::default_branch(&gh, root) {
            Ok(branch) if !branch.is_empty() => branch,
            Ok(_) => return Report::Waiting("the default branch name is empty".into()),
            Err(e) => return Report::Waiting(format!("the default branch is unreadable: {e:#}")),
        };
        let mode = resolve_merge_mode(root)
            .map(|resolved| resolved.mode)
            .map_err(|e| e.to_string());
        let queue_mode = matches!(mode, Ok(MergeMode::Queue));
        let route = if settings.as_ref().is_ok_and(|s: &Settings| s.enabled) {
            let floor = match crate::fleet_sync::offline_floor::offline_floor(root).knowledge {
                FloorKnowledge::Set(floor) => Some(floor),
                FloorKnowledge::NoStore | FloorKnowledge::Unknown(_) => None,
            };
            config::route(&RouteFacts {
                forge: crate::forge_cmd::detect_forge(Some(root)).as_str(),
                mode,
                rules: read_rules(&gh, root, &nwo, &default_branch),
                floor: floor.as_deref(),
                own_version: env!("CARGO_PKG_VERSION"),
                first_batch_aware: crate::install_compat::REQUIRES_DAEMON,
            })
        } else {
            Err("batching is off".to_string())
        };
        let forge = GhForge::new(&gh, "git", root, &nwo, &default_branch, queue_mode);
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
                passed: &passed,
                now: chrono::Utc::now(),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::parse_passed;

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
