//! Per-role step restore (#11898): one test per row of design §5's table,
//! plus the carve-outs.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use std::os::unix::fs::PermissionsExt;

fn labels(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| (*s).to_string()).collect()
}

/// A fake `gh` whose issue-signals read reports `state` and `labels` (quoted
/// JSON list body), recording every invocation.
fn fake_gh(dir: &Path, state: &str, labels: &str) -> (PathBuf, PathBuf) {
    let fake = dir.join("fake-gh.sh");
    let log = dir.join("gh-calls.log");
    let script = format!(
        r#"#!/usr/bin/env bash
printf '%s\n' "$*" >> "{log}"
if [ "$1" = "api" ]; then
  case "$*" in
    *".pull_request != null"*) echo "false" ;;
    *".state"*) printf '{{"body":"","state":"{state}","closed_at":null,"labels":[{labels}]}}' ;;
    *) echo "[]" ;;
  esac
  exit 0
fi
exit 0
"#,
        log = log.display(),
    );
    std::fs::write(&fake, script).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    (fake, log)
}

fn registry_with(fake_gh: &Path, dir: &Path) -> SweepRegistry {
    let mut config = SweepRegistryConfig::new(dir.to_path_buf());
    config.gh_bin = Some(fake_gh.to_path_buf());
    config.skip_label_flip = false;
    SweepRegistry::new(config)
}

/// Run one role's restore against an open item carrying its claim, and
/// return the gh calls.
fn restore_once(role: StepRole, item: u32) -> String {
    let dir = tempfile::tempdir().unwrap();
    let claim = role.claim_label().unwrap_or("loom:pr");
    let (gh, log) = fake_gh(dir.path(), "open", &format!("\"{claim}\""));
    let mut registry = registry_with(&gh, dir.path());
    let release = registry
        .restore_step_claim(item, role, "step-x", Utc::now())
        .unwrap();
    assert_eq!(release, ClaimRelease::Released);
    std::fs::read_to_string(log).unwrap_or_default()
}

#[test]
#[serial_test::serial]
fn curator_step_restores_curating_to_triage() {
    let calls = restore_once(StepRole::Curator, 501);
    assert!(
        calls.contains("issue edit 501 --remove-label loom:curating --add-label loom:triage"),
        "{calls}"
    );
}

#[test]
#[serial_test::serial]
fn champion_promote_step_restores_evaluating_to_curated() {
    let calls = restore_once(StepRole::ChampionPromote, 502);
    assert!(
        calls.contains("issue edit 502 --remove-label loom:evaluating --add-label loom:curated"),
        "{calls}"
    );
}

#[test]
#[serial_test::serial]
fn judge_step_restores_reviewing_to_review_requested() {
    let calls = restore_once(StepRole::Judge, 503);
    assert!(
        calls.contains(
            "pr edit 503 --remove-label loom:reviewing --add-label loom:review-requested"
        ),
        "{calls}"
    );
}

#[test]
#[serial_test::serial]
fn doctor_step_restores_treating_to_changes_requested() {
    let calls = restore_once(StepRole::Doctor, 504);
    assert!(
        calls.contains(
            "pr edit 504 --remove-label loom:treating --add-label loom:changes-requested"
        ),
        "{calls}"
    );
}

#[test]
#[serial_test::serial]
fn builder_step_restores_building_to_issue_through_the_shared_release() {
    let calls = restore_once(StepRole::Builder, 505);
    assert!(
        calls.contains("issue edit 505 --remove-label loom:building --add-label loom:issue"),
        "{calls}"
    );
}

/// The Builder restore holds `loom:building` while the issue's PR is open,
/// even with the sweep path's off-switch set.
#[test]
#[serial_test::serial]
fn builder_step_with_an_open_pr_keeps_building_even_with_the_veto_switched_off() {
    let dir = tempfile::tempdir().unwrap();
    let (gh, log) = fake_gh(dir.path(), "open", "\"loom:building\"");
    let mut registry = registry_with(&gh, dir.path());
    registry.record_open_pr_memo(506, OpenPrProbe::Open(9506));
    let prior = std::env::var(crate::release_veto::OPEN_PR_VETO_ENV).ok();
    std::env::set_var(crate::release_veto::OPEN_PR_VETO_ENV, "0");
    let release = registry.restore_step_claim(506, StepRole::Builder, "step-x", Utc::now());
    match prior {
        Some(v) => std::env::set_var(crate::release_veto::OPEN_PR_VETO_ENV, v),
        None => std::env::remove_var(crate::release_veto::OPEN_PR_VETO_ENV),
    }
    assert_eq!(release.unwrap(), ClaimRelease::HeldByOpenPr(9506));
    let calls = std::fs::read_to_string(log).unwrap_or_default();
    assert!(!calls.contains("edit 506"), "{calls}");
}

