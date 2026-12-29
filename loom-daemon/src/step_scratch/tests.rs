use super::*;
use crate::forge_etag_store::set_test_tmpdir;
use crate::run_target_dir::sweep_end::{self, DirKind, Reclaimed, SweepEndProbes};
use crate::target_orphan_reclaim::{self as orphan, AgeGates, NameMatcher, RootScope, ScanRoot};

/// A checkout one level inside a tempdir, so the scratch root beside it is too.
/// The host's temp base is a sibling of the checkout, so the fixture is not
/// inside it.
fn checkout() -> (Checkout, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let root = base.join("repo");
    std::fs::create_dir_all(root.join(".loom")).unwrap();
    std::fs::create_dir(base.join("host-tmp")).unwrap();
    set_test_tmpdir(Some(base.join("host-tmp")));
    (Checkout(tmp), root)
}

/// The tempdir, plus removal of the links this test's dirs left outside it.
struct Checkout(tempfile::TempDir);

impl Drop for Checkout {
    fn drop(&mut self) {
        set_test_tmpdir(None);
        let Ok(mine) = self.0.path().canonicalize() else {
            return;
        };
        for link in std::fs::read_dir(LINK_BASE).into_iter().flatten().flatten() {
            if std::fs::read_link(link.path()).is_ok_and(|to| to.starts_with(&mine)) {
                let _ = std::fs::remove_file(link.path());
            }
        }
    }
}

fn dead_pid() -> u32 {
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

/// A step dir left by `owner`, holding one 100-byte file, with an identity
/// that reads as gone even if the number is reused.
fn step_dir(repo: &Path, owner: u32, stamp: i64) -> PathBuf {
    let tmp = provision(repo, owner, stamp).unwrap();
    std::fs::write(tmp.join("scratch.bin"), [0; 100]).unwrap();
    let dir = tmp.canonicalize().unwrap().parent().unwrap().to_path_buf();
    if owner != std::process::id() {
        std::fs::write(dir.join(owner::OWNER_START_FILE), "exited\n").unwrap();
    }
    dir
}

#[test]
fn the_root_sits_beside_the_main_checkout_even_from_a_worktree() {
    let expected = Some(PathBuf::from("/srv/code/.loom-step-tmp/app"));
    assert_eq!(root_for(Path::new("/srv/code/app")), expected);
    assert_eq!(root_for(Path::new("/srv/code/app/.loom/worktrees/issue-7")), expected);
    assert_eq!(root_for(Path::new("/app")), None, "directly under /");
    assert!(is_step_dir_name("12-34"));
    for other in ["12", "12-", "-34", "a-1", "12-34-5"] {
        assert!(!is_step_dir_name(other), "{other}");
    }
}

#[test]
fn a_checkout_directly_in_a_temp_dir_gets_no_root() {
    use std::os::unix::fs::PermissionsExt;
    let (_tmp, repo) = checkout();
    let shared = repo.parent().unwrap().join("shared");
    std::fs::create_dir_all(shared.join("app/.loom")).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();
    assert_eq!(root_for(&shared.join("app")), None);
    assert!(provision(&shared.join("app"), 4242, 7).is_err());
    assert!(!shared.join(ROOT_NAME).exists());
}

#[test]
fn a_checkout_anywhere_inside_the_hosts_temp_base_gets_no_root() {
    let (_tmp, repo) = checkout();
    let throwaway = repo.parent().unwrap().join("host-tmp/tmp.abc/app");
    std::fs::create_dir_all(throwaway.join(".loom")).unwrap();
    assert_eq!(root_for(&throwaway), None);
    assert!(provision(&throwaway, 4242, 7).is_err());
    assert!(!throwaway.parent().unwrap().join(ROOT_NAME).exists());
}

#[test]
fn links_are_pruned_only_from_a_private_directory() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("links");
    std::fs::create_dir(&base).unwrap();
    let link = base.join("dangling");
    std::os::unix::fs::symlink(tmp.path().join("gone"), &link).unwrap();
    let mode = |m| std::fs::set_permissions(&base, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o755);
    prune_dangling_links_in(&base);
    assert!(std::fs::symlink_metadata(&link).is_ok(), "others can enter: left alone");
    mode(0o700);
    prune_dangling_links_in(&base);
    assert!(std::fs::symlink_metadata(&link).is_err());
}

#[test]
fn a_link_left_without_its_dir_is_pruned() {
    let (_tmp, repo) = checkout();
    let gone = step_dir(&repo, dead_pid(), 1);
    let kept = step_dir(&repo, dead_pid(), 2);
    std::fs::remove_dir_all(&gone).unwrap();
    prune_dangling_links();
    assert!(std::fs::symlink_metadata(link_for(&gone)).is_err());
    assert!(link_for(&kept).exists());
}

