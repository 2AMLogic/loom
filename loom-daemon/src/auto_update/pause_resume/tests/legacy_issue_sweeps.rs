//! #17746: an `Issue` sweep paused by a binary that still started `Issue`
//! sweeps itself is requeued by the H5 of one that does not, never resumed.
//! The writer is recognised by the manifest field, not by its version.

use super::integration::{lock_file, paused_on_disk};
use super::*;
use crate::auto_update::pause_resume::test_support::{
    arm_for, executable, gh_calls, real_registry, RegistryHost,
};
use crate::step_role::StepRole;
use crate::sweep_registry::test_support;
use crate::types::SweepKind;

/// A release with #17567 but without #17746, which a build of `main` also
/// reports until the next release.
const V_0_20_174: &str = "0.20.174";

/// Write `m` as a pre-change binary wrote it: no `issue_sweeps_attended`,
/// whatever its version says.
fn pre_change(plan: &ResumePlan, m: &PauseManifest, version: &str) {
    let mut v = serde_json::to_value(m).unwrap();
    v.as_object_mut().unwrap().remove("issue_sweeps_attended");
    v["written_by"]["version"] = serde_json::json!(version);
    v["roll"]["from_version"] = serde_json::json!(version);
    std::fs::create_dir_all(plan.manifest_path.parent().unwrap()).unwrap();
    std::fs::write(&plan.manifest_path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    assert!(!std::fs::read_to_string(&plan.manifest_path)
        .unwrap()
        .contains("issue_sweeps_attended"));
}

fn legacy_requeues(host: &FakeHost, id: &str) -> Vec<String> {
    host.called(&format!("requeue {id} {REASON_LEGACY_ISSUE_SWEEP} "))
}

/// AC: an `Issue` item from a pre-change manifest is requeued through the
/// forge, and neither resumed (no lease refresh, check or launch) nor handed
/// to restart recovery.
#[test]
fn a_legacy_issue_sweep_is_requeued_never_resumed_or_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let plan = plan(dir.path());
    pre_change(
        &plan,
        &manifest("rp-legacy", Phase::Paused, vec![sweep(dir.path(), "s-1", 1)]),
        "0.20.173",
    );
    let host = Arc::new(FakeHost::default());

    let status = finished(run_h5(host.clone(), &plan));

    assert_eq!((status.resumed, status.recovered, status.completed), (0, 0, 0));
    assert_eq!(
        status.requeued_by_reason,
        BTreeMap::from([(REASON_LEGACY_ISSUE_SWEEP.to_string(), 1)])
    );
    assert_eq!(
        legacy_requeues(&host, "s-1"),
        vec![format!(
            "requeue s-1 {REASON_LEGACY_ISSUE_SWEEP} forge=true"
        )]
    );
    for untouched in ["launch ", "check ", "lease ", "recover "] {
        assert!(host.called(untouched).is_empty(), "{untouched}: {:?}", host.calls());
    }
    let done = archived(&plan, "rp-legacy");
    assert_eq!(done.phase, Phase::Resumed, "nothing is stale: the manifest is finished");
    assert!(!done.issue_sweeps_attended, "the archive keeps what the writer said");
    let it = item(&done, "s-1");
    assert_eq!(
        (it.status.clone(), it.disposition.clone(), it.reason.clone()),
        (
            ItemStatus::Requeued,
            Disposition::Requeue,
            Some(REASON_LEGACY_ISSUE_SWEEP.to_string())
        )
    );
    assert!(done
        .events
        .iter()
        .any(|e| e.item.as_deref() == Some("s-1") && e.event == "requeued"));
    assert!(done.events.iter().all(|e| {
        !matches!(e.event.as_str(), "recovered" | "requeue_failed" | "relaunched" | "resumed")
    }));
    let events = host.topic("daemon.roll.item");
    assert_eq!(events.len(), 1);
    assert_eq!(
        (events[0]["status"].as_str(), events[0]["reason"].as_str()),
        (Some("requeued"), Some(REASON_LEGACY_ISSUE_SWEEP))
    );
}

