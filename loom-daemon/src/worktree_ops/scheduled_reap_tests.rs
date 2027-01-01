//! Exercise the production scheduled worktree pass against local Git and the
//! hygiene fixture's forge. No dispatch, host data or network required.

use super::*;
use crate::env_test_support::EnvGuard;
use crate::observability::ops::capture;
use crate::test_git_helpers::{git_out, run as git};
use crate::worktree_reaper::{
    log_report, reap_worktrees_only, WorktreeReaperConfig, WORKTREE_REAPER_IDLE_OPEN_ENV,
};
use chrono::{Duration, Utc};
use serde_json::{json, Value};
use std::fs;

struct Host {
    fixture: Fixture,
    trees: PathBuf,
    head: String,
    finished: String,
    _env: EnvGuard,
}

impl Host {
    fn new() -> Self {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let tree_root = fixture
            .env
            .tmp
            .path()
            .canonicalize()
            .unwrap()
            .join("worktrees");
        let env = EnvGuard::set("LOOM_WORKTREE_ROOT", &tree_root)
            .and_set(WORKTREE_REAPER_IDLE_OPEN_ENV, Some("0".as_ref()))
            .and_set(crate::worktree_activity::ACTIVITY_WINDOW_ENV, Some("0".as_ref()))
            .and_set(MEMO_ENV, Some("1".as_ref()))
            .and_set("LOOM_GH_BIN", Some(fixture.forge.gh.as_os_str()));
        let trees = crate::worktree_root::worktree_root(root);
        git(root, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        fs::write(root.join(".gitignore"), ".loom-managed\nrun.out\n").unwrap();
        fs::write(root.join("tracked"), b"original").unwrap();
        git(root, &["add", ".gitignore", "tracked"]);
        git(root, &["commit", "-qm", "base"]);
        let remote = fixture.env.tmp.path().join("published.git");
        git(root, &["init", "--bare", remote.to_str().unwrap()]);
        // The fake forge owns origin's canonical identity. Git publishes
        // through the same remote to a local bare repository.
        git(
            root,
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                remote.to_str().unwrap(),
            ],
        );
        git(root, &["push", "origin", "main"]);
        let head = git(root, &["rev-parse", "HEAD"]);
        let finished = (Utc::now() - Duration::days(31)).to_rfc3339();
        Self {
            fixture,
            trees,
            head,
            finished,
            _env: env,
        }
    }

    fn tree(&self, name: &str, branch: Option<&str>) -> PathBuf {
        let path = self.trees.join(name);
        let mut args = vec!["worktree", "add", "-q"];
        if let Some(branch) = branch {
            args.extend(["-b", branch]);
        } else {
            args.push("--detach");
        }
        args.extend([path.to_str().unwrap(), "main"]);
        git(&self.fixture.root, &args);
        fs::write(path.join(".loom-managed"), b"managed").unwrap();
        fs::write(path.join("run.out"), vec![0; 4096]).unwrap();
        path
    }

    fn pull(&self, n: u32, branch: &str, merged: bool) -> Value {
        json!({
            "number": n, "state": "closed", "closed_at": self.finished,
            "merged_at": merged.then_some(&self.finished),
            "head": {"ref":branch, "sha":self.head, "repo":{"full_name":REPO}},
            "base": {"repo":{"id":7, "full_name":REPO}}
        })
    }

    fn issue(&self, n: u32, rows: Value) {
        self.fixture
            .forge
            .set(&format!("issue-{n}"), &issue_body(n, "closed"));
        self.fixture
            .forge
            .set(&format!("branch-{n}"), &rows.to_string());
    }

    fn by_number(&self, n: u32, row: &Value) {
        let branch = row["head"]["ref"].as_str().unwrap().replace('/', "%2F");
        self.fixture
            .forge
            .set(&format!("list-{branch}"), &json!([row]).to_string());
        self.fixture
            .forge
            .set(&format!("pull-{n}"), &row.to_string());
    }

    fn pass(&self) -> (Vec<(log::Level, String)>, capture::Captured) {
        capture::capture(|| {
            crate::test_log_capture::capture_logs(|| {
                let report =
                    reap_worktrees_only(&self.fixture.root, &WorktreeReaperConfig::default());
                log_report(&self.fixture.root, &report, 0);
            })
        })
    }
}

