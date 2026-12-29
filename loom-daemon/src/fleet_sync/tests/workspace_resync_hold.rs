//! The dispatch hold's view of a real pass (#10719): both copies of the
//! installed files, judged against real git and a synthetic payload.

use super::*;
use crate::fleet_sync::workspace_resync::waiver::Waived;
use crate::workspace_hold::{
    Finding, HeldCopy, HoldKind, Holds, InstalledBehind, Observation, Verdict, ALERT_AFTER,
};

/// A pass by `host`, then what it tells the hold, folded into `holds`.
pub(super) fn hold_pass(
    host: &Host<'_>,
    floor: Option<&str>,
    holds: &mut Holds,
) -> Vec<Observation> {
    hold_pass_in(host, Mode::Write, floor, holds).1
}

/// [`hold_pass`] in `mode`, with the pass itself.
pub(super) fn hold_pass_in(
    host: &Host<'_>,
    mode: Mode,
    floor: Option<&str>,
    holds: &mut Holds,
) -> (WorkspacePass, Vec<Observation>) {
    let pass = host.pass_with(mode, &|| Ok(()), floor);
    let forge = host.fx.forge.clone();
    let env = Env {
        host: host.name,
        running: v(host.version),
        floor: floor.map(v),
        interval: INTERVAL,
        payload: &host.payload,
        nwo: &|_| Some(REPO.to_string()),
        may_write: &|_, _| Ok(()),
        forge: &move |_, _| -> Box<dyn ClaimForge> { Box::new(Shared(forge.clone())) },
        gate: &|| Ok(()),
        clock: &|| host.now.get(),
        spent: &|| false,
        overdue: &|| false,
        heads: &|asks| host.heads.answer(asks),
        land: &|_, _, _| Landed::Waiting("not exercised".to_string()),
        waive: &|_, _, _| Waived::Lane("not exercised".to_string()),
    };
    let seen = observations(&env, &pass, &mut host.memory.borrow_mut());
    holds.step(&seen, v(host.version), host.now.get(), ALERT_AFTER);
    (pass, seen)
}

pub(super) fn verdicts(seen: &[Observation]) -> (Verdict, Verdict) {
    assert_eq!(seen.len(), 1);
    (seen[0].default_branch.verdict, seen[0].checkout.verdict)
}

/// The operator's ratchet-guard case, end to end: a host on 0.19.880 meets a
/// repo a newer host (0.19.900) stamped, whose files still work with
/// 0.19.880. It reports repo-ahead, never resyncs it, holds nothing and
/// demands no roll.
#[test]
fn a_repo_stamped_by_a_newer_compatible_host_is_neither_held_nor_a_roll_demand() {
    let fx = Fixture::new(Seed {
        version: "0.19.900",
        requires: Some("0.19.772"),
        ..STALE
    });
    let older = Host::new(&fx, "host-older");
    let before = fx.origin_head();
    let mut holds = Holds::default();
    let seen = hold_pass(&older, None, &mut holds);
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Clear));
    assert!(holds.holds().is_empty(), "no dispatch hold");
    assert_eq!(holds.demand(), None, "no roll demand");
    assert_eq!(fx.origin_head(), before, "never resynced downward");
}

#[test]
fn a_repo_that_needs_a_newer_daemon_holds_both_copies_and_demands_it() {
    let fx = Fixture::new(Seed {
        version: "0.19.900",
        requires: Some("0.19.890"),
        ..STALE
    });
    let host = Host::new(&fx, "host-a");
    let mut holds = Holds::default();
    let seen = hold_pass(&host, None, &mut holds);
    let w4 = Verdict::Hold(HoldKind::DaemonTooOld);
    assert_eq!(verdicts(&seen), (w4, w4));
    let hold = holds.holds().into_values().next().unwrap();
    assert_eq!((hold.kind, hold.copy), (HoldKind::DaemonTooOld, HeldCopy::DefaultBranch));
    assert_eq!(holds.demand().unwrap().version, "0.19.890");
}

#[test]
fn a_too_old_checkout_is_held_only_while_its_files_differ() {
    // The default branch is current; this host's checkout is behind it.
    let fx = Fixture::new(Seed {
        version: RUNNING,
        current: true,
        ..STALE
    });
    let host = Host::new(&fx, "host-a");
    let floor = Some("0.19.850");
    write(&host.root.join(INSTALL_METADATA_PATH), &metadata("0.19.800", Some("0.19.772")));
    let mut holds = Holds::default();

    // An old stamp over files equal to the payload: W0, not held.
    let seen = hold_pass(&host, floor, &mut holds);
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Clear));
    assert!(holds.holds().is_empty());

    // The checkout's files really are old, but its requires_daemon is met:
    // behind only the floor, so not held (#11052).
    write(&host.root.join(".loom/scripts/a.sh"), "#!/bin/sh\necho old\n");
    write(&host.root.join(INSTALL_METADATA_PATH), &metadata("0.19.801", Some("0.19.772")));
    let seen = hold_pass(&host, floor, &mut holds);
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Clear));
    assert!(holds.holds().is_empty());

    // The same with no requires_daemon on record: held, on the checkout copy.
    write(&host.root.join(INSTALL_METADATA_PATH), &metadata("0.19.802", None));
    let seen = hold_pass(&host, floor, &mut holds);
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Hold(HoldKind::InstallIncompatible)));
    let hold = holds.holds().into_values().next().unwrap();
    assert_eq!((hold.kind, hold.copy), (HoldKind::InstallIncompatible, HeldCopy::Checkout));
    assert_eq!(holds.demand(), None, "W3 is cleared by a resync, not a roll");

    // The checkout is brought up to date: the next pass clears it.
    git(&host.root, &["checkout", "--", "."]);
    hold_pass(&host, floor, &mut holds);
    assert!(holds.holds().is_empty());
}