/// AC: `v0.20.174` has the retirement but not this change, and its manifests
/// are pre-change ones.
#[test]
fn a_pre_change_manifest_written_as_v0_20_174_is_requeued() {
    let dir = tempfile::tempdir().unwrap();
    let plan = plan(dir.path());
    let mut m = manifest("rp-174", Phase::Paused, vec![sweep(dir.path(), "s-1", 1)]);
    m.written_by.version = V_0_20_174.to_string();
    pre_change(&plan, &m, V_0_20_174);
    let host = Arc::new(FakeHost::default());

    let status = finished(run_h5(host.clone(), &plan));

    assert_eq!(status.resumed, 0);
    assert_eq!(status.requeued_by_reason[REASON_LEGACY_ISSUE_SWEEP], 1);
    assert_eq!(legacy_requeues(&host, "s-1").len(), 1);
    assert!(host.called("launch ").is_empty());
}

/// AC: an attended `Issue` item from a manifest written with this change is
/// resumed, with the same version string a pre-change one reports.
#[test]
fn an_attended_issue_sweep_is_resumed_whatever_the_version_string() {
    for attended in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan(dir.path());
        let mut m = manifest("rp-same-version", Phase::Paused, vec![sweep(dir.path(), "s-1", 1)]);
        m.written_by.version = V_0_20_174.to_string();
        m.roll.from_version = Some(V_0_20_174.to_string());
        if attended {
            write(&plan, &m);
        } else {
            pre_change(&plan, &m, V_0_20_174);
        }
        let host = Arc::new(FakeHost::default());

        let status = finished(run_h5(host.clone(), &plan));

        let launches = host.called("launch ").len();
        let archived_status = archived(&plan, "rp-same-version").items[0].status.clone();
        if attended {
            assert_eq!((status.resumed, launches), (1, 1));
            assert!(status.requeued_by_reason.is_empty());
            assert_eq!(archived_status, ItemStatus::Resumed);
        } else {
            assert_eq!((status.resumed, launches), (0, 0));
            assert_eq!(status.requeued_by_reason[REASON_LEGACY_ISSUE_SWEEP], 1);
            assert_eq!(archived_status, ItemStatus::Requeued);
        }
    }
}

/// AC: the same when the item is `failed`. Its requeue is written to the
/// forge; an item H4 had already ruled on keeps that reason.
#[test]
fn a_failed_legacy_issue_sweep_is_requeued_not_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let plan = plan(dir.path());
    let mut ruled = sweep(dir.path(), "ruled", 1);
    ruled.disposition = Disposition::Requeue;
    ruled.status = ItemStatus::Failed;
    ruled.reason = Some(REASON_STALE.to_string());
    let mut unruled = sweep(dir.path(), "unruled", 2);
    unruled.status = ItemStatus::Failed;
    pre_change(&plan, &manifest("rp-failed", Phase::Paused, vec![ruled, unruled]), V_0_20_174);
    let host = Arc::new(FakeHost::default());

    let status = finished(run_h5(host.clone(), &plan));

    assert!(host.called("recover ").is_empty(), "{:?}", host.calls());
    assert!(host.called("launch ").is_empty());
    assert!(host
        .called("requeue ")
        .contains(&format!("requeue ruled {REASON_STALE} forge=true")));
    assert_eq!(
        legacy_requeues(&host, "unruled"),
        vec![format!(
            "requeue unruled {REASON_LEGACY_ISSUE_SWEEP} forge=true"
        )]
    );
    assert_eq!((status.recovered, status.resumed), (0, 0));
    assert_eq!(
        status.requeued_by_reason,
        BTreeMap::from([
            (REASON_STALE.to_string(), 1),
            (REASON_LEGACY_ISSUE_SWEEP.to_string(), 1)
        ])
    );
    let done = archived(&plan, "rp-failed");
    for (id, reason) in [
        ("ruled", REASON_STALE),
        ("unruled", REASON_LEGACY_ISSUE_SWEEP),
    ] {
        let it = item(&done, id);
        assert_eq!(
            (it.status.clone(), it.reason.as_deref()),
            (ItemStatus::Requeued, Some(reason)),
            "{id}"
        );
    }
}

