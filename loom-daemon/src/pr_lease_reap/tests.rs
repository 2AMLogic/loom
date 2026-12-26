//! Tests for the timed-out run's PR-lease reap (#11931).

use super::*;
use std::os::unix::fs::PermissionsExt;

fn judge(pr: u64, sweep: &str) -> Held {
    Held {
        pr,
        role: "judge".into(),
        host: "host-a1b2c3d4".into(),
        sweep: sweep.into(),
    }
}

#[test]
fn a_held_line_round_trips_and_malformed_lines_drop() {
    let h = judge(77, "sweep-1");
    assert_eq!(Held::parse(&h.line()), Some(h.clone()));
    for bad in [
        "",
        "77 judge host",
        "77 builder host sweep",
        "x judge host sweep",
        "77 judge host sweep extra",
    ] {
        assert_eq!(Held::parse(bad), None, "{bad:?}");
    }
    let text = format!("{}\nnoise\n{}\n", h.line(), h.line());
    assert_eq!(parse_file(&text), vec![h], "duplicates and noise drop");
    // A step's Curator and Champion leases are reaped too (#11906).
    for role in ["curator", "champion"] {
        let step = Held {
            role: role.into(),
            ..judge(80, "step-x-80-1")
        };
        assert_eq!(Held::parse(&step.line()), Some(step));
    }
}

#[test]
fn claim_lists_a_lease_once_and_release_drops_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state/run.leases");
    let a = judge(77, "s1");
    let b = judge(78, "s1");
    record_in(&path, &a);
    record_in(&path, &a);
    record_in(&path, &b);
    let read = || parse_file(&std::fs::read_to_string(&path).unwrap());
    assert_eq!(read(), vec![a.clone(), b.clone()]);
    forget_in(&path, &a);
    assert_eq!(read(), vec![b]);
    // A field that would not round-trip is never written.
    let bad = Held {
        sweep: "two words".into(),
        ..judge(79, "x")
    };
    record_in(&path, &bad);
    assert_eq!(read().len(), 1);
}

#[test]
fn the_reaper_hands_the_child_its_file_clears_stale_ones_and_removes_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let stale = path_for(dir.path(), "role-judge-1");
    std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
    std::fs::write(&stale, judge(1, "old").line()).unwrap();
    let reaper = Reaper::plan(dir.path(), "role-judge-1");
    assert!(!stale.exists(), "an earlier run's file is cleared");
    let mut cmd = Command::new("true");
    reaper.apply(&mut cmd);
    let env: Vec<_> = cmd.get_envs().collect();
    assert!(env
        .iter()
        .any(|(k, v)| *k == LEASE_FILE_ENV && *v == Some(reaper.path().as_os_str())));
    record_in(reaper.path(), &judge(77, "s1"));
    let path = reaper.path().to_path_buf();
    assert!(path.exists());
    drop(reaper);
    assert!(!path.exists(), "the run's file goes with the run");
    // An item name never escapes the state directory.
    assert!(path_for(dir.path(), "../x/y").starts_with(dir.path().join(".loom/state")));
}

#[test]
fn reap_runs_the_reap_verb_once_per_listed_lease() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("argv");
    let bin = dir.path().join("fake-daemon");
    std::fs::write(&bin, format!("#!/bin/sh\necho \"$*\" >> '{}'\n", log.display())).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let reaper = Reaper::plan(dir.path(), "role-judge-2");
    // Nothing listed: nothing run.
    assert_eq!(reaper.reap(&bin, REASON_TIMEOUT, None, |_| {}), 0);
    assert!(!log.exists());
    record_in(reaper.path(), &judge(77, "s1"));
    record_in(reaper.path(), &judge(78, "s1"));
    let ok = reaper.reap(&bin, REASON_TIMEOUT, None, |cmd| {
        cmd.env("MARK", "1");
    });
    assert_eq!(ok, 2);
    let argv = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = argv.lines().collect();
    let root = dir.path().display();
    assert_eq!(
        lines,
        vec![
            format!(
                "lease pr reap 77 --role judge --host host-a1b2c3d4 --sweep-id s1 --reason \
                 timeout --workspace {root}"
            ),
            format!(
                "lease pr reap 78 --role judge --host host-a1b2c3d4 --sweep-id s1 --reason \
                 timeout --workspace {root}"
            ),
        ]
    );
}