/// #17974, end to end through the dispatch hold. The copied workspace (files
/// equal to the payload, `requires_daemon` below it) lets a worker between
/// the two minima in: to it the repo is merely ahead. A host on the release
/// then makes the one metadata-only commit, and over that same default
/// branch the worker between the minima is held `daemon-too-old` on both
/// copies and asked to roll to the payload's floor, while a worker at the
/// floor clears the check. Neither writes.
#[test]
fn a_raised_floor_holds_a_worker_between_the_two_minima_and_clears_one_at_the_floor() {
    let fx = Fixture::new(copied(Some(STALE_FLOOR)));
    let old = defaults(&fx.tmp.path().canonicalize().unwrap(), false);
    let before = fx.origin_head();

    // The hole: before the repair, the worker between the minima is let in.
    let between = Host::running(&fx, "host-between", BETWEEN, old.clone());
    let mut holds = Holds::default();
    let seen = hold_pass(&between, None, &mut holds);
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Clear), "{seen:?}");
    assert!(holds.holds().is_empty(), "the stale floor vouches for it");
    assert_eq!(fx.origin_head(), before, "repo-ahead: never written");

    // The repair, by a host on the release.
    let fixer = Host::new(&fx, "host-fixer");
    assert_eq!(only(&fixer.pass()).state, WState::W0);
    let repaired = fx.origin_head();
    assert_ne!(repaired, before);
    assert_eq!(origin_metadata(&fx)["requires_daemon"], REQUIRED);

    // The same default branch now: the worker between the minima is held
    // before it runs a step, on the default-branch copy and on its own
    // checkout, and the roll demand is the payload's floor.
    let between = Host::running(&fx, "host-between-after", BETWEEN, old);
    let mut holds = Holds::default();
    let seen = hold_pass(&between, None, &mut holds);
    let w4 = Verdict::Hold(HoldKind::DaemonTooOld);
    assert_eq!(verdicts(&seen), (w4, w4), "{seen:?}");
    let hold = holds.holds().into_values().next().unwrap();
    assert_eq!(hold.kind, HoldKind::DaemonTooOld);
    assert_eq!(holds.demand().unwrap().version, REQUIRED);
    assert_eq!(fx.origin_head(), repaired, "W4 is never written");

    // A worker at the payload's floor clears the compatibility check.
    let at_floor = Host::running(&fx, "host-at-floor", REQUIRED, fx.new_defaults.clone());
    let mut holds = Holds::default();
    let seen = hold_pass(&at_floor, None, &mut holds);
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Clear), "{seen:?}");
    assert!(holds.holds().is_empty());
    assert!(holds.demand().is_none());
    assert_eq!(fx.origin_head(), repaired, "ahead and compatible: never written");
}

#[test]
fn a_floor_repair_rechecks_the_dispatch_hold_under_the_claim() {
    let newer = "0.19.970";
    for (stamp, state, kind, demand) in [
        (
            interrupted("0.19.800", Some(STALE_FLOOR), newer),
            WState::RepoAhead,
            HoldKind::InstallIncompatible,
            None,
        ),
        (
            metadata("0.19.800", Some(newer)),
            WState::W4,
            HoldKind::DaemonTooOld,
            Some(newer),
        ),
    ] {
        let fx = Fixture::new(copied(Some(STALE_FLOOR)));
        let host = Host::new(&fx, "host-a");
        *host.before_claim.borrow_mut() = Some(Box::new(|| {
            fx.push_from_seed("new stamp during floor repair", |seed| {
                write(&seed.join(INSTALL_METADATA_PATH), &stamp);
            });
        }));
        let mut holds = Holds::default();
        let (pass, seen) = hold_pass_in(&host, Mode::Write, None, &mut holds);
        let report = only(&pass);
        assert_eq!(report.state, state);
        assert_eq!(verdicts(&seen), (Verdict::Hold(kind), Verdict::Clear));
        assert_eq!(holds.demand().map(|d| d.version), demand.map(str::to_string));
        assert_eq!(report.installed.as_deref(), Some("0.19.800"));
        assert_eq!(report.requires_daemon.as_deref(), Some(demand.unwrap_or(STALE_FLOOR)));
        assert!(report.refusal.is_some());
        assert_eq!(report.floor, None);
        assert_eq!(fx.origin_commits(), 2, "only the concurrent change landed");
    }
}