#[test]
#[serial_test::serial]
fn merge_step_writes_no_label() {
    let calls = restore_once(StepRole::ChampionMerge, 507);
    assert!(calls.is_empty(), "{calls}");
}

#[test]
fn plan_holds_a_frozen_item_and_keeps_vetoes_and_advanced_items_forward() {
    use StepReleasePlan::{Nothing, RemoveClaim, Restore};
    let judge = StepRole::Judge;
    assert_eq!(plan_step_release(judge, &labels(&["loom:reviewing"]), Some(false)), Restore);
    // A failed read never restores (#11921 review): at most the claim goes.
    assert_eq!(plan_step_release(judge, &labels(&["loom:reviewing"]), None), RemoveClaim);
    assert_eq!(plan_step_release(judge, &[], None), RemoveClaim);
    // The claim is gone: the step finished, or a later role holds the item.
    assert_eq!(plan_step_release(judge, &labels(&["loom:pr"]), Some(false)), Nothing);
    assert_eq!(
        plan_step_release(judge, &labels(&["loom:reviewing", "loom:frozen"]), Some(false)),
        Nothing
    );
    assert_eq!(
        plan_step_release(judge, &labels(&["loom:reviewing", "loom:blocked"]), Some(false)),
        RemoveClaim
    );
    assert_eq!(plan_step_release(judge, &labels(&["loom:reviewing"]), Some(true)), RemoveClaim);
    // The Judge wrote its verdict and died before dropping the claim.
    assert_eq!(
        plan_step_release(judge, &labels(&["loom:reviewing", "loom:pr"]), Some(false)),
        RemoveClaim
    );
    assert_eq!(
        plan_step_release(
            StepRole::Curator,
            &labels(&["loom:curating", "loom:curated"]),
            Some(false)
        ),
        RemoveClaim
    );
    assert_eq!(plan_step_release(StepRole::ChampionMerge, &[], Some(false)), Nothing);
}

/// A fake `gh` whose issue-signals read fails (rate-limited), recording calls.
fn fake_gh_unreadable(dir: &Path) -> (PathBuf, PathBuf) {
    let fake = dir.join("fake-gh.sh");
    let log = dir.join("gh-calls.log");
    let script = format!(
        r#"#!/usr/bin/env bash
printf '%s\n' "$*" >> "{log}"
if [ "$1" = "api" ]; then
  echo "HTTP 403: API rate limit exceeded" >&2
  exit 1
fi
exit 0
"#,
        log = log.display(),
    );
    std::fs::write(&fake, script).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    (fake, log)
}

/// Run `role`'s release on `item` whose live labels are `labels` (`None`: the
/// read fails), returning the release and the edits it made.
fn release_with(role: StepRole, item: u32, labels: Option<&str>) -> (ClaimRelease, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let (gh, log) = match labels {
        Some(l) => fake_gh(dir.path(), "open", l),
        None => fake_gh_unreadable(dir.path()),
    };
    let mut registry = registry_with(&gh, dir.path());
    let release = registry
        .restore_step_claim(item, role, "step-x", Utc::now())
        .unwrap();
    let edits = std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(" edit "))
        .map(str::to_string)
        .collect();
    (release, edits)
}

/// #11921 review: a Judge that exited 0 having written `loom:pr` must not get
/// `loom:review-requested` back when the release read is rate-limited.
#[test]
#[serial_test::serial]
fn a_finished_judge_with_a_failed_read_only_drops_its_own_claim() {
    let (_, edits) = release_with(StepRole::Judge, 601, None);
    assert_eq!(edits, vec!["pr edit 601 --remove-label loom:reviewing".to_string()]);
}