#[test]
#[serial(loom_config_env)]
fn scheduled_pass_removes_finished_prs_and_accounts_for_each_registered_tree_once() {
    remove_and_measure();
}

#[serial]
fn remove_and_measure() {
    let host = Host::new();
    let root = &host.fixture.root;
    let mut expected = std::collections::BTreeMap::new();
    let merged_at = (Utc::now() - Duration::minutes(11)).to_rfc3339();

    // Both layouts and both terminal states. A detached review tree shares a
    // published tip but has no local branch for the old reachability probe.
    for (name, branch, pr, merged) in [
        ("issue-11", Some("feature/issue-11"), 101, true),
        ("issue-12", Some("feature/issue-12"), 102, false),
        ("pr-103", Some("release/fixture"), 103, true),
        ("pr-104", None, 104, false),
    ] {
        let path = host.tree(name, branch);
        let mut row = host.pull(pr, branch.unwrap_or("review"), merged);
        if merged {
            row["merged_at"] = json!(merged_at);
            row["closed_at"] = json!(merged_at);
        }
        match name.strip_prefix("issue-") {
            Some(issue) => host.issue(issue.parse().unwrap(), json!([row])),
            None => host.by_number(pr, &row),
        }
        if branch.is_none() {
            assert!(clean::current_branch(&path).is_none());
            assert!(clean::branch_reachable_from_remotes(&path, "HEAD"));
        }
        // Known files, independent of the reaper's recursive size helper.
        let bytes: u64 = [".git", ".gitignore", ".loom-managed", "run.out", "tracked"]
            .iter()
            .map(|name| fs::metadata(path.join(name)).unwrap().len())
            .sum();
        expected.insert(name, (pr, if merged { "merged" } else { "closed_unmerged" }, bytes));
    }

    let open = host.tree("pr-105", Some("review-open"));
    let mut row = host.pull(105, "review-open", false);
    row["state"] = json!("open");
    row["closed_at"] = Value::Null;
    host.by_number(105, &row);
    let (logs, captured) = host.pass();
    assert!(
        !host.trees.join("pr-104").exists(),
        "a detached review HEAD contained by the published remote was kept: {logs:?}"
    );
    let registrations = clean::registered_worktree_paths(root).unwrap();
    assert!(registrations.contains(&open));
    let removals: Vec<_> = captured
        .spans
        .iter()
        .filter(|s| s.name.as_str() == "reaper.removal")
        .collect();
    assert_eq!(removals.len(), 4, "{logs:?}");
    let mut seen = std::collections::BTreeSet::new();
    for s in removals {
        let span = s.clone().bounded();
        let name = &span.attributes["loom.reaper.removal.name"];
        assert!(seen.insert(name.clone()), "duplicate removal of {name}");
        let (pr, state, bytes) = expected[name.as_str()];
        assert_eq!(span.attributes["loom.pr_number"], pr.to_string());
        assert_eq!(span.attributes["loom.reaper.removal.pr_state"], state);
        assert_eq!(span.attributes["loom.reaper.removal.bytes"], bytes.to_string());
        let finished_at = if state == "merged" {
            &merged_at
        } else {
            &host.finished
        };
        assert_eq!(
            span.attributes["loom.reaper.removal.age_secs"],
            (span.ended_at - finished_at.parse::<chrono::DateTime<Utc>>().unwrap())
                .num_seconds()
                .to_string()
        );
        assert!(!host.trees.join(name).exists());
        assert!(!registrations.contains(&host.trees.join(name)));
    }
    for (prefix, class) in [("issue-", "issue"), ("pr-", "pr")] {
        let sum: u64 = expected
            .iter()
            .filter(|(name, _)| name.starts_with(prefix))
            .map(|(_, (_, _, b))| b)
            .sum();
        assert!(captured.spans.iter().any(|span| {
            let attrs = &span.attributes;
            span.name.as_str() == "reaper.pass"
                && attrs["loom.reaper.phase"] == "reap"
                && attrs["loom.reaper.class"] == class
                && attrs["loom.reaper.removed"] == "2"
                && attrs["loom.reaper.bytes"] == sum.to_string()
        }));
    }
    assert!(clean::local_branch_tip(root, "feature/issue-11").is_none());
    assert!(clean::local_branch_tip(root, "feature/issue-12").is_none());
    assert_eq!(clean::local_branch_tip(root, "release/fixture").as_ref(), Some(&host.head));
    let calls = host.fixture.forge.calls();
    assert_eq!(
        calls.iter().filter(|s| s.contains("/pulls/105")).count(),
        1,
        "one discovery read across both phases"
    );
    assert!(logs
        .iter()
        .any(|(_, s)| s.contains("preserving pr-105: PR still open")));
    let (_, repeat) = host.pass();
    assert!(repeat
        .spans
        .iter()
        .all(|s| s.name.as_str() != "reaper.removal"));
}

