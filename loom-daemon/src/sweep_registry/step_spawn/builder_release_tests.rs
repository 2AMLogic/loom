//! #18064: a finished Builder step edits its own lease comment into the yield
//! record, and every reader of the lease markers reads that comment as
//! released.

use super::builder_terminal_cleanup::{admission, finish, fixture, MINE};
use super::*;
use crate::claim_reconciliation::forge::{fetch_freshest_lease_updated_at, LeaseProbe};
use crate::cli::lease_co_occupancy::{LeaseRecord, LeaseRow};
use crate::cli::lease_fence::{self, Lease};
use crate::cli::lease_renew::{
    renew_for_key, renew_once, Comment, Listing, OnceRequest, Outcome, PatchFailure, RenewForge,
};
use crate::cli::lease_renewer::{self, Key, Store, STATE_DIR_ENV};
use crate::forge_check_claim::{self as guard, parse_lease_rows};

/// The stored comments, one JSON object each.
fn rows(store: &Path) -> Vec<serde_json::Value> {
    stored_comments(store)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn bodies(store: &Path) -> Vec<String> {
    rows(store)
        .iter()
        .map(|row| row["body"].as_str().unwrap().to_string())
        .collect()
}

fn invocations(ws: &Path) -> Vec<String> {
    std::fs::read_to_string(ws.join("gh-invocations.log"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

/// Comments the forge was asked to create.
fn creations(ws: &Path) -> usize {
    invocations(ws)
        .iter()
        .filter(|l| l.starts_with("issue comment ") || l.starts_with("api -X POST "))
        .count()
}

/// A claimed and finished Builder step: the workspace's store holds its
/// released lease.
fn released(ws: &Path) -> (SweepRegistry, PathBuf) {
    let (mut reg, store) = fixture(ws);
    builder_claim(&mut reg, MINE).unwrap();
    finish(&mut reg);
    (reg, store)
}

#[test]
#[serial]
fn a_builder_step_that_claims_runs_and_releases_creates_one_comment() {
    let dir = tempdir().unwrap();
    let (reg, store) = released(dir.path());

    assert_eq!(creations(dir.path()), 1, "{:?}", invocations(dir.path()));
    let yielded = format!(
        "<!-- loom:lease-yield host={} sweep={MINE} earliest_host=terminal \
         earliest_sweep=terminal -->",
        reg.published_host_id()
    );
    assert_eq!(bodies(&store), [yielded]);
    assert_eq!(rows(&store)[0]["id"], 1, "the step's own comment, edited");
}

/// The lease and yield rules as a daemon from before #18064 applies them,
/// copied here rather than called, so a later change to the parsers cannot
/// hide a break in a rolling upgrade.
fn old_live_pairs(bodies: &[String]) -> Vec<(String, String)> {
    let yielded: Vec<(String, String)> = bodies
        .iter()
        .filter_map(|body| {
            let rest = body
                .lines()
                .next()?
                .strip_prefix("<!-- loom:lease-yield host=")?;
            let (host, rest) = rest.split_once(" sweep=")?;
            Some((host.to_string(), rest.split_whitespace().next()?.to_string()))
        })
        .collect();
    bodies
        .iter()
        .filter_map(|body| {
            let rest = body
                .lines()
                .next()?
                .strip_prefix("<!-- loom:lease host=")?
                .strip_suffix(" -->")?;
            let (host, sweep) = rest.split_once(" sweep=")?;
            Some((host.to_string(), sweep.to_string()))
        })
        .filter(|pair| !yielded.contains(pair))
        .collect()
}

#[test]
#[serial]
fn a_daemon_from_before_the_edit_reads_the_edited_comment_as_released() {
    let dir = tempdir().unwrap();
    let (mut reg, store) = fixture(dir.path());
    builder_claim(&mut reg, MINE).unwrap();
    assert_eq!(old_live_pairs(&bodies(&store)).len(), 1, "the rules see a lease");
    finish(&mut reg);

    let after = bodies(&store);
    assert!(old_live_pairs(&after).is_empty(), "{after:?}");
    // Its claim reconciliation, renewer and fence select lease comments by
    // this prefix alone.
    assert!(!after
        .iter()
        .any(|body| body.starts_with("<!-- loom:lease host=")));
}

#[test]
#[serial]
fn claim_ordering_and_admission_read_the_edited_comment_as_released() {
    let dir = tempdir().unwrap();
    let (mut reg, store) = released(dir.path());

    assert!(reg
        .read_order_lease_comments(BUILDER_ITEM)
        .unwrap()
        .is_empty());
    assert!(reg.read_lease_comments(BUILDER_ITEM).unwrap().is_empty());
    let verdict = admission(&reg);
    assert_eq!(verdict.code, guard::EX_SAFE_TO_CLAIM, "{verdict:?}");
    // The next claimant is not behind the released lease's earlier comment id.
    builder_claim(&mut reg, "step-builder-12133-next").unwrap();
    assert_eq!(rows(&store).len(), 2);
}

#[test]
#[serial]
fn the_fence_reads_the_edited_comment_as_released() {
    let dir = tempdir().unwrap();
    let (reg, store) = released(dir.path());
    let records: Vec<LeaseRecord> = parse_lease_rows(&stored_comments(&store))
        .into_iter()
        .map(|row: LeaseRow| LeaseRecord { id: Some(1), row })
        .collect();
    let argv = [BUILDER_ITEM.to_string(), "--sweep-id".into(), MINE.into()];
    let request = lease_fence::Request::parse(&argv).unwrap();
    let resolved = lease_fence::resolve(&request, reg.published_host_id(), &|_| None).unwrap();

    let (verdict, notes) = lease_fence::check_lease(
        &resolved,
        Some(&records),
        Utc::now().timestamp(),
        None,
        |_, _, _, _| None,
    );

    assert!(matches!(verdict, Lease::Pass), "{notes:?}");
    assert!(notes[0].contains("no lease comment found"), "{notes:?}");
}

#[test]
#[serial]
fn claim_reconciliation_reads_the_edited_comment_as_released() {
    let dir = tempdir().unwrap();
    let (mut reg, _) = fixture(dir.path());
    let gh = reg.resolved_gh();
    builder_claim(&mut reg, MINE).unwrap();
    assert!(matches!(
        fetch_freshest_lease_updated_at(&gh, dir.path(), BUILDER_ITEM),
        LeaseProbe::Found(_)
    ));
    finish(&mut reg);
    assert!(matches!(
        fetch_freshest_lease_updated_at(&gh, dir.path(), BUILDER_ITEM),
        LeaseProbe::NotFound
    ));
}

/// The stub forge's comments as the renewer lists them.
struct StoreForge {
    store: PathBuf,
    patches: Vec<u64>,
    delay: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
}

impl RenewForge for StoreForge {
    fn comments(
        &mut self,
        _issue: u64,
        _window: Option<&str>,
        _notes: &mut Vec<String>,
    ) -> std::result::Result<Listing, ()> {
        let comments: Vec<Comment> = rows(&self.store).iter().filter_map(Comment::of).collect();
        let listed = comments.len();
        Ok(Listing { comments, listed })
    }

    fn issue_state(&mut self, _issue: u64, _notes: &mut Vec<String>) -> Option<String> {
        Some("open".to_string())
    }

    fn patch(
        &mut self,
        _issue: u64,
        comment_id: u64,
        body: &str,
        _notes: &mut Vec<String>,
    ) -> std::result::Result<(), PatchFailure> {
        self.patches.push(comment_id);
        if let Some((started, resume)) = self.delay.take() {
            started.send(()).unwrap();
            resume.recv().unwrap();
            // The old request lands after cleanup. Replace only its target,
            // preserving any other comment the forge accepted in the meantime.
            let mut listing = rows(&self.store);
            let row = listing
                .iter_mut()
                .find(|row| row["id"] == comment_id)
                .unwrap();
            row["body"] = body.into();
            let text: String = listing.iter().map(|row| format!("{row}\n")).collect();
            std::fs::write(&self.store, text).unwrap();
        }
        Ok(())
    }
}

/// A renewer that wakes after the edit finds no lease to PATCH, with or
/// without the comment id it cached from the cycle before.
#[test]
#[serial]
fn a_renewer_waking_after_the_edit_does_not_turn_it_back_into_a_lease() {
    let dir = tempdir().unwrap();
    let (reg, store) = released(dir.path());
    let before = bodies(&store);
    for cached in [None, Some("1@2026-01-01T00:00:00Z".to_string())] {
        let mut forge = StoreForge {
            store: store.clone(),
            patches: Vec::new(),
            delay: None,
        };
        let outcome = renew_once(
            &OnceRequest {
                issue: u64::from(BUILDER_ITEM),
                host: Some(reg.published_host_id()),
                sweep_id: Some(MINE.to_string()),
                cached: cached.clone(),
            },
            &mut forge,
            Utc::now(),
            &mut Vec::new(),
        );
        assert_eq!(outcome, Outcome::NoLease, "cached={cached:?}");
        assert!(forge.patches.is_empty(), "cached={cached:?}");
    }
    assert_eq!(bodies(&store), before);
}

#[test]
#[serial]
fn a_delayed_renewal_patch_cannot_undo_the_terminal_yield() {
    let dir = tempdir().unwrap();
    let (mut reg, store) = fixture(dir.path());
    builder_claim(&mut reg, MINE).unwrap();
    let key = reg.builder_lease_key(BUILDER_ITEM, MINE);
    let request = OnceRequest {
        issue: key.issue,
        host: Some(key.host.clone()),
        sweep_id: Some(key.sweep.clone()),
        cached: None,
    };
    let (started, pending) = std::sync::mpsc::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    let mut forge = StoreForge {
        store: store.clone(),
        patches: Vec::new(),
        delay: Some((started, wait)),
    };
    std::thread::scope(|scope| {
        let renewal = scope.spawn(|| {
            renew_for_key(&Store::from_env(), &key, &request, &mut forge, &mut Vec::new())
        });
        pending.recv_timeout(Duration::from_secs(10)).unwrap();
        let released = reg.yield_finished_builder_lease(BUILDER_ITEM, MINE, "exited");
        resume.send(()).unwrap();
        assert!(released);
        assert!(matches!(renewal.join().unwrap(), Outcome::Renewed { .. }));
    });

    let after = bodies(&store);
    assert_eq!(after.len(), 2, "{after:?}");
    assert!(after[0].contains("loom:lease-renewed"), "{after:?}");
    assert!(after[1].starts_with("<!-- loom:lease-yield host="), "{after:?}");
    assert!(old_live_pairs(&after).is_empty());
    assert!(reg
        .read_order_lease_comments(BUILDER_ITEM)
        .unwrap()
        .is_empty());
    assert!(reg.yield_finished_builder_lease(BUILDER_ITEM, MINE, "exited"));
    assert_eq!(bodies(&store), after);
}

#[test]
#[serial]
fn automatic_cleanup_tombstones_but_never_signals_an_unverified_owner() {
    for identity_known in [false, true] {
        let dir = tempdir().unwrap();
        let (mut reg, _) = fixture(dir.path());
        builder_claim(&mut reg, MINE).unwrap();
        let key = reg.builder_lease_key(BUILDER_ITEM, MINE);
        let store = Store::from_env();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let ident = |pid| {
            if identity_known {
                lease_renewer::start_identity(pid).unwrap()
            } else {
                String::new()
            }
        };
        lease_renewer::claim(
            &store,
            &key,
            child.id(),
            "owner",
            &ident,
            &lease_renewer::owner_is_live,
        )
        .unwrap();
        assert!(reg.yield_finished_builder_lease(BUILDER_ITEM, MINE, "exited"));
        assert!(child.try_wait().unwrap().is_none(), "cleanup signalled an unrelated child");
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(
            lease_renewer::check(&store, &key, "owner", Some("open")).0,
            lease_renewer::EXIT_STOP
        );
    }
}

/// The step's own renewer is stopped before the comment is edited.
#[test]
#[serial]
fn the_steps_renewer_is_stopped_before_the_edit() {
    let dir = tempdir().unwrap();
    let state = dir.path().join("renewers");
    let _state = crate::env_test_support::EnvGuard::set(STATE_DIR_ENV, &state);
    let (mut reg, _) = fixture(dir.path());
    builder_claim(&mut reg, MINE).unwrap();
    let key = |sweep: &str| Key {
        repo: lease_renewer::repo_identity(
            std::env::var("LOOM_REPO").ok().as_deref(),
            &std::fs::canonicalize(dir.path()).unwrap(),
        ),
        host: reg.published_host_id(),
        sweep: sweep.to_string(),
        issue: u64::from(BUILDER_ITEM),
    };
    // Pids above the kernel's maximum: recorded as owners, never signalled.
    for (sweep, pid) in [(MINE, 4_194_305), ("another-sweep", 4_194_306)] {
        lease_renewer::claim(
            &Store::from_env(),
            &key(sweep),
            pid,
            sweep,
            &|_| String::new(),
            &|_, _| true,
        )
        .unwrap();
    }
    let fake = dir.path().join("fake-gh.sh");
    let script = std::fs::read_to_string(&fake).unwrap();
    let at_edit = dir.path().join("owners-at-edit");
    let snapshot = format!(
        "{COMMENT_EDIT_ARM}cat '{}'/*.owner > '{}'\n",
        state.display(),
        at_edit.display()
    );
    std::fs::write(&fake, script.replacen(COMMENT_EDIT_ARM, &snapshot, 1)).unwrap();

    finish(&mut reg);

    let records = Store::from_env().all();
    for (_, record) in &records {
        assert_eq!(record.released, record.sweep == MINE, "{record:?}");
    }
    assert_eq!(records.len(), 2);
    let at_edit = std::fs::read_to_string(at_edit).unwrap();
    assert!(at_edit.contains("\"released\":true"), "{at_edit}");
}

/// A lease the forge will not edit still gets its yield posted.
#[test]
#[serial]
fn a_lease_that_cannot_be_edited_gets_the_yield_posted() {
    let dir = tempdir().unwrap();
    let (mut reg, store) = fixture(dir.path());
    builder_claim(&mut reg, MINE).unwrap();
    break_gh_arm(dir.path(), COMMENT_EDIT_ARM);
    finish(&mut reg);

    let after = bodies(&store);
    assert_eq!(creations(dir.path()), 2);
    assert_eq!(after.len(), 2, "{after:?}");
    assert!(after[0].starts_with("<!-- loom:lease host="), "{after:?}");
    assert!(after[1].starts_with("<!-- loom:lease-yield host="), "{after:?}");
    assert!(old_live_pairs(&after).is_empty(), "{after:?}");
    assert_eq!(admission(&reg).code, guard::EX_SAFE_TO_CLAIM);
}

/// Host and sweep must both match: a peer's lease under either half is left
/// exactly as it was.
#[test]
#[serial]
fn only_the_steps_own_lease_comment_is_edited() {
    let dir = tempdir().unwrap();
    let (mut reg, store) = fixture(dir.path());
    builder_claim(&mut reg, MINE).unwrap();
    let own = rows(&store).remove(0);
    let host = reg.published_host_id();
    let peers = [
        format!("<!-- loom:lease host=peer-host sweep={MINE} -->"),
        format!("<!-- loom:lease host={host} sweep=step-builder-12133-other -->"),
    ];
    let mut listing = format!("{own}\n");
    for (body, id) in peers.iter().zip(2..) {
        let mut peer = own.clone();
        peer["id"] = id.into();
        peer["body"] = body.clone().into();
        listing.push_str(&format!("{peer}\n"));
    }
    std::fs::write(&store, listing).unwrap();

    finish(&mut reg);

    let after = bodies(&store);
    assert!(after[0].starts_with("<!-- loom:lease-yield host="), "{after:?}");
    assert_eq!(after[1..], peers);
    let edits: Vec<String> = invocations(dir.path())
        .into_iter()
        .filter(|l| l.starts_with("api -X PATCH "))
        .collect();
    assert_eq!(edits.len(), 1, "{edits:?}");
    assert!(edits[0].contains("/issues/comments/1 "), "{edits:?}");
}