/// A Doctor that finished, then a Judge claimed: the Doctor's release writes
/// nothing (no `loom:changes-requested` on a PR under review).
#[test]
#[serial_test::serial]
fn a_doctor_release_after_a_judge_claimed_writes_nothing() {
    let (release, edits) =
        release_with(StepRole::Doctor, 602, Some(r#""loom:review-requested","loom:reviewing""#));
    assert_eq!(release, ClaimRelease::Untouched);
    assert!(edits.is_empty(), "{edits:?}");
}

/// A Judge that requested changes, then a Doctor claimed: nothing written.
#[test]
#[serial_test::serial]
fn a_judge_release_after_a_doctor_claimed_writes_nothing() {
    let (release, edits) =
        release_with(StepRole::Judge, 603, Some(r#""loom:changes-requested","loom:treating""#));
    assert_eq!(release, ClaimRelease::Untouched);
    assert!(edits.is_empty(), "{edits:?}");
}

/// A Curator that finished, the issue promoted and a Builder claimed: no
/// `loom:triage` beside `loom:building`.
#[test]
#[serial_test::serial]
fn a_curator_release_after_a_builder_claimed_writes_nothing() {
    let (release, edits) = release_with(StepRole::Curator, 604, Some(r#""loom:building""#));
    assert_eq!(release, ClaimRelease::Untouched);
    assert!(edits.is_empty(), "{edits:?}");
}

/// A Builder step that exited 0 (its PR opened, `loom:building` already moved
/// on by the merge path or released): nothing written.
#[test]
#[serial_test::serial]
fn a_finished_builder_step_writes_nothing() {
    let (release, edits) = release_with(StepRole::Builder, 605, Some(r#""loom:curated""#));
    assert_eq!(release, ClaimRelease::Untouched);
    assert!(edits.is_empty(), "{edits:?}");
}

/// A Builder step whose issue cannot be read: no write at all, not even the
/// claim (it may be the open-PR hold).
#[test]
#[serial_test::serial]
fn a_builder_step_with_a_failed_read_writes_nothing() {
    let (release, edits) = release_with(StepRole::Builder, 606, None);
    assert_eq!(release, ClaimRelease::Untouched);
    assert!(edits.is_empty(), "{edits:?}");
}

/// #15818: the marker is a step's own only if it was written during the step.
/// It is untracked and outlives its pass, and an earlier pass's must not turn
/// a later crash into a no-op.
#[test]
#[serial_test::serial]
fn a_marker_counts_only_for_the_step_that_wrote_it() {
    use std::time::{Duration, SystemTime};
    let dir = tempfile::tempdir().unwrap();
    let worktree = dir.path().join(".loom/worktrees/issue-701");
    std::fs::create_dir_all(&worktree).unwrap();
    let now = Utc::now();
    let started = now - chrono::Duration::minutes(20);
    assert_eq!(step_noop_marker(dir.path(), 701, started), None);
    let marker = worktree.join(".no-changes-needed");
    std::fs::write(&marker, "Bug is already fixed on main").unwrap();
    assert_eq!(step_noop_marker(dir.path(), 701, started), Some(worktree.clone()));
    // A step that started after the marker was written: not its marker, give
    // or take the clock slack.
    assert_eq!(step_noop_marker(dir.path(), 701, now + chrono::Duration::minutes(5)), None);
    assert_eq!(
        step_noop_marker(dir.path(), 701, now + chrono::Duration::seconds(30)),
        Some(worktree.clone())
    );
    // An earlier pass's marker, by its time.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&marker)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
    assert_eq!(step_noop_marker(dir.path(), 701, started), None);
    // An empty marker is still the signal; only its note is absent.
    std::fs::write(&marker, "").unwrap();
    assert_eq!(step_noop_marker(dir.path(), 701, started), Some(worktree.clone()));
    // Another issue's worktree does not answer.
    assert_eq!(step_noop_marker(dir.path(), 702, started), None);
}

/// #15881: the probe reads the worktree where `worktree.sh` made it — under
/// the configured root, namespaced by repo basename — so a marker there is
/// the step's own, and one at the historical `.loom/worktrees` path is not.
#[test]
#[serial_test::serial]
fn a_marker_is_found_under_an_overridden_worktree_root() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("my-repo");
    std::fs::create_dir_all(&repo).unwrap();
    let over = dir.path().join("ext");
    std::fs::create_dir_all(&over).unwrap();
    let _env = crate::env_test_support::EnvGuard::set("LOOM_WORKTREE_ROOT", &over);
    let started = Utc::now() - chrono::Duration::minutes(1);
    assert_eq!(step_noop_marker(&repo, 705, started), None);
    let literal = repo.join(".loom/worktrees/issue-705");
    std::fs::create_dir_all(&literal).unwrap();
    std::fs::write(literal.join(".no-changes-needed"), "not this one").unwrap();
    assert_eq!(step_noop_marker(&repo, 705, started), None);
    let worktree = over.join("my-repo").join("issue-705");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(worktree.join(".no-changes-needed"), "Bug is already fixed on main").unwrap();
    assert_eq!(step_noop_marker(&repo, 705, started), Some(worktree.clone()));
}

/// #15881: a relative override is no override — the resolver's fallback is
/// the probe's, so the marker is read under the default root.
#[test]
#[serial_test::serial]
fn a_relative_worktree_root_override_falls_back_to_the_default() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("my-repo");
    std::fs::create_dir_all(&repo).unwrap();
    let _env = crate::env_test_support::EnvGuard::set("LOOM_WORKTREE_ROOT", "relative/path");
    let worktree = repo.join(".loom/worktrees/issue-709");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(worktree.join(".no-changes-needed"), "nothing to do").unwrap();
    let started = Utc::now() - chrono::Duration::minutes(1);
    assert_eq!(step_noop_marker(&repo, 709, started), Some(worktree.clone()));
}

/// #15881: a Builder step's marker is found where its worktree was made, so
/// on an overridden root the release is the same no-op as on the default.
#[test]
#[serial_test::serial]
fn a_marker_only_builder_step_is_released_as_a_noop_under_an_overridden_root() {
    use crate::step_dispatch::outcome_ledger::PostState;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("my-repo");
    std::fs::create_dir_all(&repo).unwrap();
    let over = dir.path().join("ext");
    std::fs::create_dir_all(&over).unwrap();
    let _env = crate::env_test_support::EnvGuard::set("LOOM_WORKTREE_ROOT", &over);
    let worktree = over.join("my-repo").join("issue-708");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(worktree.join(".no-changes-needed"), "Bug is already fixed on main").unwrap();
    let (gh, log) = fake_gh(dir.path(), "open", "\"loom:building\"");
    let mut registry = registry_with(&gh, &repo);
    registry.set_noop_cooldown_config(NoopCooldownConfig {
        hold_threshold: 0,
        ..NoopCooldownConfig::default()
    });
    let release = registry
        .restore_step_claim(708, StepRole::Builder, "step-builder-708-1", Utc::now())
        .unwrap();
    assert_eq!(release, ClaimRelease::Released);
    let calls = std::fs::read_to_string(log).unwrap();
    assert!(
        calls.contains("issue edit 708 --remove-label loom:building --add-label loom:issue"),
        "{calls}"
    );
    assert!(registry.noop_release_covers_dispatch(708, "step-builder-708-1"));
    assert_eq!(
        registry.noop_cooldown[&708].reason.as_deref(),
        Some("Bug is already fixed on main")
    );
    let post = crate::sweep_registry::step_spawn::ended::take_post(&repo, "step-builder-708-1");
    assert_eq!(
        post,
        Some(Some(PostState {
            moved: false,
            closed: false,
            claim_held: false,
            noop_marker: true,
        }))
    );
}

/// #15818: a Builder step that wrote its marker and exited with the claim
/// still on is released as a no-op: `loom:building` for `loom:issue`, the
/// no-op release recorded for the dispatch, and a post-state the ledger
/// classifies as `noop` although the label was on the issue when it was read.
#[test]
#[serial_test::serial]
fn a_marker_only_builder_step_is_released_as_a_noop() {
    use crate::step_dispatch::outcome_ledger::PostState;
    let dir = tempfile::tempdir().unwrap();
    let worktree = dir.path().join(".loom/worktrees/issue-703");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(worktree.join(".no-changes-needed"), "Bug is already fixed on main").unwrap();
    let (gh, log) = fake_gh(dir.path(), "open", "\"loom:building\"");
    let mut registry = registry_with(&gh, dir.path());
    // The hold's streak is not under test; its forge read is not faked.
    registry.set_noop_cooldown_config(NoopCooldownConfig {
        hold_threshold: 0,
        ..NoopCooldownConfig::default()
    });
    let release = registry
        .restore_step_claim(703, StepRole::Builder, "step-builder-703-1", Utc::now())
        .unwrap();
    assert_eq!(release, ClaimRelease::Released);
    let calls = std::fs::read_to_string(log).unwrap();
    assert!(
        calls.contains("issue edit 703 --remove-label loom:building --add-label loom:issue"),
        "{calls}"
    );
    // Recorded for this dispatch, as `record-noop-release.sh` records a
    // sweep's: the #8912 carve-outs see it, the window is armed, and the
    // reason is the marker's text.
    assert!(registry.noop_release_covers_dispatch(703, "step-builder-703-1"));
    assert!(registry.noop_cooldown_remaining(703, Utc::now()).is_some());
    assert_eq!(
        registry.noop_cooldown[&703].reason.as_deref(),
        Some("Bug is already fixed on main")
    );
    let post =
        crate::sweep_registry::step_spawn::ended::take_post(dir.path(), "step-builder-703-1");
    assert_eq!(
        post,
        Some(Some(PostState {
            moved: false,
            closed: false,
            claim_held: false,
            noop_marker: true,
        }))
    );
}

fn markered_registry(dir: &Path, item: u32, state: &str, labels: &str) -> (SweepRegistry, PathBuf) {
    let worktree = dir.join(".loom/worktrees").join(format!("issue-{item}"));
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(worktree.join(".no-changes-needed"), "nothing to do").unwrap();
    let (gh, log) = fake_gh(dir, state, labels);
    let mut registry = registry_with(&gh, dir);
    registry.set_noop_cooldown_config(NoopCooldownConfig {
        hold_threshold: 0,
        ..NoopCooldownConfig::default()
    });
    (registry, log)
}

fn noted(dir: &Path, sweep_id: &str) -> crate::step_dispatch::outcome_ledger::PostState {
    crate::sweep_registry::step_spawn::ended::take_post(dir, sweep_id)
        .expect("the release noted its read")
        .expect("the read succeeded")
}

/// Without a marker the same labels are a held claim: the post-state the
/// ledger classifies as `failed`.
#[test]
#[serial_test::serial]
fn a_builder_step_without_a_marker_notes_a_held_claim() {
    let dir = tempfile::tempdir().unwrap();
    let (gh, _) = fake_gh(dir.path(), "open", "\"loom:building\"");
    let mut registry = registry_with(&gh, dir.path());
    registry
        .restore_step_claim(702, StepRole::Builder, "step-builder-702-1", Utc::now())
        .unwrap();
    let post = noted(dir.path(), "step-builder-702-1");
    assert!(!post.moved && !post.closed && post.claim_held && !post.noop_marker);
    assert!(!registry.noop_release_covers_dispatch(702, "step-builder-702-1"));
}

/// #15818: a marker does not speak for a release the shared restore holds
/// back. A parked issue keeps its hold and gains no queue label; an issue
/// whose PR is open keeps `loom:building`; a closed issue stays closed. None
/// is recorded a no-op, and none leaves the marker in the post-state.
#[test]
#[serial_test::serial]
fn a_marker_does_not_release_a_parked_open_pr_or_closed_issue() {
    // Parked: the claim goes, the hold stays, `loom:issue` is not added.
    let dir = tempfile::tempdir().unwrap();
    let (mut registry, log) =
        markered_registry(dir.path(), 704, "open", "\"loom:building\",\"loom:blocked\"");
    let release = registry
        .restore_step_claim(704, StepRole::Builder, "step-builder-704-1", Utc::now())
        .unwrap();
    assert_eq!(release, ClaimRelease::Released);
    let calls = std::fs::read_to_string(log).unwrap();
    assert!(calls.contains("issue edit 704 --remove-label loom:building"), "{calls}");
    assert!(!calls.contains("--add-label"), "{calls}");
    assert!(!registry.noop_release_covers_dispatch(704, "step-builder-704-1"));
    let post = noted(dir.path(), "step-builder-704-1");
    assert!(post.claim_held && !post.noop_marker);

    // Open PR: nothing is written, the claim stays.
    let dir = tempfile::tempdir().unwrap();
    let (mut registry, log) = markered_registry(dir.path(), 705, "open", "\"loom:building\"");
    registry.record_open_pr_memo(705, OpenPrProbe::Open(9505));
    let release = registry
        .restore_step_claim(705, StepRole::Builder, "step-builder-705-1", Utc::now())
        .unwrap();
    assert_eq!(release, ClaimRelease::HeldByOpenPr(9505));
    let calls = std::fs::read_to_string(log).unwrap();
    assert!(!calls.contains("edit 705"), "{calls}");
    assert!(!registry.noop_release_covers_dispatch(705, "step-builder-705-1"));
    let post = noted(dir.path(), "step-builder-705-1");
    assert!(post.moved && !post.claim_held && !post.noop_marker);

    // Closed: the claim goes, nothing is added, and it is a verdict.
    let dir = tempfile::tempdir().unwrap();
    let (mut registry, log) = markered_registry(dir.path(), 706, "closed", "\"loom:building\"");
    registry
        .restore_step_claim(706, StepRole::Builder, "step-builder-706-1", Utc::now())
        .unwrap();
    let calls = std::fs::read_to_string(log).unwrap();
    assert!(!calls.contains("--add-label"), "{calls}");
    assert!(!registry.noop_release_covers_dispatch(706, "step-builder-706-1"));
    let post = noted(dir.path(), "step-builder-706-1");
    assert!(post.closed && !post.claim_held && !post.noop_marker);
}

/// #15818: the step's marker predates a crash. An earlier pass's marker on
/// disk does not make a later step's death a no-op.
#[test]
#[serial_test::serial]
fn an_earlier_passes_marker_does_not_release_the_next_step() {
    let dir = tempfile::tempdir().unwrap();
    let (mut registry, log) = markered_registry(dir.path(), 707, "open", "\"loom:building\"");
    // This step started after the marker was written.
    let started = Utc::now() + chrono::Duration::minutes(5);
    let release = registry
        .restore_step_claim(707, StepRole::Builder, "step-builder-707-2", started)
        .unwrap();
    assert_eq!(release, ClaimRelease::Released);
    // A crash's release: the claim goes back to the queue, nothing is recorded.
    let calls = std::fs::read_to_string(log).unwrap();
    assert!(
        calls.contains("issue edit 707 --remove-label loom:building --add-label loom:issue"),
        "{calls}"
    );
    assert!(!registry.noop_release_covers_dispatch(707, "step-builder-707-2"));
    let post = noted(dir.path(), "step-builder-707-2");
    assert!(post.claim_held && !post.noop_marker);
}

/// #11969: a promote that wrote `revise` (`loom:triage`) and died before
/// removing `loom:evaluating` only drops its claim: no `loom:curated` back
/// beside the `loom:triage` it moved the issue to. A promote that wrote
/// nothing still restores `loom:curated`.
#[test]
#[serial_test::serial]
fn a_revised_promote_that_died_holding_its_claim_does_not_restore_curated() {
    let promote = StepRole::ChampionPromote;
    assert_eq!(
        plan_step_release(promote, &labels(&["loom:evaluating", "loom:triage"]), Some(false)),
        StepReleasePlan::RemoveClaim
    );
    assert_eq!(
        plan_step_release(promote, &labels(&["loom:evaluating"]), Some(false)),
        StepReleasePlan::Restore
    );
    let (release, edits) = release_with(promote, 607, Some(r#""loom:evaluating","loom:triage""#));
    assert_eq!(release, ClaimRelease::Released);
    assert_eq!(edits, vec!["issue edit 607 --remove-label loom:evaluating".to_string()]);
}

/// Exercise the shared H4/H5 release operation against inert role comments,
/// an item snapshot, and a captured exact-owner lease reap.
#[test]
fn roll_release_restores_each_roles_own_stage_and_reports_the_verified_action() {
    use crate::auto_update::pause_manifest::ManifestItem;
    use crate::sweep_registry::roll_requeue::RollRequeueNotice;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn reap(root: &Path, held: &crate::pr_lease_reap::Held, _: &Path) -> bool {
        let path = root.join("role-lease");
        let mut row: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let body = row["body"].as_str().unwrap();
        assert!(body.contains(&format!("{} host={} sweep={}", held.role, held.host, held.sweep)));
        assert_eq!(held.pr, 17);
        row["body"] = body
            .replacen("loom:pr-lease ", "loom:pr-lease-released ", 1)
            .into();
        std::fs::write(path, row.to_string()).unwrap();
        true
    }

    for (role, extra, restored) in [
        (StepRole::Curator, Some("loom:triage"), None),
        (StepRole::Curator, Some("loom:issue"), None),
        (StepRole::Curator, None, Some("loom:triage")),
        (StepRole::ChampionPromote, None, Some("loom:curated")),
        (StepRole::Judge, None, Some("loom:review-requested")),
        (StepRole::Doctor, None, Some("loom:changes-requested")),
        (StepRole::ChampionMerge, Some("loom:pr"), None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let gh = root.join("fake-gh");
        let trace = root.join("writes");
        let state = root.join("item");
        let lease = root.join("role-lease");
        let fail_remove = root.join("fail-remove");
        let clock = root.join("claim-time");
        let now = chrono::Utc::now();
        std::fs::write(&clock, now.to_rfc3339()).unwrap();
        let mut labels = vec!["operator-priority"];
        labels.extend(extra);
        labels.extend(role.claim_label());
        std::fs::write(
            &state,
            serde_json::json!({"state":"open","labels":labels,"pr":role.acts_on_pr()}).to_string(),
        )
        .unwrap();
        std::fs::write(
            &gh,
            format!(
                r#"#!/bin/bash
case "$1 $2" in
  'repo view') echo fixture/roll ;;
  api*'/comments'*)
    if [[ "$*" == *'loom:pr-lease'* ]]; then cat '{lease}'; fi
    exit 0 ;;
  api*'/timeline') cat '{clock}' ;;
  api*) cat '{state}' ;;
  'issue edit'|'pr edit')
    printf 'edit %s\n' "$*" >> '{trace}'
    if [[ "$4" == '--add-label' ]]; then
        jq --arg ready "$5" '.labels += [$ready]' '{state}' > '{state}.next'
    else
        [[ -e '{fail_remove}' ]] && exit 1
        jq --arg claim "$5" '.labels |= map(select(. != $claim))' '{state}' > '{state}.next'
    fi
    mv '{state}.next' '{state}' ;;
  'issue comment'|'pr comment') printf '%s\n' "$5" >> '{trace}' ;;
  *) exit 1 ;;
esac
"#,
                lease = lease.display(),
                clock = clock.display(),
                state = state.display(),
                trace = trace.display(),
                fail_remove = fail_remove.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut config = crate::sweep_registry::SweepRegistryConfig::new(root.clone());
        config.gh_bin = Some(gh);
        let registry = SweepRegistry::new(config);
        let host = registry.published_host_id();
        let sweep = "step-fixture";
        let body = format!(
            "<!-- loom:pr-lease role={} host={host} sweep={sweep} step={} -->",
            role.role_name(),
            role.as_str()
        );
        let lease_body = |id, body: &str| {
            crate::comment_trust::records::with_fleet_author(
                &serde_json::json!({"id":id,"updated_at":now.to_rfc3339(),"body":body}).to_string(),
            )
        };
        let own = lease_body(5, &body);
        std::fs::write(&lease, &own).unwrap();
        // A Doctor's prompt can apply its claim well after the step starts.
        let started_at = if role == StepRole::Doctor {
            now - chrono::Duration::minutes(3)
        } else {
            now
        };
        let mut item: ManifestItem = serde_json::from_value(serde_json::json!({
            "id":sweep, "kind":"sweep", "repo":root, "disposition":"requeue", "status":"planned",
            "issue":(!role.acts_on_pr()).then_some(17), "pr":role.acts_on_pr().then_some(17),
            "step":role, "run_started_at":started_at,
        }))
        .unwrap();
        let notice = RollRequeueNotice {
            from_version: "test".into(),
            reason: "young-agent-reset".into(),
            manifest_id: "rp-fixture".into(),
            ..RollRequeueNotice::default()
        };
        if role == StepRole::Doctor || role == StepRole::Curator && extra == Some("loom:issue") {
            let peer = body.replace(
                &format!("host={host} sweep={sweep} "),
                "host=peer-fixture sweep=peer-step ",
            );
            std::fs::write(&lease, format!("{}\n{own}", lease_body(3, &peer))).unwrap();
            assert_eq!(
                registry
                    .roll_step_release_with(&mut item, &notice, reap)
                    .unwrap(),
                "none"
            );
            assert!(!trace.exists(), "the earlier peer lease protects the item's labels");
            std::fs::write(&lease, &own).unwrap();
        }
        if role == StepRole::Curator && extra.is_none() {
            std::fs::write(&fail_remove, "").unwrap();
            assert!(registry
                .roll_step_release_with(&mut item, &notice, reap)
                .is_err());
            let progress = item.roll_step_release().unwrap();
            assert!(progress.queue_restored && !progress.claim_removed && !progress.lease_released);
            let current = std::fs::read_to_string(&state).unwrap();
            assert!(current.contains("loom:curating") && current.contains("loom:triage"));
            std::fs::remove_file(&fail_remove).unwrap();
        }
        let result = registry
            .roll_step_release_with(&mut item, &notice, reap)
            .unwrap();
        let expected = match (role.claim_label(), restored) {
            (_, Some(_)) => "queue_restored_and_lease_released",
            (Some(_), None) => "claim_and_lease_released",
            (None, None) => "lease_released",
        };
        assert_eq!(result, expected, "{role}");
        let writes = std::fs::read_to_string(&trace).unwrap();
        assert!(writes.contains("Released this step's lease."));
        assert_eq!(writes.contains("Restored"), restored.is_some(), "{role}");
        assert_eq!(writes.contains("edit "), role.claim_label().is_some(), "{role}");
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
        let after = after["labels"].as_array().unwrap();
        assert!(after.contains(&"operator-priority".into()));
        if let Some(label) = extra.or(restored) {
            assert!(after.contains(&label.into()));
        }
        assert!(item.roll_step_release().unwrap().lease_released);
    }
}

#[test]
fn doctor_grant_roll_records_the_live_head_once_even_after_the_claim_and_lease_are_gone() {
    use crate::auto_update::pause_manifest::ManifestItem;
    use crate::auto_update::pause_roll::teardown::TeardownReport;
    use crate::sweep_registry::roll_requeue::RollRequeueNotice;
    // A peer that already holds the Doctor lease must not lose the record.
    for peer in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let head = "a".repeat(40);
        let granted = "b".repeat(40); // A push reached the forge before handback.
        let sweep = "step-doctor-17-42";
        let receipt = format!("<!-- loom:doctor-cycle-grant consumed head={granted} routing=removed grant=3 -->\n<!-- loom:doctor-grant-dispatch sweep={sweep} -->");
        let thread = root.join("thread");
        let mut seed = vec![serde_json::json!({"id": 8, "body": receipt})];
        if peer {
            seed.push(serde_json::json!({"id": 7, "updated_at": chrono::Utc::now().to_rfc3339(),
            "body": "<!-- loom:pr-lease role=doctor host=peer-host sweep=step-doctor-17-99 step=doctor -->"}));
        }
        let seed: String = seed
            .iter()
            .map(|row| crate::comment_trust::records::with_fleet_author(&row.to_string()) + "\n")
            .collect();
        std::fs::write(&thread, &seed).unwrap();
        let seeded = seed.lines().count();
        let gh = root.join("fake-gh");
        std::fs::write(
            &gh,
            format!(
                r#"#!/bin/bash
case "$1 $2" in
  'repo view') echo fixture/roll ;;
  'api -X')
    [[ "$3 $4" == 'POST repos/{{owner}}/{{repo}}/issues/17/comments' ]] || exit 1
    jq -cn --arg body "${{6#body=}}" '{{id:9,body:$body,{author}}}' >> '{thread}' ;;
  api*'/comments'*) jq -cs "$5" '{thread}' ;;
  api*'/pulls/17') echo '{head}' ;;
  api*'/issues/17') echo '{{"state":"open","pr":true,"labels":[]}}' ;;
  *) exit 1 ;;
esac
"#,
                author = crate::comment_trust::records::TEST_FLEET_AUTHOR,
                thread = thread.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let registry = registry_with(&gh, root);
        let mut item: ManifestItem = serde_json::from_value(serde_json::json!({
            "id":sweep, "kind":"sweep", "repo":root, "disposition":"requeue", "status":"planned",
            "pr":17, "step":"doctor", "pid":42,
        }))
        .unwrap();
        let notice = RollRequeueNotice::default();
        item.record_doctor_group_signal();
        assert!(registry.roll_step_release(&mut item, &notice).is_err());
        assert_eq!(std::fs::read_to_string(&thread).unwrap().lines().count(), seeded);
        // H5 reads the saved manifest and finds no residue of the signalled process.
        let mut item: ManifestItem =
            serde_json::from_value(serde_json::to_value(item).unwrap()).unwrap();
        item.record_doctor_stop(&TeardownReport::default());
        for _ in 0..2 {
            assert_eq!(registry.roll_step_release(&mut item, &notice).unwrap(), "none");
        }
        let rows = std::fs::read_to_string(thread).unwrap();
        assert_eq!(rows.lines().count(), seeded + 1, "replayed release must not post twice");
        let posted: serde_json::Value = serde_json::from_str(rows.lines().last().unwrap()).unwrap();
        assert_eq!(
            crate::champion_hold::doctor_grant::roll_head(posted["body"].as_str().unwrap(), 8),
            Some(head.as_str())
        );
    }
}