/// Install metadata a resync to `pending` was interrupted over: the stamp is
/// still the old release's, because it is written last.
fn interrupted(version: &str, requires: Option<&str>, pending: &str) -> String {
    metadata(version, requires).replacen(
        "{\n",
        &format!("{{\n  \"resync_pending\": \"{pending}\",\n"),
        1,
    )
}

/// A checkout whose resync to a release at or below the daemon was
/// interrupted still shows an old, compatible stamp plus `resync_pending`.
/// It must be held, not cleared by the behind-but-compatible shortcut
/// (#11109).
#[test]
fn a_checkout_with_resync_pending_is_held_whatever_its_versions_say() {
    let fx = Fixture::new(Seed {
        version: RUNNING,
        current: true,
        ..STALE
    });
    let host = Host::new(&fx, "host-a");
    let mut holds = Holds::default();
    assert_eq!(verdicts(&hold_pass(&host, None, &mut holds)), (Verdict::Clear, Verdict::Clear));

    write(
        &host.root.join(INSTALL_METADATA_PATH),
        &interrupted("0.19.801", Some("0.19.772"), "0.19.802"),
    );
    host.advance(INTERVAL);
    let seen = hold_pass(&host, Some("0.19.800"), &mut holds);
    assert_eq!(verdicts(&seen).1, Verdict::Hold(HoldKind::InstallIncompatible));
    assert_eq!(seen[0].checkout.demand, None);
}

/// The same interrupted checkout, but its stamp is already above this
/// daemon. `RepoAheadOfDaemon` alone would clear it; the newer marker is
/// still read, so it is held, with no roll demand (#11109, #17974).
#[test]
fn a_repo_ahead_checkout_with_resync_pending_is_held() {
    let fx = Fixture::new(Seed {
        version: RUNNING,
        current: true,
        ..STALE
    });
    let host = Host::new(&fx, "host-a");
    let mut holds = Holds::default();
    assert_eq!(verdicts(&hold_pass(&host, None, &mut holds)), (Verdict::Clear, Verdict::Clear));

    write(
        &host.root.join(INSTALL_METADATA_PATH),
        &interrupted("0.19.900", Some("0.19.772"), "0.19.901"),
    );
    host.advance(INTERVAL);
    let seen = hold_pass(&host, None, &mut holds);
    assert_eq!(verdicts(&seen).1, Verdict::Hold(HoldKind::InstallIncompatible));
    assert_eq!(seen[0].checkout.demand, None);
    let hold = holds.holds().into_values().next().expect("held");
    assert!(hold.detail.contains("a resync to 0.19.901 was interrupted"), "{}", hold.detail);
    assert!(hold.detail.contains("mix of two releases"), "{}", hold.detail);
}

/// A newer daemon started a resync on the default branch and did not finish
/// it. The files are a mix of two releases, so dispatch is held; the hold
/// asks for no roll, and this host never completes the run from its own
/// (older) payload.
#[test]
fn an_interrupted_newer_resync_is_held_and_demands_no_roll() {
    let fx = Fixture::new(Seed {
        version: RUNNING,
        current: true,
        ..STALE
    });
    let host = Host::new(&fx, "host-a");
    let mut holds = Holds::default();
    assert_eq!(verdicts(&hold_pass(&host, None, &mut holds)), (Verdict::Clear, Verdict::Clear));

    fx.push_from_seed("a resync to 0.19.950, interrupted", |seed| {
        write(
            &seed.join(INSTALL_METADATA_PATH),
            &interrupted(RUNNING, Some("0.19.772"), "0.19.950"),
        );
    });
    let before = fx.origin_head();
    host.advance(INTERVAL);
    let seen = hold_pass(&host, None, &mut holds);
    let held = Verdict::Hold(HoldKind::InstallIncompatible);
    // This host's checkout is still at the commit before the interruption.
    assert_eq!(verdicts(&seen), (held, Verdict::Clear));
    assert_eq!(seen[0].default_branch.demand, None, "an interrupted resync names no need");
    let hold = holds.holds().into_values().next().expect("held");
    assert_eq!((hold.kind, hold.copy), (HoldKind::InstallIncompatible, HeldCopy::DefaultBranch));
    assert!(hold.detail.contains("a resync to 0.19.950 was interrupted"), "{}", hold.detail);
    assert!(hold.detail.contains("mix of two releases"), "{}", hold.detail);
    assert_eq!(holds.demand(), None, "held without a roll demand: the ratchet guard stands");
    assert_eq!(fx.origin_head(), before, "and never completed from this older payload");

    // The same in this host's checkout (an interrupted CLI resync there).
    let own = fs::read_to_string(host.root.join(INSTALL_METADATA_PATH)).unwrap();
    write(
        &host.root.join(INSTALL_METADATA_PATH),
        &interrupted(RUNNING, Some("0.19.772"), "0.19.950"),
    );
    host.advance(INTERVAL);
    let seen = hold_pass(&host, None, &mut holds);
    assert_eq!(verdicts(&seen), (held, held));
    assert_eq!(seen[0].checkout.demand, None);
    assert_eq!(holds.demand(), None);

    // A host on that release finishes the run, and the checkout is repaired.
    fx.push_from_seed("the resync, finished", |seed| {
        write(&seed.join(INSTALL_METADATA_PATH), &metadata(RUNNING, Some("0.19.772")));
    });
    write(&host.root.join(INSTALL_METADATA_PATH), &own);
    host.advance(INTERVAL);
    assert_eq!(verdicts(&hold_pass(&host, None, &mut holds)), (Verdict::Clear, Verdict::Clear));
    assert!(holds.holds().is_empty(), "cleared on the first clean pass");
}