#[test]
#[serial(loom_config_env)]
fn scheduled_pass_preserves_dirty_live_reused_reopened_and_unconfirmed_work() {
    preserve_and_report();
}

#[serial]
fn preserve_and_report() {
    let host = Host::new();
    let root = &host.fixture.root;
    let mut trees = Vec::new();
    for n in 21..=29 {
        let branch = format!("feature/issue-{n}");
        let name = format!("issue-{n}");
        let path = host.tree(&name, Some(&branch));
        let row = host.pull(100 + n, &branch, true);
        let mut rows = json!([row]);
        match n {
            21 => fs::write(path.join("tracked"), "unsaved").unwrap(),
            22 => fs::write(path.join("notes"), "untracked").unwrap(),
            23 => fs::create_dir_all(root.join(".loom/locks/issue-23")).unwrap(),
            24 => {
                git(&path, &["commit", "--allow-empty", "-qm", "local only"]);
            }
            25 => {
                let mut open = row;
                open["number"] = json!(225);
                open["state"] = json!("open");
                open["merged_at"] = Value::Null;
                rows.as_array_mut().unwrap().push(open);
            }
            26 => {
                rows[0]["merged_at"] = Value::Null;
                let mut reopened = rows.clone();
                reopened[0]["state"] = json!("open");
                reopened[0]["closed_at"] = Value::Null;
                host.fixture
                    .forge
                    .set("branch-26.next", &reopened.to_string());
            }
            27 => {
                let claim = root.join(".loom/claims/issue-27.lock");
                fs::create_dir_all(&claim).unwrap();
                let now = Utc::now();
                fs::write(claim.join("claim.json"), json!({
                    "claimed_at": now.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                    "expires_at": (now + Duration::minutes(5)).format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                }).to_string()).unwrap();
            }
            28 => {
                rows = json!([]);
                host.fixture
                    .forge
                    .set("branch-28.next", &json!([row]).to_string());
            }
            29 => {
                rows[0]["state"] = json!("open");
                rows[0]["closed_at"] = Value::Null;
                rows[0]["merged_at"] = Value::Null;
            }
            _ => unreachable!(),
        }
        host.issue(n, rows);
        if n == 28 {
            let mut issue: Value = serde_json::from_str(&issue_body(n, "closed")).unwrap();
            issue["closed_at"] = json!(host.finished);
            host.fixture.forge.set("issue-28", &issue.to_string());
        }
        trees.push((path, branch));
    }
    for n in 201..=209 {
        let name = format!("pr-{n}");
        let branch = format!("review-{n}");
        let path = host.tree(&name, Some(&branch));
        let mut row = host.pull(n, &branch, false);
        match n {
            201 => row["closed_at"] = json!(Utc::now().to_rfc3339()),
            202 => row["state"] = json!("unknown"),
            203 => {
                let mut reopened = row.clone();
                reopened["state"] = json!("open");
                host.fixture
                    .forge
                    .set("pull-203.next", &reopened.to_string());
            }
            204 => {
                git(
                    root,
                    &[
                        "worktree",
                        "lock",
                        "--reason",
                        "operator",
                        path.to_str().unwrap(),
                    ],
                );
            }
            205 => {
                row["merged_at"] = json!(host.finished);
                git(&path, &["commit", "--allow-empty", "-qm", "unpushed review"]);
            }
            206 => fs::write(path.join("notes"), "keep").unwrap(),
            207 => row["head"]["ref"] = json!("unrelated-branch"),
            208 => {}
            209 => row["merged_at"] = json!(Utc::now().to_rfc3339()),
            _ => unreachable!(),
        }
        host.by_number(n, &row);
        if n == 208 {
            let mut opened = row.clone();
            opened["number"] = json!(308);
            opened["state"] = json!("open");
            opened["closed_at"] = Value::Null;
            host.fixture
                .forge
                .set("list-review-208", &json!([opened, row]).to_string());
        }
        trees.push((path, branch));
    }
    let (logs, captured) = host.pass();
    for (path, branch) in &trees {
        assert!(path.is_dir(), "lost {branch}: {logs:?}");
        assert!(clean::registered_worktree_paths(root)
            .unwrap()
            .contains(path));
        assert_eq!(git(path, &["symbolic-ref", "--short", "HEAD"]), *branch);
    }
    assert_eq!(fs::read_to_string(host.trees.join("issue-21/tracked")).unwrap(), "unsaved");
    assert_eq!(fs::read_to_string(host.trees.join("issue-22/notes")).unwrap(), "untracked");
    assert!(!git_out(root, &["rev-parse", "--verify", "refs/stash"])
        .status
        .success());
    for (name, why) in [
        ("issue-21", "uncommitted"),
        ("issue-22", "untracked"),
        ("issue-23", "claim-lock"),
        ("issue-24", "head"),
        ("issue-25", "open"),
        ("issue-26", "open"),
        ("issue-27", "live claim"),
        ("issue-28", "no PR"),
        ("issue-29", "PR still open"),
        ("pr-201", "grace"),
        ("pr-202", "unknown"),
        ("pr-203", "fresh read"),
        ("pr-205", "head"),
        ("pr-206", "uncommitted"),
        ("pr-207", "head branch"),
        ("pr-208", "reused"),
        ("pr-209", "grace"),
    ] {
        assert!(
            logs.iter()
                .any(|(_, s)| s.contains(&format!("preserving {name}:")) && s.contains(why)),
            "{name}: {logs:?}"
        );
    }
    assert!(captured
        .spans
        .iter()
        .all(|s| s.name.as_str() != "reaper.removal"));
    assert!(
        captured
            .spans
            .iter()
            .any(|s| s.name.as_str() == "reaper.pass" && s.attributes["loom.reaper.failed"] == "1"),
        "{logs:?}"
    );
}