#[test]
fn a_symlinked_spelling_of_the_checkout_names_the_same_root() {
    let (_tmp, repo) = checkout();
    let elsewhere = tempfile::tempdir().unwrap();
    let link = elsewhere.path().join("link");
    std::os::unix::fs::symlink(&repo, &link).unwrap();
    assert_eq!(root_for(&link), root_for(&repo));
}

#[test]
fn a_provisioned_dir_is_marked_above_the_tmpdir_and_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let (_tmp, repo) = checkout();
    let tmp = provision(&repo, 4242, 7).unwrap();
    let dir = &root_for(&repo).unwrap().join("4242-7");
    assert_eq!(tmp, link_for(dir));
    // Short enough for yosys's `abc` pass (#13935), and on the checkout's volume.
    assert!(tmp.as_os_str().len() <= 35, "{}", tmp.display());
    assert_eq!(tmp.canonicalize().unwrap(), dir.join("t"));
    assert_eq!(crate::run_target_dir::owner_pid(dir), Some(4242));
    assert_eq!(std::fs::metadata(dir).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(dirs_owned_by(&repo, 4242), std::slice::from_ref(dir));
    assert!(dirs_owned_by(&repo, 4243).is_empty());
    assert_eq!(provision(&repo, 4242, 7).unwrap(), tmp, "a re-entry reuses it");
    let other = provision(&repo, 1, 7).unwrap();
    assert_ne!(other, tmp, "another owner gets another dir");
    unlink(dir);
    assert!(std::fs::symlink_metadata(&tmp).is_err());
    assert!(other.exists(), "only its own link");
}

#[test]
fn a_directory_that_is_not_a_loom_workspace_gets_none() {
    let (_tmp, repo) = checkout();
    let plain = repo.parent().unwrap().join("plain");
    std::fs::create_dir(&plain).unwrap();
    assert!(provision(&plain, 4242, 7).is_err());
    assert!(!repo.parent().unwrap().join(ROOT_NAME).exists());
}

#[test]
fn an_unusable_root_leaves_the_host_tmpdir() {
    let (_tmp, repo) = checkout();
    let elsewhere = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), repo.parent().unwrap().join(ROOT_NAME)).unwrap();
    assert!(provision(&repo, 4242, 7).is_err(), "a symlinked root is refused");
    assert!(std::fs::read_dir(elsewhere.path())
        .unwrap()
        .next()
        .is_none());

    let mut command = Command::new("true");
    let mut log = Vec::new();
    apply(&mut command, &repo, &mut log);
    assert_eq!(command.get_envs().count(), 0);
    assert!(String::from_utf8(log)
        .unwrap()
        .contains("LOOM_STEP_TMPDIR unset"));
}

#[test]
fn only_the_steps_own_tmpdir_is_swapped_for_the_hosts() {
    let host = Some("/var/host");
    assert_eq!(effective_tmpdir(Some("/s/t"), Some("/s/t"), host), host);
    assert_eq!(effective_tmpdir(Some("/mine"), Some("/s/t"), host), Some("/mine"));
    assert_eq!(effective_tmpdir(Some("/mine"), None, host), Some("/mine"));
    assert_eq!(effective_tmpdir(None, Some("/s/t"), host), None);
}

#[test]
fn removal_is_on_unless_the_config_or_env_turns_it_off() {
    let off = serde_json::json!({ "stepScratch": { "removeAtStepEnd": false } });
    assert!(removal_enabled_from(None, &Value::Null));
    assert!(!removal_enabled_from(None, &off));
    assert!(removal_enabled_from(Some("1"), &off), "env outranks config");
    assert!(!removal_enabled_from(Some("0"), &Value::Null));
}

/// Success, failure, timeout and cancel all reach the one sweep-end pass.
#[test]
fn the_step_end_pass_removes_the_scratch_and_reports_its_bytes() {
    let (_tmp, repo) = checkout();
    let dead = dead_pid();
    let dir = step_dir(&repo, dead, 1);
    let pass = sweep_end::reclaim_at_sweep_end(&repo, "step-builder-1-1", dead, None)
        .expect("a dir to reclaim");
    let bytes = pass
        .reclaimed_within(std::time::Duration::from_secs(60))
        .expect("a report");
    assert!(bytes.scratch_bytes.is_some_and(|b| b >= 100), "{bytes:?}");
    assert_eq!(bytes.run_target_bytes, None);
    pass.join().unwrap();
    assert!(!dir.exists());
    assert!(std::fs::symlink_metadata(link_for(&dir)).is_err(), "the link goes too");
}