/// A W4 workspace whose remote starts failing is reported from its backoff.
/// It must stay the W4 it was found to be: the `requires_daemon` its roll
/// demand is made of, and the versions in the hold's detail. Losing them
/// made the demand "the release after this one", which can roll the host to
/// a release still below the real requirement, with no settle wait.
#[test]
fn a_w4_workspace_in_backoff_keeps_its_requirement_demand_and_detail() {
    let fx = Fixture::new(Seed {
        version: "0.19.900",
        requires: Some("0.19.890"),
        ..STALE
    });
    let host = Host::new(&fx, "host-a");
    // Only the default branch is W4, so the demand is its alone to carry.
    write(&host.root.join(INSTALL_METADATA_PATH), &metadata(RUNNING, Some("0.19.772")));
    let w4 = Verdict::Hold(HoldKind::DaemonTooOld);
    let healthy = hold_pass(&host, None, &mut Holds::default());
    assert_eq!(verdicts(&healthy), (w4, Verdict::Clear));
    let want = healthy[0].default_branch.clone();
    assert_eq!(want.demand, Some(v("0.19.890")));

    // The repo's remote starts refusing: a failure, and a backoff.
    let fault = super::super::heads::Fault::NotFound("no such repository".into());
    host.heads
        .faults
        .borrow_mut()
        .insert(host.root.clone(), fault);
    git(&host.root, &["remote", "set-url", "origin", "/nonexistent/origin.git"]);
    host.advance(INTERVAL);
    let failing = hold_pass(&host, None, &mut Holds::default());
    assert_eq!(host.memory.borrow().backoff[&host.root].failures, 1);
    assert_eq!(failing[0].default_branch, want, "the failing pass itself");

    // Inside the backoff nothing is read: the report is the remembered one.
    host.advance(Duration::from_secs(1));
    let waiting = host.pass();
    let report = only(&waiting);
    assert!(reason(report).starts_with("backoff until "), "{report:?}");
    assert_eq!(report.state, WState::W4);
    assert_eq!(report.installed.as_deref(), Some("0.19.900"));
    assert_eq!(report.requires_daemon.as_deref(), Some("0.19.890"));

    // A fresh `Holds`, so nothing is owed to what an earlier pass left.
    let mut holds = Holds::default();
    let seen = hold_pass(&host, None, &mut holds);
    assert_eq!(seen[0].default_branch, want, "same verdict, demand and detail as when healthy");
    assert_eq!(holds.demand().expect("still a roll demand").version, "0.19.890");
    let hold = holds.holds().into_values().next().unwrap();
    assert!(hold.detail.contains("0.19.890"), "{}", hold.detail);
    assert!(!hold.detail.contains("backoff"), "{}", hold.detail);
}

// ----------------------------------------------------------------------------
// #11052: behind but compatible, and the checkout re-judge
// ----------------------------------------------------------------------------

/// The floor roll: the default branch is one floor behind, its files differ,
/// and its `requires_daemon` is met. It is W3, so the resync still takes it,
/// but nothing is held while it waits.
#[test]
fn a_compatible_w3_repo_is_not_held_and_is_still_resynced() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    let floor = Some("0.19.850");
    let mut holds = Holds::default();
    let (check, seen) = hold_pass_in(&host, Mode::Check, floor, &mut holds);
    assert_eq!(only(&check).state, WState::W3);
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Clear));
    assert!(holds.holds().is_empty(), "no dispatch hold");
    assert_eq!(holds.demand(), None);
    // Still a resync candidate: the next writing pass resyncs it.
    let before = fx.origin_head();
    let pass = host.pass_with(Mode::Write, &|| Ok(()), floor);
    assert_eq!(only(&pass).state, WState::W0);
    assert_ne!(fx.origin_head(), before, "resynced");
}