#[test]
#[serial(loom_config_env)]
fn discovery_memo_off_still_confirms_before_removing_a_finished_pr() {
    check_without_memo();
}

#[serial]
fn check_without_memo() {
    let host = Host::new();
    let _memo = EnvGuard::set(MEMO_ENV, "0");
    let eligible = host.tree("issue-31", Some("feature/issue-31"));
    host.issue(31, json!([host.pull(301, "feature/issue-31", true)]));
    let fork = host.tree("pr-303", Some("fork-topic"));
    let mut fork_pr = host.pull(303, "fork-topic", true);
    fork_pr["head"]["repo"]["full_name"] = json!("forker/w6-app");
    host.by_number(303, &fork_pr);
    host.fixture
        .forge
        .set("fork-fork-topic", &json!([fork_pr]).to_string());
    host.fixture.forge.set("list-fork-topic", "[]");
    let review = host.tree("pr-302", None);
    let mut row = host.pull(302, "topic", false);
    host.by_number(302, &row);
    row["state"] = json!("open");
    row["closed_at"] = Value::Null;
    host.fixture.forge.set("pull-302.next", &row.to_string());
    let (logs, spans) = host.pass();
    assert!(!eligible.exists(), "{logs:?}");
    assert!(!fork.exists(), "{logs:?}");
    assert!(review.exists(), "{logs:?}");
    assert_eq!(
        spans
            .spans
            .iter()
            .filter(|s| s.name.as_str() == "reaper.removal")
            .count(),
        2
    );
}