/// #17033: the dead Champion merge step's own outcome rides its lease's reap
/// as `--outcome <word> [--gate <token>]`, after the reap's own `--reason`,
/// and on the `champion` lease alone — another role's record has no field
/// for it. A step that named no gate passes no `--gate`.
#[test]
fn a_reap_carries_the_dead_champion_step_outcome_on_its_champion_lease_alone() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("argv");
    let bin = dir.path().join("fake-daemon");
    std::fs::write(&bin, format!("#!/bin/sh\necho \"$*\" >> '{}'\n", log.display())).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let reaper = Reaper::plan(dir.path(), "step-champion_merge-77-1");
    let champion = |pr: u64, sweep: &str| Held {
        role: "champion".into(),
        ..judge(pr, sweep)
    };
    record_in(reaper.path(), &champion(77, "s1"));
    record_in(reaper.path(), &champion(78, "s1"));
    record_in(reaper.path(), &champion(77, "s2"));
    record_in(reaper.path(), &judge(77, "s1"));
    let typed = |word: &str, gate: Option<&str>| TypedOutcome {
        pr: 77,
        sweep: "s1".into(),
        word: word.into(),
        gate: gate.map(str::to_string),
    };
    assert_eq!(
        reaper.reap(&bin, "exited", Some(&typed("skipped", Some("guard_refused"))), |_| {}),
        4
    );
    let root = dir.path().display();
    let argv = |log: &Path| -> Vec<String> {
        std::fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    };
    assert_eq!(
        argv(&log),
        vec![
            format!(
                "lease pr reap 77 --role champion --host host-a1b2c3d4 --sweep-id s1 --reason \
                 exited --outcome skipped --gate guard_refused --workspace {root}"
            ),
            format!(
                "lease pr reap 78 --role champion --host host-a1b2c3d4 --sweep-id s1 --reason \
                 exited --workspace {root}"
            ),
            format!(
                "lease pr reap 77 --role champion --host host-a1b2c3d4 --sweep-id s2 --reason \
                 exited --workspace {root}"
            ),
            format!(
                "lease pr reap 77 --role judge --host host-a1b2c3d4 --sweep-id s1 --reason \
                 exited --workspace {root}"
            ),
        ]
    );
    std::fs::remove_file(&log).unwrap();
    assert_eq!(reaper.reap(&bin, "timeout", Some(&typed("held", None)), |_| {}), 4);
    assert!(
        argv(&log)[0].contains(
            "lease pr reap 77 --role champion --host host-a1b2c3d4 --sweep-id s1 --reason \
             timeout --outcome held --workspace "
        ),
        "{:?}",
        argv(&log)
    );
    assert!(
        argv(&log).iter().all(|line| !line.contains("--gate")),
        "a step that named no gate passes none: {:?}",
        argv(&log)
    );
}

#[test]
fn a_failing_reap_is_not_counted() {
    let dir = tempfile::tempdir().unwrap();
    let reaper = Reaper::plan(dir.path(), "role-judge-3");
    record_in(reaper.path(), &judge(77, "s1"));
    assert_eq!(reaper.reap(Path::new("/bin/false"), REASON_TIMEOUT, None, |_| {}), 0);
    assert_eq!(reaper.reap(&dir.path().join("missing"), REASON_TIMEOUT, None, |_| {}), 0);
}

/// The deadline takes the reap child's whole process group, so a `gh` it
/// forked does not outlive it (#15580).
#[cfg(unix)]
#[test]
fn a_reap_past_its_deadline_takes_its_grandchild_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("grandchild.pid");
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        &crate::exec_test_support::hung_with_grandchild(&pidfile),
    ])
    .stdin(Stdio::null());
    assert!(!run_bounded(cmd, Duration::from_millis(600)));
    assert!(
        !crate::exec_test_support::grandchild_outlived(&pidfile),
        "the reap child's grandchild outlived the deadline"
    );
}

// ---- a deferred lease comment (#17576) -------------------------------------

/// The deferred record is one line for one `(PR, role)`, read back only for
/// that pair, and lives beside the step's lease file, which a session
/// inherits.
#[test]
fn a_deferred_record_names_its_pr_and_role_and_lives_beside_the_lease_file() {
    assert_eq!(parse_deferred("pr=77 role=judge\n"), Some((77, "judge")));
    for bad in [
        "",
        "pr=77",
        "pr=x role=judge",
        "role=judge pr=77",
        "pr=77 role=",
        "pr=77 role=judge extra",
    ] {
        assert_eq!(parse_deferred(bad), None, "{bad:?}");
    }
    let dir = tempfile::tempdir().unwrap();
    let sweep = "step-judge-77-1760000000";
    let lease_file = path_for(dir.path(), sweep);
    assert_eq!(deferred_path_for(dir.path(), sweep), lease_file.with_extension("deferred"));
    assert!(!deferred_for(Some(&lease_file), 77, "judge"), "no record yet");
    mark_deferred(dir.path(), sweep, 77, "judge").unwrap();
    assert!(deferred_for(Some(&lease_file), 77, "judge"));
    assert!(!deferred_for(Some(&lease_file), 78, "judge"), "another PR");
    assert!(!deferred_for(Some(&lease_file), 77, "doctor"), "another role");
    assert!(!deferred_for(None, 77, "judge"), "no daemon-launched step");
    clear_deferred_at(&lease_file);
    assert!(!deferred_for(Some(&lease_file), 77, "judge"), "spent by the session");

    mark_deferred(dir.path(), sweep, 77, "judge").unwrap();
    clear_deferred(dir.path(), sweep);
    assert!(!deferred_for(Some(&lease_file), 77, "judge"), "cleared by the daemon");
    clear_deferred(dir.path(), sweep);
}