/// #14015: a daemon at N+1 over installed files at N is behind but
/// compatible. It is named once for `status` and the log, it is still not
/// held, and it is named again only if it leaves that state and returns or
/// its installed version changes.
#[test]
fn a_behind_but_compatible_repo_is_named_once_and_still_not_held() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    let floor = Some("0.19.850");
    let mut holds = Holds::default();
    let behind = InstalledBehind {
        installed: STALE.version.to_string(),
        running: RUNNING.to_string(),
    };

    let (check, seen) = hold_pass_in(&host, Mode::Check, floor, &mut holds);
    assert_eq!(only(&check).state, WState::W3);
    assert_eq!(seen[0].default_branch.behind.as_deref(), Some(STALE.version));
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Clear), "still not held");
    assert!(holds.holds().is_empty(), "dispatch is not held");
    assert_eq!(holds.demand(), None, "and no roll is asked for");
    assert_eq!(
        holds.installed_behind().into_values().collect::<Vec<_>>(),
        std::slice::from_ref(&behind)
    );
    let first = holds.newly_behind();
    assert_eq!(first.len(), 1, "named once");
    assert_eq!(first[0].1.as_deref(), Some(REPO));
    assert_eq!(first[0].2, behind);

    // The same state again does not repeat.
    hold_pass_in(&host, Mode::Check, floor, &mut holds);
    assert!(holds.newly_behind().is_empty(), "not every pass");
    assert_eq!(holds.installed_behind().len(), 1, "but still shown");

    // Its installed version changes: named again.
    let mut moved = seen.clone();
    moved[0].default_branch = Finding::clear_behind(Some("0.19.801".to_string()));
    holds.step(&moved, v(RUNNING), host.now.get(), ALERT_AFTER);
    assert_eq!(holds.newly_behind().len(), 1);

    // The resync lands on the default branch. The checkout still carries the
    // old stamp until the checkout step moves it, so it is still behind.
    let (_, seen) = hold_pass_in(&host, Mode::Write, floor, &mut holds);
    assert_eq!(seen[0].default_branch.behind, None);
    assert_eq!(seen[0].checkout.behind.as_deref(), Some(STALE.version));
    assert_eq!(holds.installed_behind().len(), 1);
    let moved_back = holds.newly_behind();
    assert_eq!(moved_back.len(), 1, "now the checkout's version, which differs from the last");
    assert_eq!(moved_back[0].2.installed, STALE.version);
    assert!(holds.newly_behind().is_empty(), "and then not again");

    // Both copies current: nothing is shown.
    let mut current = seen;
    current[0].checkout = Finding::clear();
    holds.step(&current, v(RUNNING), host.now.get(), ALERT_AFTER);
    assert!(holds.installed_behind().is_empty());
    assert!(holds.newly_behind().is_empty());

    // It leaves the state and comes back: named again.
    let mut back = current;
    back[0].default_branch = Finding::clear_behind(Some(STALE.version.to_string()));
    holds.step(&back, v(RUNNING), host.now.get(), ALERT_AFTER);
    assert_eq!(holds.newly_behind().len(), 1, "re-entered");

    // A pass that could not judge the copy keeps what it was last found to be.
    let mut unknown = back;
    unknown[0].default_branch = Finding::unknown();
    holds.step(&unknown, v(RUNNING), host.now.get(), ALERT_AFTER);
    assert_eq!(holds.installed_behind().len(), 1);
    assert!(holds.newly_behind().is_empty());
}

/// #14409: a maintain-only root is refused dispatch by the registry mark, not
/// by a pass hold, so "dispatch is not held" would be false for it. It is not
/// reported as behind-but-compatible (neither the log nor `status` says so)
/// while marked, and is named once the mark clears. An unmarked repo in the
/// same state is still reported.
#[test]
fn a_maintain_only_repo_is_not_reported_as_behind_but_not_held() {
    use crate::workspace_hold::set_maintain_only_for_test;
    use crate::workspace_registry::{MaintainOnly, MaintainOnlySource};
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    let floor = Some("0.19.850");
    let mut holds = Holds::default();

    // Regression guard: unmarked, it is behind-but-compatible and named.
    let (_, seen) = hold_pass_in(&host, Mode::Check, floor, &mut holds);
    assert_eq!(seen[0].default_branch.behind.as_deref(), Some(STALE.version));
    assert_eq!(holds.installed_behind().len(), 1, "unmarked is reported");
    assert_eq!(holds.newly_behind().len(), 1, "and announced");

    // Marked: the same observation is neither shown nor announced.
    set_maintain_only_for_test(
        &host.root,
        Some(MaintainOnly {
            by: MaintainOnlySource::FleetStore,
            since: t0(),
        }),
    );
    holds.step(&seen, v(RUNNING), host.now.get(), ALERT_AFTER);
    assert!(holds.holds().is_empty(), "the registry mark is not a pass hold");
    assert!(holds.installed_behind().is_empty(), "maintain-only is not 'not held'");
    assert!(holds.newly_behind().is_empty(), "and is not announced as such");

    // The mark clears while it is still behind: reported again.
    set_maintain_only_for_test(&host.root, None);
    holds.step(&seen, v(RUNNING), host.now.get(), ALERT_AFTER);
    assert_eq!(holds.installed_behind().len(), 1);
    assert_eq!(holds.newly_behind().len(), 1, "named once the mark is gone");
}