/// AC: a failed requeue write keeps the fallback to restart recovery, for a
/// legacy item too, a `failed` one included.
#[test]
fn a_legacy_issue_sweep_whose_requeue_write_fails_is_left_to_restart_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let plan = plan(dir.path());
    let paused = sweep(dir.path(), "paused", 1);
    let mut ruled = sweep(dir.path(), "ruled", 2);
    ruled.disposition = Disposition::Requeue;
    ruled.status = ItemStatus::Failed;
    ruled.reason = Some(REASON_STALE.to_string());
    pre_change(
        &plan,
        &manifest("rp-write-fails", Phase::Paused, vec![paused, ruled]),
        V_0_20_174,
    );
    let host = Arc::new(FakeHost::default());
    host.requeue_fails
        .lock()
        .unwrap()
        .extend(["paused".to_string(), "ruled".to_string()]);

    let status = finished(run_h5(host.clone(), &plan));

    assert_eq!(status.recovered, 2);
    assert!(status.requeued_by_reason.is_empty(), "neither write went through");
    assert!(host.called("launch ").is_empty());
    let mut recovers = host.called("recover ");
    recovers.sort();
    assert_eq!(recovers, vec!["recover paused", "recover ruled"]);
    let done = archived(&plan, "rp-write-fails");
    for (id, reason) in [
        ("paused", REASON_LEGACY_ISSUE_SWEEP),
        ("ruled", REASON_STALE),
    ] {
        let it = item(&done, id);
        assert_eq!(
            (it.status.clone(), it.reason.as_deref()),
            (ItemStatus::Failed, Some(reason)),
            "{id}"
        );
    }
    assert_eq!(
        done.events
            .iter()
            .filter(|e| e.event == "requeue_failed")
            .count(),
        2
    );
}

/// A `failed` `Issue` item from a manifest with this change is unchanged: it
/// goes to restart recovery.
#[test]
fn a_failed_issue_sweep_from_a_manifest_with_this_change_is_still_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let plan = plan(dir.path());
    let mut failed = sweep(dir.path(), "failed", 1);
    failed.disposition = Disposition::Requeue;
    failed.status = ItemStatus::Failed;
    failed.reason = Some(REASON_STALE.to_string());
    write(&plan, &manifest("rp-failed-attended", Phase::Paused, vec![failed]));
    let host = Arc::new(FakeHost::default());

    let status = finished(run_h5(host.clone(), &plan));

    assert_eq!(status.recovered, 1);
    assert!(host.called("requeue ").is_empty());
    assert_eq!(host.called("recover "), vec!["recover failed"]);
}

/// AC: items already `exited`, `completed`, `resumed` or `requeued` keep their
/// handling, and so does a requeue H4 still owes.
#[test]
fn legacy_items_that_already_ended_keep_their_handling() {
    let dir = tempfile::tempdir().unwrap();
    let plan = plan(dir.path());
    let mut exited = sweep(dir.path(), "exited", 1);
    exited.status = ItemStatus::Exited;
    exited.reason = Some("exited-before-safe-point".to_string());
    let mut completed = sweep(dir.path(), "completed", 2);
    completed.status = ItemStatus::Completed;
    let mut resumed = sweep(dir.path(), "resumed", 3);
    resumed.status = ItemStatus::Resumed;
    let mut requeued = sweep(dir.path(), "h4-requeued", 4);
    requeued.disposition = Disposition::Requeue;
    requeued.status = ItemStatus::Requeued;
    requeued.reason = Some("young-agent-reset".to_string());
    let mut owed = sweep(dir.path(), "h4-owed", 5);
    owed.disposition = Disposition::Requeue;
    owed.status = ItemStatus::Planned;
    owed.reason = Some("pause-budget-missed".to_string());
    pre_change(
        &plan,
        &manifest("rp-ended", Phase::Paused, vec![exited, completed, resumed, requeued, owed]),
        V_0_20_174,
    );
    let host = Arc::new(FakeHost::default());

    let status = finished(run_h5(host.clone(), &plan));

    let calls = host.calls();
    assert!(calls.contains(&"requeue exited exited-before-safe-point forge=false".to_string()));
    assert!(calls
        .iter()
        .any(|c| c.starts_with("requeue completed ") && c.ends_with("forge=false")));
    assert!(calls.contains(&"requeue h4-requeued young-agent-reset forge=false".to_string()));
    assert!(calls.contains(&"requeue h4-owed pause-budget-missed forge=true".to_string()));
    assert!(calls.contains(&"residue exited".to_string()));
    assert!(calls.contains(&"residue h4-owed".to_string()));
    assert!(calls
        .iter()
        .all(|c| !c.contains(" resumed") && !c.contains("residue resumed")));
    assert_eq!((status.completed, status.resumed, status.recovered), (2, 0, 0));
    assert_eq!(
        status.requeued_by_reason,
        BTreeMap::from([
            ("young-agent-reset".to_string(), 1),
            ("pause-budget-missed".to_string(), 1)
        ])
    );
    assert!(!calls.iter().any(|c| c.contains(REASON_LEGACY_ISSUE_SWEEP)), "{calls:?}");
    let done = archived(&plan, "rp-ended");
    for (id, expected) in [
        ("exited", ItemStatus::Completed),
        ("completed", ItemStatus::Completed),
        ("resumed", ItemStatus::Resumed),
        ("h4-requeued", ItemStatus::Requeued),
        ("h4-owed", ItemStatus::Requeued),
    ] {
        assert_eq!(item(&done, id).status, expected, "{id}");
    }
}