#[test]
fn roll_release_builder_keeps_its_claim_and_lease_while_a_linked_pr_is_open() {
    use crate::auto_update::pause_manifest::ManifestItem;
    use crate::sweep_registry::roll_requeue::RollRequeueNotice;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let gh = root.join("fake-gh");
    let lease = root.join("lease");
    let writes = root.join("unexpected-writes");
    std::fs::write(
        &gh,
        format!(
            r#"#!/bin/bash
{open_pr}
case "$1 $2" in
  'repo view') echo fixture/roll ;;
  api*'/comments') cat '{lease}' ;;
  api*'/timeline') exit 0 ;;
  api*) echo '{{"state":"open","labels":["loom:building"],"pr":false}}' ;;
  'issue edit'|'issue comment') touch '{writes}' ;;
  *) exit 1 ;;
esac
"#,
            open_pr = crate::sweep_registry::test_support::fake_gh_graphql_arm("90", 0),
            lease = lease.display(),
            writes = writes.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = crate::sweep_registry::SweepRegistryConfig::new(root.clone());
    config.gh_bin = Some(gh);
    let registry = SweepRegistry::new(config);
    let host = registry.published_host_id();
    let id = "step-builder-17-fixture";
    let now = chrono::Utc::now();
    let body = format!("<!-- loom:lease host={host} sweep={id} -->");
    std::fs::write(
        &lease,
        crate::comment_trust::records::with_fleet_author(
            &serde_json::json!({"updated_at":now.to_rfc3339(),"body":body}).to_string(),
        ),
    )
    .unwrap();
    crate::sweep_registry::test_support::write_lock_owner(&registry, 17, id, 999_999);
    let mut item: ManifestItem = serde_json::from_value(serde_json::json!({
        "id":id, "kind":"sweep", "repo":root, "disposition":"requeue", "status":"planned",
        "issue":17, "step":"builder", "run_started_at":now,
    }))
    .unwrap();
    assert_eq!(
        registry
            .roll_step_release(&mut item, &RollRequeueNotice::default())
            .unwrap(),
        "none"
    );
    assert!(!writes.exists());
    assert_eq!(item.roll_step_release().unwrap().outcome(), "none");
}