/// A held repo is not also reported as merely behind: only a clear copy
/// carries the marker.
#[test]
fn a_held_w3_repo_is_not_reported_as_behind() {
    let fx = Fixture::new(Seed {
        requires: None,
        ..STALE
    });
    let host = Host::new(&fx, "host-a");
    let mut holds = Holds::default();
    let (_, seen) = hold_pass_in(&host, Mode::Check, Some("0.19.850"), &mut holds);
    assert_eq!(seen[0].default_branch.behind, None);
    assert!(holds.installed_behind().is_empty());
}

/// One copy behind-but-compatible and the other held (mid-resync, where the
/// two stamps disagree): the repo has a standing hold, so it is not also
/// reported as "behind, not held" (#14334). Either copy may be the held one.
#[test]
fn a_repo_with_one_copy_behind_and_the_other_held_is_not_reported_as_behind() {
    let held = Finding::install_incompatible("no requires_daemon".to_string());
    let behind = || Finding::clear_behind(Some(STALE.version.to_string()));
    for (default_branch, checkout, copy) in [
        (held.clone(), behind(), HeldCopy::DefaultBranch),
        (behind(), held.clone(), HeldCopy::Checkout),
    ] {
        let mut holds = Holds::default();
        let seen = [Observation {
            root: PathBuf::from("/work/mixed"),
            repo: Some(REPO.to_string()),
            default_branch,
            checkout,
        }];
        let now = chrono::Utc::now();
        holds.step(&seen, v(RUNNING), now, ALERT_AFTER);
        let hold = holds
            .holds()
            .into_values()
            .next()
            .expect("the repo is held");
        assert_eq!(hold.copy, copy);
        assert!(holds.installed_behind().is_empty(), "a held repo is not 'not held'");
        assert!(holds.newly_behind().is_empty(), "and is not announced as such");

        // The hold clears while the other copy is still behind: now it is.
        let mut cleared = seen.clone();
        cleared[0].default_branch = behind();
        cleared[0].checkout = behind();
        holds.step(&cleared, v(RUNNING), now, ALERT_AFTER);
        assert!(holds.holds().is_empty());
        assert_eq!(holds.installed_behind().len(), 1);
        assert_eq!(holds.newly_behind().len(), 1, "named once the hold is gone");
    }
}

/// The same repo with no `requires_daemon` on record: nothing vouches for
/// its files, so it is held until the resync lands.
#[test]
fn a_w3_repo_whose_requires_daemon_cannot_be_read_is_held() {
    let fx = Fixture::new(Seed {
        requires: None,
        ..STALE
    });
    let host = Host::new(&fx, "host-a");
    let mut holds = Holds::default();
    let (check, seen) = hold_pass_in(&host, Mode::Check, Some("0.19.850"), &mut holds);
    assert_eq!(only(&check).state, WState::W3);
    let held = Verdict::Hold(HoldKind::InstallIncompatible);
    assert_eq!(verdicts(&seen), (held, held));
    let hold = holds.holds().into_values().next().unwrap();
    assert_eq!((hold.kind, hold.copy), (HoldKind::InstallIncompatible, HeldCopy::DefaultBranch));
    assert!(hold.detail.contains("no requires_daemon"), "{}", hold.detail);
    assert_eq!(holds.demand(), None);
}

/// A checkout held for its old files clears in the same pass the checkout
/// step fast-forwards it: the step's moved roots are judged again at once.
#[test]
fn a_checkout_hold_clears_when_the_checkout_fast_forwards_in_the_same_pass() {
    use crate::fleet_sync::checkout_ff;
    let fx = Fixture::new(Seed {
        requires: None,
        ..STALE
    });
    let host = Host::new(&fx, "host-a");
    let floor = Some("0.19.850");
    let mut holds = Holds::default();
    // The writing pass resyncs the default branch; this host's checkout is
    // still the old install, and holds.
    let (pass, seen) = hold_pass_in(&host, Mode::Write, floor, &mut holds);
    assert_eq!(only(&pass).state, WState::W0);
    let held = Verdict::Hold(HoldKind::InstallIncompatible);
    assert_eq!(verdicts(&seen), (Verdict::Clear, held));
    let hold = holds.holds().into_values().next().unwrap();
    assert_eq!(hold.copy, HeldCopy::Checkout);

    // The checkout step of that same pass fast-forwards the checkout.
    let env = checkout_ff::Env {
        write: true,
        held: &|| None,
        gate_in_flight: &|_| false,
        hold: &|_| Some(checkout_ff::MoveHold::free()),
        network: true,
        backing_off: &|_| false,
        confirmed: &|_, _| None,
        breaker_open: &|| false,
        budget: None,
        elapsed: &|| Duration::ZERO,
        clock: &|| host.now.get(),
        pr_head: &|_, _| None,
        expected_origin: &|_| None,
    };
    let roots = [host.root.clone()];
    let moved = checkout_ff::run(&env, &roots, &mut checkout_ff::Memory::default());
    assert_eq!(moved.fast_forwarded(), roots, "{:?}", moved.checkouts);

    // And re-judges what it moved, without waiting for the next pass.
    let judge = super::super::hold::Judge {
        running: v(host.version),
        floor: floor.map(v),
        payload: &host.payload,
    };
    let seen = super::super::hold::checkout_observations(
        &judge,
        &moved.fast_forwarded(),
        Ok(()),
        &mut host.memory.borrow_mut(),
        &|_| Some(REPO.to_string()),
    );
    assert_eq!(verdicts(&seen), (Verdict::Unknown, Verdict::Clear));
    let events = holds.rejudge(&seen, v(host.version), host.now.get(), ALERT_AFTER);
    assert_eq!(events.iter().map(|e| e.event).collect::<Vec<_>>(), ["cleared"]);
    assert!(holds.holds().is_empty(), "cleared in the same pass");
}