/// AC: existing handling of step items, PR sets and role runs is unchanged by
/// a pre-change manifest; only the `Issue` sweep beside them is requeued.
#[test]
fn a_pre_change_manifest_changes_nothing_for_steps_pr_sets_or_role_runs() {
    let dir = tempfile::tempdir().unwrap();
    let plan = plan(dir.path());
    let mut step = sweep(dir.path(), "step-builder-9-1", 9);
    step.step = Some(StepRole::Builder);
    let mut prs = sweep(dir.path(), "sweep-prs-3-4-1000", 0);
    prs.issue = None;
    pre_change(
        &plan,
        &manifest(
            "rp-others",
            Phase::Paused,
            vec![
                step,
                prs,
                role_run(dir.path(), "r-judge", "judge"),
                sweep(dir.path(), "legacy", 1),
            ],
        ),
        V_0_20_174,
    );
    let host = Arc::new(FakeHost::default());

    let status = finished(run_h5(host.clone(), &plan));

    let launched: Vec<String> = host
        .called("launch ")
        .iter()
        .map(|c| c.split(' ').nth(1).unwrap().to_string())
        .collect();
    assert_eq!(launched, vec!["step-builder-9-1", "r-judge"]);
    let mut requeues = host.called("requeue ");
    requeues.sort();
    assert_eq!(
        requeues,
        vec![
            format!("requeue legacy {REASON_LEGACY_ISSUE_SWEEP} forge=true"),
            format!("requeue sweep-prs-3-4-1000 {REASON_PR_SET} forge=true")
        ]
    );
    assert!(host.called("recover ").is_empty());
    assert_eq!(status.resumed, 2);
    assert_eq!(
        status.requeued_by_reason,
        BTreeMap::from([
            (REASON_PR_SET.to_string(), 1),
            (REASON_LEGACY_ISSUE_SWEEP.to_string(), 1)
        ])
    );
}

/// A legacy sweep is requeued whatever else H5 would have said: a stale
/// manifest names the legacy reason, not `manifest-stale`.
#[test]
fn a_stale_pre_change_manifest_names_the_legacy_reason() {
    let dir = tempfile::tempdir().unwrap();
    let plan = plan(dir.path());
    let mut m = manifest("rp-legacy-stale", Phase::Paused, vec![sweep(dir.path(), "s-1", 1)]);
    m.roll.pause_started_at = Utc::now() - chrono::Duration::seconds(901);
    pre_change(&plan, &m, V_0_20_174);
    let host = Arc::new(FakeHost::default());

    let status = finished(run_h5(host.clone(), &plan));

    assert_eq!(status.load, "stale");
    assert_eq!(status.requeued_by_reason[REASON_LEGACY_ISSUE_SWEEP], 1);
    assert!(!status.requeued_by_reason.contains_key(REASON_STALE));
    assert!(host.called("launch ").is_empty() && host.called("recover ").is_empty());
    let done = archived(&plan, "rp-legacy-stale");
    assert_eq!(done.phase, Phase::Abandoned);
    assert_eq!(item(&done, "s-1").status, ItemStatus::Requeued);
}