#[test]
fn the_opt_out_keeps_the_scratch_at_step_end() {
    let (_tmp, repo) = checkout();
    std::fs::write(repo.join(".loom/config.json"), r#"{"stepScratch":{"removeAtStepEnd":false}}"#)
        .unwrap();
    let dead = dead_pid();
    let dir = step_dir(&repo, dead, 1);
    assert!(sweep_end::reclaim_at_sweep_end(&repo, "step-builder-1-1", dead, None).is_none());
    assert!(dir.join("t/scratch.bin").exists());
}

#[test]
fn the_scratch_is_kept_while_the_group_lives_or_a_file_is_held() {
    let (_tmp, repo) = checkout();
    let dir = step_dir(&repo, dead_pid(), 1);
    let pass = |group: bool, held: Option<bool>| {
        let probes = SweepEndProbes {
            group_alive: &|_| group,
            owner_alive: &|_| false,
            identity: &|_| None,
            open_handles: &|_| held,
            remove: &owner::remove_marker_last,
        };
        let (sender, report) = std::sync::mpsc::channel();
        sweep_end::reclaim_all(
            "step-builder-1-1",
            &[(DirKind::Scratch, dir.clone())],
            Some(777),
            &probes,
            &sender,
        );
        report.recv().unwrap()
    };
    assert_eq!(pass(true, Some(false)), Reclaimed::default());
    assert_eq!(pass(false, Some(true)), Reclaimed::default());
    assert_eq!(pass(false, None), Reclaimed::default());
    assert!(dir.join("t/scratch.bin").exists());
    assert!(pass(false, Some(false)).scratch_bytes.is_some());
    assert!(!dir.exists());
}

/// A real open file under the dir, found by the production probe.
#[cfg(target_os = "linux")]
#[test]
fn a_file_held_open_keeps_the_scratch() {
    let (_tmp, repo) = checkout();
    let dead = dead_pid();
    let dir = step_dir(&repo, dead, 1);
    // Another process: the probe leaves out the caller's own.
    let mut holder = std::process::Command::new("sleep")
        .arg("120")
        .stdin(std::fs::File::open(dir.join("t/scratch.bin")).unwrap())
        .spawn()
        .unwrap();
    sweep_end::reclaim_at_sweep_end(&repo, "step-builder-1-1", dead, None)
        .unwrap()
        .join()
        .unwrap();
    let kept = dir.join("t/scratch.bin").exists();
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(kept);
}

fn orphan_pass(repo: &Path, keep_until_max_age: bool) -> orphan::TargetOrphanReport {
    let roots = [ScanRoot {
        dir: root_for(repo).unwrap(),
        matcher: NameMatcher::StepScratch { keep_until_max_age },
        scope: RootScope::StepScratch,
    }];
    let live = std::collections::HashSet::new();
    let probes = orphan::Probes {
        open_handles: &|_| Some(false),
        owner_alive: &crate::live_claim::pid_is_live_process,
        owner_identity: &owner::process_start_token,
        live_issues: &live,
        protected: &[],
        euid: orphan::current_euid(),
    };
    let ages = AgeGates {
        max_age_secs: 3 * 3600,
        dead_owner_grace_secs: 60,
    };
    let later = chrono::Utc::now() + chrono::Duration::seconds(120);
    orphan::run_with(repo, &roots, later, ages, false, &probes)
}

#[test]
fn a_later_pass_removes_only_a_marked_dead_owners_dir() {
    let (_tmp, repo) = checkout();
    let dead = step_dir(&repo, dead_pid(), 1);
    let live = step_dir(&repo, std::process::id(), 2);
    let root = root_for(&repo).unwrap();
    let unmarked = root.join("5-5");
    std::fs::create_dir(&unmarked).unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join(OWNER_FILE), "999999999\n").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("6-6")).unwrap();
    // A link inside a removed dir is removed, not followed.
    std::os::unix::fs::symlink(outside.path(), dead.join("t/link")).unwrap();

    let report = orphan_pass(&repo, false);
    assert_eq!(report.removed.len(), 1, "{report:?}");
    assert!(!dead.exists());
    assert!(std::fs::symlink_metadata(link_for(&dead)).is_err(), "the link goes too");
    assert!(live.join("t/scratch.bin").exists());
    assert!(unmarked.exists(), "no marker: not Loom's to remove");
    assert!(outside.path().join(OWNER_FILE).exists());
}

#[test]
fn an_opted_out_workspace_waits_the_max_age_in_the_later_pass() {
    let (_tmp, repo) = checkout();
    let dir = step_dir(&repo, dead_pid(), 1);
    assert!(orphan_pass(&repo, true).removed.is_empty());
    assert!(dir.exists());
    assert_eq!(orphan_pass(&repo, false).removed.len(), 1);
}

#[test]
fn a_symlinked_scratch_root_is_not_scanned() {
    let (_tmp, repo) = checkout();
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(elsewhere.path().join("repo/1-1")).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), repo.parent().unwrap().join(ROOT_NAME)).unwrap();
    let report = orphan_pass(&repo, false);
    assert_eq!(report.refused_roots.len(), 1, "{report:?}");
    assert!(dirs_owned_by(&repo, 1).is_empty());
}