/// #11186: a maintain-only workspace is maintained exactly like any other.
/// The pass resyncs it (it never asks about dispatch holds), the hold the
/// pass judges stays clear, and nothing raises a roll demand; dispatch is
/// refused all the while.
#[test]
fn a_maintain_only_workspace_is_still_resynced() {
    use crate::workspace_hold::{hold_for, set_maintain_only_for_test};
    use crate::workspace_registry::{MaintainOnly, MaintainOnlySource};
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    let mark = MaintainOnly {
        by: MaintainOnlySource::FleetStore,
        since: t0(),
    };
    set_maintain_only_for_test(&host.root, Some(mark));
    let commits = fx.origin_commits();

    let mut holds = Holds::default();
    let (pass, _) = hold_pass_in(&host, Mode::Write, None, &mut holds);
    assert_eq!(only(&pass).state, WState::W0, "{pass:?}");
    assert!(reason(only(&pass)).starts_with("resynced to v0.19.880"), "{pass:?}");
    assert_eq!(fx.origin_commits(), commits + 1, "resynced");
    assert!(holds.holds().is_empty(), "no pass hold");
    assert_eq!(holds.demand(), None, "no roll demand");
    assert_eq!(hold_for(&host.root).unwrap().kind, HoldKind::MaintainOnly);

    set_maintain_only_for_test(&host.root, None);
}

// ----------------------------------------------------------------------------
// #16408: a linked consumer whose link root is missing on this host
// ----------------------------------------------------------------------------

/// Make `host`'s checkout a linked consumer (#16387): `rel`, a real payload
/// directory, becomes a symlink to `target`.
fn link(host: &Host<'_>, rel: &str, target: &Path) {
    let path = host.root.join(rel);
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.is_dir() {
            fs::remove_dir_all(&path).unwrap();
        } else {
            fs::remove_file(&path).unwrap();
        }
    }
    std::os::unix::fs::symlink(target, &path).unwrap();
}

fn current() -> Seed {
    Seed {
        version: RUNNING,
        current: true,
        ..STALE
    }
}

/// The host has no link root: the consumer's committed link dangles, the
/// checkout copy is held with the root named, and the hold clears on the
/// next pass after the root exists. No roll demand, and the default branch,
/// which has no host-path copy, is not held.
#[test]
fn a_linked_checkout_whose_link_root_is_missing_is_held_and_names_it() {
    let fx = Fixture::new(current());
    let host = Host::new(&fx, "host-a");
    let mut holds = Holds::default();
    assert_eq!(verdicts(&hold_pass(&host, None, &mut holds)), (Verdict::Clear, Verdict::Clear));

    let root = fx.tmp.path().canonicalize().unwrap().join("2amlogic");
    let target = root.join("loom/stable/scripts");
    link(&host, ".loom/scripts", &target);
    host.advance(INTERVAL);
    let seen = hold_pass(&host, None, &mut holds);
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Hold(HoldKind::LinkRootMissing)));
    let hold = holds.holds().into_values().next().unwrap();
    assert_eq!((hold.kind, hold.copy), (HoldKind::LinkRootMissing, HeldCopy::Checkout));
    assert_eq!(holds.demand(), None, "never a roll demand");
    let detail = &seen[0].checkout.detail;
    assert!(
        detail.contains(&format!(
            ".loom/scripts is a symlink to {}, and {} does not exist on this host",
            target.display(),
            root.display()
        )),
        "{detail}"
    );

    // The root is provisioned: the next pass clears it.
    fs::create_dir_all(&target).unwrap();
    host.advance(INTERVAL);
    assert_eq!(verdicts(&hold_pass(&host, None, &mut holds)), (Verdict::Clear, Verdict::Clear));
    assert!(holds.holds().is_empty());
}