/// AC, end to end over a real registry: the requeue is the ordinary one. The
/// claim lock and journal entry go, the checkpoint stays, the label is
/// restored and one comment names the reason; no session is relaunched.
#[test]
fn a_legacy_issue_sweep_is_requeued_over_a_real_registry() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let plan = plan(&root);
    let (gh, gh_log) = fake_gh_editing(root.as_path(), false);
    let mut reg = real_registry(&root, Some(gh), "sleep 300");
    let legacy = paused_on_disk(&reg, &root, 301, Some("builder"));
    let m = manifest("rp-legacy-real", Phase::Paused, vec![legacy.clone()]);
    pre_change(&plan, &m, V_0_20_174);
    arm_for(&root, &m);
    assert_eq!(reg.reconstruct().unwrap(), 0, "recovery leaves the manifest's item alone");

    let host = RegistryHost::new(reg);
    let status = finished(run_h5(host.clone(), &plan));

    assert!(host.launches.lock().unwrap().is_empty(), "no session is relaunched");
    assert_eq!((status.resumed, status.recovered), (0, 0));
    assert_eq!(status.requeued_by_reason[REASON_LEGACY_ISSUE_SWEEP], 1);
    assert!(!lock_file(&root, 301).exists(), "its claim lock is released");
    assert!(
        root.join(".loom/sweep-checkpoint/issue-301.json").is_file(),
        "its checkpoint is kept"
    );
    {
        let reg = host.registry.lock().unwrap();
        assert!(reg
            .list(None)
            .iter()
            .all(|i| i.kind != SweepKind::Issue(301)));
        assert!(!crate::sweep_journal::load(&root.join("sweeps.json"))
            .entries
            .iter()
            .any(|e| e.issue == 301));
    }
    let calls = gh_calls(&gh_log);
    assert!(
        calls
            .lines()
            .any(|l| l.starts_with("issue edit 301") && l.contains("loom:issue")),
        "{calls}"
    );
    assert_eq!(
        calls
            .lines()
            .filter(|l| l.starts_with("issue comment 301 "))
            .count(),
        1,
        "{calls}"
    );
    assert!(calls.contains(&format!("`{REASON_LEGACY_ISSUE_SWEEP}`")), "{calls}");
    assert!(!roll_pause::suppress::is_armed_for("rp-legacy-real"));
    assert_eq!(archived(&plan, "rp-legacy-real").phase, Phase::Resumed);
}

/// AC, over a real registry: when the requeue forge write fails, the legacy
/// item takes the existing fallback, restart recovery.
#[test]
fn a_legacy_issue_sweep_whose_forge_write_fails_goes_to_restart_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let plan = plan(&root);
    let (gh, gh_log) = fake_gh_editing(root.as_path(), true);
    let reg = real_registry(&root, Some(gh), "sleep 300");
    let legacy = paused_on_disk(&reg, &root, 302, Some("builder"));
    let legacy_id = legacy.id.clone();
    let m = manifest("rp-legacy-forge-down", Phase::Paused, vec![legacy]);
    pre_change(&plan, &m, V_0_20_174);
    arm_for(&root, &m);

    let host = RegistryHost::new(reg);
    let status = finished(run_h5(host.clone(), &plan));

    assert!(host.launches.lock().unwrap().is_empty());
    assert_eq!(status.recovered, 1);
    assert!(status.requeued_by_reason.is_empty());
    assert!(!roll_pause::suppress::is_armed_for("rp-legacy-forge-down"));
    assert!(!lock_file(&root, 302).exists(), "recovery dropped the dead owner's lock");
    assert!(gh_calls(&gh_log).contains("issue edit 302"));
    let done = archived(&plan, "rp-legacy-forge-down");
    let it = item(&done, &legacy_id);
    assert_eq!(it.status, ItemStatus::Failed);
    assert_eq!(it.reason.as_deref(), Some(REASON_LEGACY_ISSUE_SWEEP));
    assert_eq!(
        done.events
            .iter()
            .filter(|e| e.event == "requeue_failed" || e.event == "recovered")
            .count(),
        2
    );
}

/// `fake_gh`, with a failing `issue edit` when `edit_fails`.
fn fake_gh_editing(root: &Path, edit_fails: bool) -> (PathBuf, PathBuf) {
    let (gh, log) = (root.join("fake-gh.sh"), root.join("gh.log"));
    executable(
        &gh,
        &format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> \"{log}\"\n\
             if [[ \"$1\" == issue && \"$2\" == edit ]]; then exit {edit_fails}; fi\n\
             if [[ \"$1\" == repo && \"$2\" == view ]]; then echo rjwalters/loom; exit 0; fi\n\
             if [[ \"$1\" == issue && \"$2\" == view ]]; then echo false; exit 0; fi\n\
             if [[ \"$1\" == api && \"$*\" == */comments* ]]; then exit 0; fi\n\
             if [[ \"$1\" == api && \"$*\" == *is_pr* ]]; then echo '{{state}}'; exit 0; fi\n\
             if [[ \"$1\" == api && \"$2\" == repos/* ]]; then printf '%s\\n' {labels}; exit 0; fi\n\
             exit 0\n",
            log = log.display(),
            edit_fails = u8::from(edit_fails),
            labels = test_support::state_probe_json("open", false),
        ),
    );
    (gh, log)
}