/// The root exists but the version directory the link points at does not:
/// the hold names the version directory, not the root.
#[test]
fn a_link_into_a_missing_version_dir_under_an_existing_root_names_the_version_dir() {
    let fx = Fixture::new(current());
    let host = Host::new(&fx, "host-a");
    let mut holds = Holds::default();
    let root = fx.tmp.path().canonicalize().unwrap().join("2amlogic");
    let version = root.join("loom/versions/0.19.900");
    fs::create_dir_all(root.join("loom/versions")).unwrap();
    link(&host, ".loom/roles", &version.join("roles"));

    let seen = hold_pass(&host, None, &mut holds);
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Hold(HoldKind::LinkRootMissing)));
    let detail = &seen[0].checkout.detail;
    assert!(
        detail.contains(&format!("{} does not exist on this host", version.display())),
        "{detail}"
    );
    assert!(
        !detail.contains(&format!("{} does not exist", root.display())),
        "the root exists: {detail}"
    );
}

/// The layout the consumer links through: `<root>/loom/<channel>` is itself
/// a symlink to `versions/<v>`. With that version gone, the hold names the
/// channel pointer and what it points at.
#[test]
fn a_link_through_a_dangling_channel_pointer_names_the_pointer_and_its_target() {
    let fx = Fixture::new(current());
    let host = Host::new(&fx, "host-a");
    let mut holds = Holds::default();
    let root = fx.tmp.path().canonicalize().unwrap().join("2amlogic");
    fs::create_dir_all(root.join("loom")).unwrap();
    std::os::unix::fs::symlink("versions/0.19.900", root.join("loom/stable")).unwrap();
    link(&host, ".loom/scripts", &root.join("loom/stable/scripts"));

    let seen = hold_pass(&host, None, &mut holds);
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Hold(HoldKind::LinkRootMissing)));
    let detail = &seen[0].checkout.detail;
    assert!(
        detail.contains(&format!(
            "{} (a symlink to versions/0.19.900) does not resolve on this host",
            root.join("loom/stable").display()
        )),
        "{detail}"
    );
}

/// Copy mode: every payload path is a real directory, and a host with no
/// link root holds nothing. The default install is unaffected.
#[test]
fn a_copy_mode_checkout_is_never_held_by_the_link_rule() {
    use crate::fleet_sync::workspace_resync::hold::{dangling_link, LINKED_PATHS};
    let fx = Fixture::new(current());
    let host = Host::new(&fx, "host-a");
    let mut holds = Holds::default();
    for rel in LINKED_PATHS {
        let linked = host
            .root
            .join(rel)
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink());
        assert!(!linked, "{rel} is a real path in copy mode");
    }
    assert_eq!(verdicts(&hold_pass(&host, None, &mut holds)), (Verdict::Clear, Verdict::Clear));
    assert!(holds.holds().is_empty());
    assert!(dangling_link(&host.root).is_none());
}

/// Edges of the judgement itself. A loop is as absent as a missing root and
/// is held; a relative target through `..` names the missing root; a link
/// that resolves, directly or through another link, holds nothing; and a
/// plain or absent path is not this rule's business.
#[test]
fn dangling_link_judges_loops_relative_targets_and_resolving_links() {
    use crate::fleet_sync::workspace_resync::hold::dangling_link;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let loom = root.join(".loom");
    fs::create_dir_all(&loom).unwrap();
    let symlink = |target: &Path, at: &Path| std::os::unix::fs::symlink(target, at).unwrap();

    assert!(dangling_link(&root).is_none(), "nothing installed");
    fs::create_dir_all(loom.join("scripts")).unwrap();
    assert!(dangling_link(&root).is_none(), "a real directory");

    fs::remove_dir_all(loom.join("scripts")).unwrap();
    symlink(Path::new("../2amlogic/loom/stable/scripts"), &loom.join("scripts"));
    let detail = dangling_link(&root).unwrap();
    assert!(
        detail.contains("../2amlogic/loom/stable/scripts")
            && detail.contains(&format!(
                "{} does not exist on this host",
                root.join("2amlogic").display()
            )),
        "{detail}"
    );

    fs::remove_file(loom.join("scripts")).unwrap();
    symlink(Path::new("roles"), &loom.join("scripts"));
    symlink(Path::new("scripts"), &loom.join("roles"));
    let detail = dangling_link(&root).unwrap();
    assert!(
        detail.contains(".loom/scripts is a symlink to roles")
            && detail.contains("does not resolve on this host"),
        "{detail}"
    );

    fs::remove_file(loom.join("scripts")).unwrap();
    fs::remove_file(loom.join("roles")).unwrap();
    let link_root = root.join("2amlogic/loom");
    fs::create_dir_all(link_root.join("versions/1/scripts")).unwrap();
    symlink(Path::new("versions/1"), &link_root.join("stable"));
    symlink(&link_root.join("stable/scripts"), &loom.join("scripts"));
    assert!(dangling_link(&root).is_none(), "resolves through the channel pointer");
}
