//! Tests for the workspace resync (#10718).
//!
//! Real git, in temp dirs only: a bare `origin`, a `seed` clone that stands
//! for everyone else pushing to it, and one clone per "host". The forge (the
//! claim ref) is the in-memory `FakeRefForge` behind the fleet store's
//! transport seams, and its batched head query is the in-memory `ForgeHeads`
//! (see `workspace_resync_heads.rs`). The payload is a small synthetic
//! `defaults/` tree. No network, no `gh`, no registered workspace.

use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use serde_json::json;
use tempfile::TempDir;

use super::git::{resync_message, WORKTREE_PREFIX};
use super::*;
use crate::alerts::ledger::Ledger;
use crate::alerts::State;
use crate::fleet_store::resync_claim::test_support::{FakeRefForge, Fault, Shared};
use crate::fleet_store::resync_claim::{claim_message, CLAIM_REF};
use crate::fleet_sync::workspace_resync::waiver::Waived;
use crate::init::payload::{resync_workspace_with, ResyncOutcome, Stamp};
use crate::install_compat::INSTALL_METADATA_PATH;
use crate::test_git_helpers::run as git;

const RUNNING: &str = "0.19.880";
const REPO: &str = "acme/app";
const INTERVAL: Duration = Duration::from_secs(60);

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 8, 12, 0, 0).unwrap()
}

fn v(s: &str) -> Version {
    Version::parse(s).unwrap()
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// A `defaults/` tree touching every payload surface. `new` is the release
/// the daemon under test runs: one script changed, one doc added.
fn defaults(root: &Path, new: bool) -> PathBuf {
    let d = root.join(if new { "defaults-new" } else { "defaults-old" });
    write(&d.join(".loom-README.md"), "readme\n");
    write(&d.join("pricing.json"), "{}\n");
    write(&d.join("roles/builder.md"), "builder\n");
    write(
        &d.join("scripts/a.sh"),
        if new {
            "#!/bin/sh\necho new\n"
        } else {
            "#!/bin/sh\necho old\n"
        },
    );
    write(&d.join("hooks/h.sh"), "#!/bin/sh\n");
    write(&d.join("docs/d.md"), "doc\n");
    if new {
        write(&d.join("docs/new.md"), "new in this release\n");
    }
    write(&d.join("runtimes/r.json"), "{}\n");
    write(&d.join(".loom/bin/loom"), "#!/bin/sh\n");
    write(&d.join(".claude/commands/loom/builder.md"), "cmd\n");
    d
}

fn payload_from(defaults: &Path) -> Payload {
    payload_at(defaults, RUNNING)
}

fn payload_at(defaults: &Path, version: &str) -> Payload {
    Payload::from_defaults(
        defaults.to_path_buf(),
        Stamp {
            version: v(version),
            commit: Some("a".repeat(40)),
            requires_daemon: "0.19.772".to_string(),
            release_build: true,
        },
    )
}

/// How the repo looks before the daemon under test meets it.
#[derive(Clone, Copy)]
struct Seed {
    /// Recorded `loom_version`.
    version: &'static str,
    /// Recorded `requires_daemon`, if any.
    requires: Option<&'static str>,
    /// Installed from the release under test (so the payload diff is empty).
    current: bool,
    /// The repo ignores `.loom/bin/`, so that payload file is never tracked.
    ignore_bin: bool,
}

const STALE: Seed = Seed {
    version: "0.19.800",
    requires: Some("0.19.772"),
    current: false,
    ignore_bin: false,
};

struct Fixture {
    tmp: TempDir,
    origin: PathBuf,
    seed: PathBuf,
    new_defaults: PathBuf,
    forge: Rc<FakeRefForge>,
}

fn metadata(version: &str, requires: Option<&str>) -> String {
    let requires =
        requires.map_or_else(String::new, |r| format!("  \"requires_daemon\": \"{r}\",\n"));
    format!(
        "{{\n  \"loom_version\": \"{version}\",\n{requires}  \"install_date\": \"2026-01-01\",\n  \
         \"installed_files\": []\n}}\n"
    )
}

impl Fixture {
    fn new(seed: Seed) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let old = defaults(&root, false);
        let new = defaults(&root, true);
        let origin = root.join("origin.git");
        fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "--quiet", "--bare", "-b", "main"]);
        // A developer's global hooksPath must not disable the hook the
        // branch-protection test installs.
        git(&origin, &["config", "core.hooksPath", "hooks"]);

        let work = root.join("seed");
        fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "--quiet", "-b", "main"]);
        identify(&work);
        git(&work, &["remote", "add", "origin", &origin.to_string_lossy()]);
        write(&work.join("README.md"), "an app\n");
        let ignore = if seed.ignore_bin {
            ".loom/worktrees/\n.loom/bin/\n"
        } else {
            ".loom/worktrees/\n"
        };
        write(&work.join(".gitignore"), ignore);
        // Install through the resync itself (it is the installer's own
        // payload step), then put the stamp the case wants on top.
        write(&work.join(INSTALL_METADATA_PATH), &metadata("0.19.0", None));
        let from = if seed.current { &new } else { &old };
        let installed = resync_workspace_with(&payload_from(from), &work).unwrap();
        assert!(matches!(installed, ResyncOutcome::Applied { .. }), "{installed:?}");
        write(&work.join(INSTALL_METADATA_PATH), &metadata(seed.version, seed.requires));
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "--quiet", "-m", "install loom"]);
        git(&work, &["push", "--quiet", "origin", "HEAD:refs/heads/main"]);
        Self {
            tmp,
            origin,
            seed: work,
            new_defaults: new,
            forge: Rc::new(FakeRefForge::new()),
        }
    }

    /// A host's clone of the repo: a registered workspace.
    fn clone_as(&self, name: &str) -> PathBuf {
        let root = self.tmp.path().canonicalize().unwrap().join(name);
        git(
            self.tmp.path(),
            &[
                "clone",
                "--quiet",
                &self.origin.to_string_lossy(),
                &root.to_string_lossy(),
            ],
        );
        identify(&root);
        root
    }

    fn origin_head(&self) -> String {
        git(&self.origin, &["rev-parse", "refs/heads/main"])
    }

    fn origin_commits(&self) -> usize {
        git(&self.origin, &["rev-list", "--count", "refs/heads/main"])
            .parse()
            .unwrap()
    }

    fn origin_file(&self, path: &str) -> String {
        git(&self.origin, &["show", &format!("refs/heads/main:{path}")])
    }

    /// Someone else changes the default branch: `edit` runs in the seed
    /// clone at origin's head, and the result is pushed.
    fn push_from_seed(&self, message: &str, edit: impl FnOnce(&Path)) {
        git(&self.seed, &["pull", "--quiet", "--ff-only", "origin", "main"]);
        edit(&self.seed);
        git(&self.seed, &["add", "-A"]);
        git(&self.seed, &["commit", "--quiet", "-m", message]);
        git(&self.seed, &["push", "--quiet", "origin", "HEAD:refs/heads/main"]);
    }

    /// Someone else performs exactly the resync the daemon would.
    fn resync_from_seed(&self) {
        let payload = payload_from(&self.new_defaults);
        self.push_from_seed("resync by someone else", |seed| {
            let outcome = resync_workspace_with(&payload, seed).unwrap();
            assert!(matches!(outcome, ResyncOutcome::Applied { .. }), "{outcome:?}");
        });
    }
}

fn identify(repo: &Path) {
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "user.name", "test"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
}

/// One host: a clone, what it remembers, and its gate.
struct Host<'f> {
    fx: &'f Fixture,
    name: &'static str,
    root: PathBuf,
    memory: RefCell<Memory>,
    /// The version this host runs.
    version: &'static str,
    payload: LazyPayload,
    unpacked: Rc<Cell<u32>>,
    now: Cell<DateTime<Utc>>,
    /// How many workspaces a pass may classify before its time budget counts
    /// as spent.
    budget: Cell<u32>,
    /// Runs once, after this host has classified and just before it asks for
    /// the claim: the moment another writer can slip in.
    before_claim: RefCell<Option<Box<dyn FnOnce() + 'f>>>,
    /// The forge's batched head query, and whether the pass is past its
    /// deadline.
    heads: head_check::ForgeHeads,
    overdue: Cell<bool>,
    /// What the daemon-owned landing answers, and every `(repo, PR)` it was
    /// asked about (#13268).
    landing: RefCell<Landed>,
    /// What the waiver landing answers, and every `(repo, PR)` it was asked.
    waiver: RefCell<Waived>,
    waived: RefCell<Vec<(String, u32)>>,
    landed: RefCell<Vec<(String, u32)>>,
}

impl<'f> Host<'f> {
    fn new(fx: &'f Fixture, name: &'static str) -> Self {
        Self::running(fx, name, RUNNING, fx.new_defaults.clone())
    }

    /// A host running `version`, whose binary embeds `defaults`.
    fn running(
        fx: &'f Fixture,
        name: &'static str,
        version: &'static str,
        defaults: PathBuf,
    ) -> Self {
        let unpacked = Rc::new(Cell::new(0));
        let count = unpacked.clone();
        Self {
            fx,
            name,
            root: fx.clone_as(name),
            memory: RefCell::new(Memory::default()),
            version,
            payload: LazyPayload::new(move || {
                count.set(count.get() + 1);
                Ok(payload_at(&defaults, version))
            }),
            unpacked,
            now: Cell::new(t0()),
            budget: Cell::new(u32::MAX),
            before_claim: RefCell::new(None),
            heads: head_check::ForgeHeads::default(),
            overdue: Cell::new(false),
            landing: RefCell::new(Landed::Waiting("no Judge approval".to_string())),
            waiver: RefCell::new(Waived::Lane("waiver proof failed: not exercised".to_string())),
            waived: RefCell::new(Vec::new()),
            landed: RefCell::new(Vec::new()),
        }
    }

    /// Move this host's clock forward.
    fn advance(&self, by: Duration) {
        self.now
            .set(self.now.get() + ChronoDuration::from_std(by).unwrap());
    }

    /// A pass in `Mode::Write` on a host in H0.
    fn pass(&self) -> WorkspacePass {
        self.pass_with(Mode::Write, &|| Ok(()), None)
    }

    fn pass_with(
        &self,
        mode: Mode,
        gate: &dyn Fn() -> std::result::Result<(), NotCurrent>,
        floor: Option<&str>,
    ) -> WorkspacePass {
        self.pass_over(std::slice::from_ref(&self.root), mode, gate, floor)
    }

    fn pass_over(
        &self,
        roots: &[PathBuf],
        mode: Mode,
        gate: &dyn Fn() -> std::result::Result<(), NotCurrent>,
        floor: Option<&str>,
    ) -> WorkspacePass {
        let forge = self.fx.forge.clone();
        let classified = Cell::new(0);
        let env = Env {
            host: self.name,
            running: v(self.version),
            floor: floor.map(v),
            interval: INTERVAL,
            payload: &self.payload,
            nwo: &|root| (!root.join(".not-github").exists()).then(|| REPO.to_string()),
            may_write: &|root, _| {
                if root.join(".read-only-credential").exists() {
                    Err("the credential has READ on acme/app, not WRITE".to_string())
                } else {
                    Ok(())
                }
            },
            forge: &move |_, _| -> Box<dyn ClaimForge> {
                let hook = self.before_claim.borrow_mut().take();
                if let Some(hook) = hook {
                    hook();
                }
                Box::new(Shared(forge.clone()))
            },
            gate,
            clock: &|| self.now.get(),
            spent: &|| {
                classified.set(classified.get() + 1);
                classified.get() > self.budget.get()
            },
            overdue: &|| self.overdue.get(),
            heads: &|asks| self.heads.answer(asks),
            land: &|_, nwo, pr| {
                self.landed.borrow_mut().push((nwo.to_string(), pr));
                self.landing.borrow().clone()
            },
            waive: &|_, nwo, pr| {
                self.waived.borrow_mut().push((nwo.to_string(), pr));
                self.waiver.borrow().clone()
            },
        };
        run(&env, roots, mode, &mut self.memory.borrow_mut())
    }

    fn resync_worktrees(&self) -> Vec<String> {
        fs::read_dir(self.root.join(".loom/worktrees"))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with(WORKTREE_PREFIX))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// The gate is read at the start of a pass, immediately before the claim and
/// immediately before each push: which call of a pass's gate each one is.
const AT_CLAIM: u32 = 2;
const AT_PUSH: u32 = 3;

fn only(pass: &WorkspacePass) -> &WorkspaceReport {
    assert_eq!(pass.workspaces.len(), 1, "{pass:?}");
    &pass.workspaces[0]
}

fn reason(report: &WorkspaceReport) -> &str {
    report.reason.as_deref().unwrap_or("")
}

/// What a pass asked the network: `(head queries, ls-remotes, fetches)`.
fn network(pass: &WorkspacePass) -> (u32, u32, u32) {
    (pass.head_queries, pass.probes, pass.fetches)
}

// ----------------------------------------------------------------------------
// The host gate
// ----------------------------------------------------------------------------

fn h0() -> HostGateInputs {
    HostGateInputs {
        release_build: true,
        release_verified: true,
        verified: true,
        ..HostGateInputs::default()
    }
}

#[test]
fn the_host_gate_names_each_reason() {
    assert_eq!(host_gate(&h0()), Ok(()));
    type Set = fn(&mut HostGateInputs);
    let table: [(Set, NotCurrent); 9] = [
        (|i| i.draining = true, NotCurrent::Draining),
        (|i| i.resume_pending = true, NotCurrent::ResumePending),
        (|i| i.staged = true, NotCurrent::Staged),
        (|i| i.roll_pending = true, NotCurrent::RollPending),
        (|i| i.stalled = true, NotCurrent::Stalled),
        (|i| i.below_floor = true, NotCurrent::FloorBelow),
        (|i| i.verified = false, NotCurrent::Unverified),
        (|i| i.release_build = false, NotCurrent::NotAReleaseBuild),
        (|i| i.release_verified = false, NotCurrent::ReleaseUnverified),
    ];
    for (set, expected) in table {
        let mut inputs = h0();
        set(&mut inputs);
        assert_eq!(host_gate(&inputs), Err(expected));
    }
    // A build that is no release outranks everything: it is not a state the
    // host will leave. One whose tag is not confirmed yet comes next.
    let mut inputs = h0();
    inputs.release_build = false;
    inputs.release_verified = false;
    inputs.draining = true;
    assert_eq!(host_gate(&inputs), Err(NotCurrent::NotAReleaseBuild));
    inputs.release_build = true;
    assert_eq!(host_gate(&inputs), Err(NotCurrent::ReleaseUnverified));
    assert!(NotCurrent::ReleaseUnverified.is_about_the_build());
    assert!(!NotCurrent::Draining.is_about_the_build());
}

#[test]
fn a_host_that_is_not_h0_reports_and_never_claims() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    let before = fx.origin_head();
    for why in [
        NotCurrent::Draining,
        NotCurrent::Staged,
        NotCurrent::RollPending,
        NotCurrent::Stalled,
        NotCurrent::FloorBelow,
        NotCurrent::Unverified,
        NotCurrent::ReleaseUnverified,
    ] {
        let pass = host.pass_with(Mode::Write, &|| Err(why), None);
        assert_eq!(pass.host, Some(format!("host not H0: {why}")));
        assert_eq!(only(&pass).state, WState::W1, "still classified: {why}");
        assert!(pass.alerts.is_empty());
        assert_eq!(network(&pass), (0, 0, 0), "and asks no remote: {why}");
    }
    assert!(fx.forge.calls.borrow().is_empty(), "no claim call for any reason");
    assert_eq!(fx.origin_head(), before);
}

#[test]
fn a_build_that_is_not_a_release_says_so_once_for_the_host() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    let pass = host.pass_with(Mode::Write, &|| Err(NotCurrent::NotAReleaseBuild), None);
    assert_eq!(
        pass.host.as_deref(),
        Some("host never resyncs: this daemon is not an official release build")
    );
    // Not a per-repo failure: no reason, no backoff, no alert, no diff made
    // from a payload that is no release.
    let report = only(&pass);
    assert_eq!((report.state, report.reason.as_deref()), (WState::Unknown, None));
    assert!(pass.alerts.is_empty());
    assert_eq!(host.unpacked.get(), 0);
    assert!(fx.forge.calls.borrow().is_empty());
}

// ----------------------------------------------------------------------------
// W1 -> W2 -> W0
// ----------------------------------------------------------------------------

#[test]
fn a_stale_workspace_is_resynced_with_one_commit_and_the_claim_released() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    let commits = fx.origin_commits();

    let pass = host.pass();
    let report = only(&pass);
    assert_eq!(report.state, WState::W0, "{report:?}");
    assert!(reason(report).starts_with("resynced to v0.19.880 in "), "{report:?}");
    assert!(pass.alerts.is_empty());

    assert_eq!(fx.origin_commits(), commits + 1, "exactly one commit");
    assert_eq!(fx.origin_file(".loom/scripts/a.sh"), "#!/bin/sh\necho new");
    assert_eq!(fx.origin_file(".loom/docs/new.md"), "new in this release");
    let meta = fx.origin_file(INSTALL_METADATA_PATH);
    assert!(meta.contains("\"loom_version\": \"0.19.880\""), "{meta}");
    assert!(!meta.contains("resync_pending"), "{meta}");
    let message = git(&fx.origin, &["log", "-1", "--format=%B", "refs/heads/main"]);
    // Subject plus the resync trailers only: a sweep's injected `GIT_CONFIG_*`
    // `core.hooksPath` may stamp extra provenance trailers onto the commit.
    assert_eq!(
        message.lines().next(),
        Some("chore(loom): resync installed Loom to v0.19.880"),
        "{message}"
    );
    for trailer in ["Loom-Resync-Host: host-a", "Loom-Resync-Version: 0.19.880"] {
        assert!(message.lines().any(|l| l == trailer), "missing {trailer:?} in {message}");
    }
    // The commit's parent is the head that was fetched: a plain fast-forward.
    assert_eq!(git(&fx.origin, &["rev-list", "--count", "--merges", "refs/heads/main"]), "0");

    assert_eq!(fx.forge.ref_sha(CLAIM_REF), None, "claim released");
    assert!(host.resync_worktrees().is_empty(), "worktree removed");
    assert_eq!(git(&host.root, &["worktree", "list"]).lines().count(), 1);

    // Next tick: current, and it costs nothing at the forge.
    let calls = fx.forge.calls.borrow().len();
    let again = host.pass();
    assert_eq!(only(&again).state, WState::W0);
    assert_eq!(fx.forge.calls.borrow().len(), calls);
    assert_eq!(fx.origin_commits(), commits + 1);
}

#[test]
fn two_hosts_racing_resync_exactly_once_and_the_loser_is_not_an_error() {
    let fx = Fixture::new(STALE);
    let a = Host::new(&fx, "host-a");
    let b = Host::new(&fx, "host-b");
    let commits = fx.origin_commits();

    // host-b's whole pass runs while host-a holds the claim, just before
    // host-a pushes: origin is still stale, so host-b wants the claim too.
    let calls = Cell::new(0);
    let b_pass = RefCell::new(None);
    let a_pass = a.pass_with(
        Mode::Write,
        &|| {
            calls.set(calls.get() + 1);
            if calls.get() == AT_PUSH {
                *b_pass.borrow_mut() = Some(b.pass());
            }
            Ok(())
        },
        None,
    );
    assert_eq!(only(&a_pass).state, WState::W0, "{a_pass:?}");
    let b_pass = b_pass.into_inner().expect("host-b ran");
    let lost = only(&b_pass);
    assert_eq!(lost.state, WState::W1);
    assert!(reason(lost).starts_with("claim held by host-a since "), "{lost:?}");
    assert!(b_pass.alerts.is_empty(), "losing the claim is not an alert");
    assert!(b.memory.borrow().backoff.is_empty(), "nor a failure");

    assert_eq!(fx.origin_commits(), commits + 1, "exactly one commit fleet-wide");
    // host-b's next tick finds the work done.
    assert_eq!(only(&b.pass()).state, WState::W0);
    assert_eq!(fx.origin_commits(), commits + 1);
}

#[test]
fn a_leftover_claim_whose_work_landed_is_released_with_no_commit() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    // A holder that died after it was too late to matter: its claim is stale.
    let old = fx
        .forge
        .add_commit(&claim_message("host-x", RUNNING, t0() - ChronoDuration::hours(2)), &[]);
    fx.forge.set_ref(CLAIM_REF, &old);
    // Its push lands between this host's classification and its re-read.
    *host.before_claim.borrow_mut() = Some(Box::new(|| fx.resync_from_seed()));
    let pass = host.pass();
    let report = only(&pass);
    assert_eq!(report.state, WState::W0, "{report:?}");
    assert_eq!(reason(report), "already current once the claim was held; no commit");
    assert_eq!(
        git(&fx.origin, &["log", "-1", "--format=%s", "refs/heads/main"]),
        "resync by someone else",
        "this host added no commit"
    );
    assert_eq!(fx.forge.ref_sha(CLAIM_REF), None, "the leftover claim is released");
    assert!(host.resync_worktrees().is_empty());
}

#[test]
fn a_moved_branch_is_re_read_and_retried_once() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    let commits = fx.origin_commits();
    // Someone merges unrelated work between this host's commit and its push.
    let calls = Cell::new(0);
    let pass = host.pass_with(
        Mode::Write,
        &|| {
            calls.set(calls.get() + 1);
            if calls.get() == AT_PUSH {
                fx.push_from_seed("unrelated work", |seed| write(&seed.join("src.txt"), "x\n"));
            }
            Ok(())
        },
        None,
    );
    assert_eq!(only(&pass).state, WState::W0, "{pass:?}");
    assert_eq!(calls.get(), AT_PUSH + 1, "the gate is asked again before the second push");
    assert_eq!(fx.origin_commits(), commits + 2, "their commit, then ours on top");
    assert_eq!(fx.origin_file("src.txt"), "x");
    assert_eq!(fx.origin_file(".loom/docs/new.md"), "new in this release");
    assert_eq!(fx.forge.ref_sha(CLAIM_REF), None);
}

#[test]
fn a_branch_that_moved_because_it_was_resynced_ends_current_with_no_commit() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    let commits = fx.origin_commits();
    let calls = Cell::new(0);
    let pass = host.pass_with(
        Mode::Write,
        &|| {
            calls.set(calls.get() + 1);
            if calls.get() == AT_PUSH {
                fx.resync_from_seed();
            }
            Ok(())
        },
        None,
    );
    let report = only(&pass);
    assert_eq!(report.state, WState::W0, "{report:?}");
    assert_eq!(fx.origin_commits(), commits + 1, "only the other writer's commit");
    assert_eq!(
        git(&fx.origin, &["log", "-1", "--format=%s", "refs/heads/main"]),
        "resync by someone else"
    );
    assert_eq!(fx.forge.ref_sha(CLAIM_REF), None);
}

#[test]
fn a_branch_that_keeps_moving_goes_back_to_w1_without_a_failure() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    let calls = Cell::new(0);
    let pass = host.pass_with(
        Mode::Write,
        &|| {
            calls.set(calls.get() + 1);
            if calls.get() >= AT_PUSH {
                let n = calls.get();
                fx.push_from_seed("more work", |seed| {
                    write(&seed.join("src.txt"), &format!("{n}\n"))
                });
            }
            Ok(())
        },
        None,
    );
    let report = only(&pass);
    assert_eq!(report.state, WState::W1, "{report:?}");
    assert_eq!(reason(report), "the default branch moved twice; retrying next tick");
    assert!(pass.alerts.is_empty());
    assert!(host.memory.borrow().backoff.is_empty());
    assert_eq!(fx.forge.ref_sha(CLAIM_REF), None, "released for the next tick");
}

#[test]
fn the_gate_failing_between_the_claim_and_the_push_abandons_the_resync() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    let before = fx.origin_head();
    // The host starts to roll while the resync is in its worktree.
    let calls = Cell::new(0);
    let pass = host.pass_with(
        Mode::Write,
        &|| {
            calls.set(calls.get() + 1);
            if calls.get() >= AT_PUSH {
                Err(NotCurrent::Draining)
            } else {
                Ok(())
            }
        },
        None,
    );
    let report = only(&pass);
    assert_eq!(report.state, WState::W1, "{report:?}");
    assert_eq!(reason(report), "host not H0: draining before the push");
    assert_eq!(fx.origin_head(), before, "no push");
    assert_eq!(fx.forge.ref_sha(CLAIM_REF), None, "claim released");
    assert!(host.resync_worktrees().is_empty(), "worktree discarded");
    assert!(pass.alerts.is_empty());
    assert!(host.memory.borrow().backoff.is_empty(), "a roll is not a failure");
}

#[test]
fn a_claim_taken_over_before_the_push_is_fenced_off() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    let before = fx.origin_head();
    let calls = Cell::new(0);
    let pass = host.pass_with(
        Mode::Write,
        &|| {
            calls.set(calls.get() + 1);
            if calls.get() == AT_PUSH {
                let theirs = fx
                    .forge
                    .add_commit(&claim_message("host-b", RUNNING, t0()), &[]);
                fx.forge.set_ref(CLAIM_REF, &theirs);
            }
            Ok(())
        },
        None,
    );
    let report = only(&pass);
    assert_eq!(report.state, WState::W1, "{report:?}");
    assert_eq!(reason(report), "the claim is no longer ours; not pushing");
    assert_eq!(fx.origin_head(), before);
    assert!(fx.forge.ref_sha(CLAIM_REF).is_some(), "the other host's claim is left alone");
}

// ----------------------------------------------------------------------------
// Never downgrade, never claim for nothing
// ----------------------------------------------------------------------------

#[test]
fn a_release_that_changes_no_installed_file_makes_no_claim_and_no_commit() {
    let fx = Fixture::new(Seed {
        version: RUNNING,
        current: true,
        ..STALE
    });
    let host = Host::new(&fx, "host-a");
    let before = fx.origin_head();
    let pass = host.pass();
    assert_eq!((only(&pass).state, only(&pass).reason.as_deref()), (WState::W0, None));
    assert!(fx.forge.calls.borrow().is_empty(), "zero forge calls");
    assert_eq!(fx.origin_head(), before);

    // The verdict is remembered per default-branch commit: the next tick
    // does not even unpack the payload.
    assert_eq!(host.unpacked.get(), 1);
    host.pass();
    assert_eq!(host.unpacked.get(), 1);
}

#[test]
fn committed_stub_gitignore_matches_in_resync_export() {
    let fx = Fixture::new(Seed {
        current: true,
        ..STALE
    });
    let manifest = "{\"name\":\"loom-workspace\"}\n";
    fx.push_from_seed("install package stub", |root| {
        write(&root.join("package.json"), manifest);
        crate::init::update_gitignore(root).unwrap();
    });
    assert!(fx.origin_file(".gitignore").contains("/pnpm-lock.yaml"));

    // The checkout can have different local contents from the commit the
    // fleet pass is evaluating. The export must use the committed stub.
    write(&fx.seed.join("package.json"), "{\"name\":\"consumer\"}\n");
    let exported = TempDir::new().unwrap();
    git::export_surfaces(&fx.seed, &fx.origin_head(), exported.path()).unwrap();
    let diff = materialize_with(&payload_from(&fx.new_defaults), exported.path()).unwrap();
    assert!(diff.is_empty(), "{diff:?}");
    assert_eq!(fs::read_to_string(exported.path().join("package.json")).unwrap(), manifest);
}

#[test]
fn an_empty_diff_is_w0_whatever_the_stamp_says() {
    // Files equal to the payload under a stamp no resync will ever rewrite:
    // one with no `requires_daemon` (ResyncOwed), one below the floor (W3 by
    // version alone). Neither is claimed, and neither loops.
    for (seed, floor) in [
        (
            Seed {
                version: "0.19.800",
                requires: None,
                current: true,
                ignore_bin: false,
            },
            None,
        ),
        (
            Seed {
                version: "0.19.800",
                current: true,
                ..STALE
            },
            Some("0.19.850"),
        ),
    ] {
        let fx = Fixture::new(seed);
        let host = Host::new(&fx, "host-a");
        let before = fx.origin_head();
        for _ in 0..2 {
            let pass = host.pass_with(Mode::Write, &|| Ok(()), floor);
            let report = only(&pass);
            assert_eq!(report.state, WState::W0, "{report:?}");
            assert_eq!(reason(report), "files match the payload; the stamp is left as is");
        }
        assert!(fx.forge.calls.borrow().is_empty());
        assert_eq!(fx.origin_head(), before);
        assert!(fx.origin_file(INSTALL_METADATA_PATH).contains("0.19.800"), "never re-stamped");
    }
}

#[test]
fn a_payload_file_the_repo_ignores_is_not_a_difference() {
    let fx = Fixture::new(Seed {
        version: RUNNING,
        current: true,
        ignore_bin: true,
        ..STALE
    });
    assert!(
        git(&fx.origin, &["ls-tree", "-r", "--name-only", "refs/heads/main"])
            .lines()
            .all(|p| p != ".loom/bin/loom"),
        "fixture: the ignored file is not tracked"
    );
    let host = Host::new(&fx, "host-a");
    assert_eq!(only(&host.pass()).state, WState::W0);
    assert!(fx.forge.calls.borrow().is_empty());
}

#[test]
fn a_too_old_workspace_with_a_real_diff_is_w3_and_is_resynced() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    let check = host.pass_with(Mode::Check, &|| Ok(()), Some("0.19.850"));
    assert_eq!(only(&check).state, WState::W3);
    let pass = host.pass_with(Mode::Write, &|| Ok(()), Some("0.19.850"));
    assert_eq!(only(&pass).state, WState::W0);
}

#[test]
fn a_repo_ahead_of_the_daemon_is_never_claimed_or_written() {
    for (version, requires, state, why) in [
        // Compatible per classify(), yet ahead.
        (
            "0.19.900",
            Some("0.19.772"),
            WState::RepoAhead,
            "installed 0.19.900 > running 0.19.880",
        ),
        // ResyncOwed per classify(), yet ahead.
        ("0.19.900", None, WState::RepoAhead, "installed 0.19.900 > running 0.19.880"),
        // W4.
        (
            "0.19.900",
            Some("0.19.890"),
            WState::W4,
            "requires daemon 0.19.890 > running 0.19.880",
        ),
        // Cannot be ordered, so it may need a newer daemon: W4 (#10719).
        (
            "0.20.0-rc1",
            Some("0.19.772"),
            WState::W4,
            "installed loom_version \"0.20.0-rc1\" is not MAJOR.MINOR.PATCH; it may be newer \
             than this daemon",
        ),
    ] {
        let fx = Fixture::new(Seed {
            version,
            requires,
            ..STALE
        });
        let host = Host::new(&fx, "host-a");
        let before = fx.origin_head();
        let pass = host.pass();
        let report = only(&pass);
        assert_eq!((report.state, reason(report)), (state, why));
        assert!(report.state.repo_ahead(), "exposed for the host roll (#10719)");
        assert_eq!(report.installed.as_deref(), Some(version));
        assert!(fx.forge.calls.borrow().is_empty(), "no claim call for {version}");
        assert_eq!(fx.origin_head(), before);
        assert!(pass.alerts.is_empty());
        assert_eq!(host.unpacked.get(), 0, "no diff either");
    }
}

#[test]
fn a_repo_that_moves_ahead_after_the_claim_is_released_unwritten() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    // A newer host resyncs it to 0.19.900 right after this host's classification.
    *host.before_claim.borrow_mut() = Some(Box::new(|| {
        fx.push_from_seed("resync by a newer host", |seed| {
            write(&seed.join(INSTALL_METADATA_PATH), &metadata("0.19.900", Some("0.19.772")));
            write(&seed.join(".loom/scripts/a.sh"), "#!/bin/sh\necho newest\n");
        });
    }));
    let pass = host.pass();
    let report = only(&pass);
    assert_eq!(report.state, WState::RepoAhead, "{report:?}");
    assert_eq!(reason(report), "installed 0.19.900 > running 0.19.880");
    assert_eq!(
        fx.origin_file(".loom/scripts/a.sh"),
        "#!/bin/sh\necho newest",
        "not rolled back"
    );
    assert_eq!(
        git(&fx.origin, &["log", "-1", "--format=%s", "refs/heads/main"]),
        "resync by a newer host"
    );
    assert_eq!(fx.forge.ref_sha(CLAIM_REF), None, "released");
    assert!(pass.alerts.is_empty());
}

// ----------------------------------------------------------------------------
// Failure, backoff, alert
// ----------------------------------------------------------------------------

#[test]
fn branch_protection_backs_off_at_the_cap_and_alerts_at_once() {
    let fx = Fixture::new(STALE);
    let hook = fx.origin.join("hooks/pre-receive");
    write(
        &hook,
        "#!/bin/sh\necho 'GH006: Protected branch update failed for refs/heads/main.' >&2\nexit 1\n",
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let host = Host::new(&fx, "host-a");
    let before = fx.origin_head();

    let mut pass = None;
    let logs = crate::test_log_capture::capture_logs(|| pass = Some(host.pass()));
    let pass = pass.unwrap();
    // No PR was opened, so this stays an ERROR (#13465).
    assert!(
        logs.iter()
            .any(|l| l.0 == log::Level::Error && l.1.contains("branch rule")),
        "{logs:?}"
    );
    let report = only(&pass);
    assert_eq!(report.state, WState::W1, "{report:?}");
    let until = t0() + ChronoDuration::hours(6);
    // The hook refuses every ref, so the pull-request route fails too and the
    // old behaviour stands (#12572).
    let text = reason(report);
    assert!(
        text.starts_with(&format!(
            "backoff until {}: push refused by a branch rule: GH006: Protected branch update \
             failed for refs/heads/main.; pull-request route: pushing chore/loom-resync-v",
            stamp(until)
        )),
        "{text}"
    );
    assert!(fx.forge.pulls.borrow().is_empty(), "no PR when the branch cannot be pushed");
    assert_eq!(pass.alerts.len(), 1, "alert on the first protection failure");
    let alert = &pass.alerts[0];
    assert_eq!(
        (alert.kind, alert.failures, alert.next_attempt),
        ("branch-protection", 1, until)
    );
    assert_eq!(alert.repo.as_deref(), Some(REPO));
    assert!(alert.detail.contains("GH006"));
    assert_eq!(fx.origin_head(), before);
    assert_eq!(fx.forge.ref_sha(CLAIM_REF), None, "claim released");
    assert!(host.resync_worktrees().is_empty());

    // Inside the backoff nothing is tried: no fetch, no claim, no new alert.
    // Nor is the failure repeated: at the 60s cadence every pass still
    // reports the reason, but the disposition is DEBUG (#17451).
    let calls = fx.forge.calls.borrow().len();
    let first = reason(report).to_string();
    for minutes in [1i64, 2, 3, 60, 299] {
        host.now.set(t0() + ChronoDuration::minutes(minutes));
        let mut waiting = None;
        let logs = crate::test_log_capture::capture_logs(|| waiting = Some(host.pass()));
        let waiting = waiting.unwrap();
        assert_eq!(only(&waiting).state, WState::W1, "{logs:?}");
        assert_eq!(reason(only(&waiting)), first, "{logs:?}");
        assert!(waiting.alerts.is_empty());
        assert!(
            logs.iter()
                .all(|(l, _)| matches!(l, log::Level::Debug | log::Level::Info)),
            "{logs:?}"
        );
        let lines: Vec<_> = logs
            .iter()
            .filter(|(_, m)| m.contains("not resynced this pass"))
            .collect();
        assert_eq!(lines.len(), 1, "{logs:?}");
        assert_eq!(lines[0].0, log::Level::Debug, "{logs:?}");
    }
    assert_eq!(fx.forge.calls.borrow().len(), calls);

    // After the backoff the rule still refuses. That is a fresh failure, so
    // it is logged again, and the repo backs off again, but a person is told
    // once per repo, not every 6h.
    host.now.set(until + ChronoDuration::seconds(1));
    let mut again = None;
    let logs = crate::test_log_capture::capture_logs(|| again = Some(host.pass()));
    let again = again.unwrap();
    assert!(reason(only(&again)).contains("GH006"), "{again:?}");
    assert!(
        logs.iter()
            .any(|(l, m)| matches!(l, log::Level::Warn | log::Level::Error)
                && m.contains("branch rule")),
        "{logs:?}"
    );
    assert!(again.alerts.is_empty(), "no second alert for the same repo");
    assert_eq!(host.memory.borrow().backoff[&host.root].failures, 2);

    // The rule is lifted: after the backoff the resync lands and clears it.
    fs::remove_file(&hook).unwrap();
    host.now
        .set(until + ChronoDuration::hours(6) + ChronoDuration::seconds(2));
    assert_eq!(only(&host.pass()).state, WState::W0);
    assert!(host.memory.borrow().backoff.is_empty(), "cleared on success");
}

/// A pre-receive hook that refuses only the default branch, as a merge queue
/// does; a side branch lands.
fn refuse_main_only(fx: &Fixture) {
    let hook = fx.origin.join("hooks/pre-receive");
    write(
        &hook,
        "#!/bin/sh\nwhile read old new ref; do\n  if [ \"$ref\" = refs/heads/main ]; then\n    \
         echo 'GH013: Repository rule violations found for refs/heads/main.' >&2\n    exit 1\n  \
         fi\ndone\n",
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn a_refused_default_branch_gets_a_resync_pull_request_once() {
    let fx = Fixture::new(STALE);
    refuse_main_only(&fx);
    let host = Host::new(&fx, "host-a");
    let before = fx.origin_head();
    let branch = format!("chore/loom-resync-v{RUNNING}");

    let mut pass = None;
    let logs = crate::test_log_capture::capture_logs(|| pass = Some(host.pass()));
    let pass = pass.unwrap();
    // The refused push ended in an open PR: expected path, so never ERROR (#13465).
    let line = |l: &&(log::Level, String)| l.1.contains("resync pull request open");
    assert!(logs.iter().filter(line).all(|l| l.0 == log::Level::Warn), "{logs:?}");
    assert!(logs.iter().any(|l| line(&l) && l.0 == log::Level::Warn), "{logs:?}");
    let report = only(&pass);
    assert_eq!(report.state, WState::W1, "{report:?}");
    assert!(reason(report).contains("resync pull request open: #1 "), "{report:?}");
    assert_eq!(fx.origin_head(), before, "main is untouched");
    let pushed = git(&fx.origin, &["rev-parse", &format!("refs/heads/{branch}")]);
    assert_eq!(
        git(&fx.origin, &["log", "-1", "--format=%s", &pushed]),
        format!("chore(loom): resync installed Loom to v{RUNNING}")
    );
    assert_eq!(fx.forge.pulls.borrow().len(), 1);
    assert_eq!(*fx.forge.labels.borrow(), vec![(1, "loom:review-requested".to_string())]);
    assert_eq!(pass.alerts.len(), 1, "branch-protection stays raised while the PR is open");
    assert_eq!(pass.alerts[0].kind, "branch-protection");
    for want in ["#1 ", "installed v", &format!("target v{RUNNING}")] {
        assert!(pass.alerts[0].detail.contains(want), "{want}: {:?}", pass.alerts[0]);
    }
    assert_eq!(fx.forge.ref_sha(CLAIM_REF), None, "claim released");

    // Past the backoff the PR is still open: no second branch, commit or PR.
    host.now.set(t0() + ChronoDuration::hours(7));
    let again = host.pass();
    assert!(reason(only(&again)).contains("resync pull request open: #1 "), "{again:?}");
    assert_eq!(fx.forge.pulls.borrow().len(), 1);
    assert_eq!(git(&fx.origin, &["rev-parse", &format!("refs/heads/{branch}")]), pushed);
    assert!(again.alerts.is_empty(), "alerted once per repo");
}

#[test]
fn a_provable_resync_pull_request_lands_without_a_judge_label() {
    let fx = Fixture::new(STALE);
    refuse_main_only(&fx);
    let host = Host::new(&fx, "host-a");
    *host.waiver.borrow_mut() = Waived::Landed("merged on the waiver proof against v1".to_string());

    let pass = host.pass();
    assert!(
        reason(only(&pass)).contains("landed-by-daemon: merged on the waiver proof"),
        "{pass:?}"
    );
    assert_eq!(*host.waived.borrow(), vec![(REPO.to_string(), 1)]);
    // Never the review label, and the queue hand-off is not asked.
    assert!(fx.forge.labels.borrow().is_empty(), "{:?}", fx.forge.labels);
    assert!(host.landed.borrow().is_empty());
}

#[test]
fn an_unprovable_resync_pull_request_takes_the_ordinary_lane_with_the_reason() {
    let fx = Fixture::new(STALE);
    refuse_main_only(&fx);
    let host = Host::new(&fx, "host-a");
    *host.waiver.borrow_mut() =
        Waived::Lane("waiver proof failed: x.sh differs from v1:defaults/scripts/x.sh".to_string());

    let pass = host.pass();
    assert!(
        reason(only(&pass)).contains("handed-to-lane: waiver proof failed: x.sh differs"),
        "{pass:?}"
    );
    assert_eq!(*fx.forge.labels.borrow(), vec![(1, "loom:review-requested".to_string())]);
    assert_eq!(*host.landed.borrow(), vec![(REPO.to_string(), 1)]);
}

#[test]
fn the_daemon_hands_its_own_resync_pull_request_to_the_queue() {
    let fx = Fixture::new(STALE);
    refuse_main_only(&fx);
    let host = Host::new(&fx, "host-a");

    // Opening the PR asks for the landing at once; no approval yet, so it waits.
    let first = host.pass();
    assert!(
        reason(only(&first)).contains("landing: waiting (no Judge approval)"),
        "{first:?}"
    );
    assert_eq!(*host.landed.borrow(), vec![(REPO.to_string(), 1)]);

    // Judge approves; the next look hands it over without any Champion step.
    *host.landing.borrow_mut() = Landed::Queued;
    host.now.set(t0() + ChronoDuration::hours(7));
    let second = host.pass();
    assert!(reason(only(&second)).contains("landing: queued"), "{second:?}");
    assert_eq!(host.landed.borrow().len(), 2);
    assert_eq!(fx.forge.pulls.borrow().len(), 1, "still one PR");
}

#[test]
fn a_landing_that_fails_leaves_the_pull_request_and_the_alert() {
    let fx = Fixture::new(STALE);
    refuse_main_only(&fx);
    let host = Host::new(&fx, "host-a");
    *host.landing.borrow_mut() = Landed::Failed("head moved".to_string());
    let pass = host.pass();
    let report = only(&pass);
    assert_eq!(report.state, WState::W1, "{report:?}");
    assert!(reason(report).contains("landing: failed (head moved)"), "{report:?}");
    assert_eq!(pass.alerts.len(), 1, "branch-protection stays raised");
}

#[test]
fn a_direct_push_never_asks_for_a_landing() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    assert_eq!(only(&host.pass()).state, WState::W0);
    assert!(host.landed.borrow().is_empty());
}

#[test]
fn a_resync_branch_left_without_a_pull_request_gets_its_pull_request() {
    let fx = Fixture::new(STALE);
    refuse_main_only(&fx);
    let host = Host::new(&fx, "host-a");
    // The PR was never opened, so the branch exists alone (an earlier try).
    fx.forge
        .fault("POST repos/acme/app/pulls", Fault::Status(503));
    let first = host.pass();
    assert!(reason(only(&first)).contains("opening the PR: HTTP 503"), "{first:?}");
    assert!(fx.forge.pulls.borrow().is_empty());

    host.now.set(t0() + ChronoDuration::hours(7));
    let second = host.pass();
    assert!(reason(only(&second)).contains("resync pull request open: #1 "), "{second:?}");
    assert_eq!(fx.forge.pulls.borrow().len(), 1);
}

/// A resync commit for the running version that an earlier try left on
/// `branch`, built wherever origin's `main` is when this runs. Another host's
/// trailer, so it is never the commit the daemon under test would build, and
/// a push to the branch is never a fast-forward.
fn retain_resync_branch(fx: &Fixture, branch: &str) -> String {
    git(&fx.seed, &["pull", "--quiet", "--ff-only", "origin", "main"]);
    let outcome = resync_workspace_with(&payload_from(&fx.new_defaults), &fx.seed).unwrap();
    assert!(matches!(outcome, ResyncOutcome::Applied { .. }), "{outcome:?}");
    git(&fx.seed, &["add", "-A"]);
    git(
        &fx.seed,
        &[
            "commit",
            "--quiet",
            "-m",
            &resync_message("another-host", RUNNING),
        ],
    );
    git(
        &fx.seed,
        &[
            "push",
            "--quiet",
            "origin",
            &format!("HEAD:refs/heads/{branch}"),
        ],
    );
    let head = git(&fx.origin, &["rev-parse", &format!("refs/heads/{branch}")]);
    git(&fx.seed, &["reset", "--quiet", "--hard", "origin/main"]);
    head
}

fn origin_branch_head(fx: &Fixture, branch: &str) -> String {
    git(&fx.origin, &["rev-parse", &format!("refs/heads/{branch}")])
}

#[test]
fn a_stale_resync_branch_opens_no_pull_request_and_is_never_rewritten() {
    let fx = Fixture::new(STALE);
    let branch = format!("chore/loom-resync-v{RUNNING}");
    // An earlier try proposed its resync from the base `main` had then. Main
    // has moved since, so that head no longer contains the base (#16139).
    let retained = retain_resync_branch(&fx, &branch);
    fx.push_from_seed("main moves on", |seed| write(&seed.join("src.txt"), "x\n"));
    refuse_main_only(&fx);
    let host = Host::new(&fx, "host-a");
    let main = fx.origin_head();
    let stale = "does not contain the current base";

    let mut pass = None;
    let logs = crate::test_log_capture::capture_logs(|| pass = Some(host.pass()));
    let pass = pass.unwrap();
    let report = only(&pass);
    assert_eq!(report.state, WState::W1, "{report:?}");
    let text = reason(report);
    assert!(text.contains("pull-request route: "), "{text}");
    for want in [branch.as_str(), &retained[..12], stale] {
        assert!(text.contains(want), "{want}: {text}");
    }
    assert!(
        logs.iter()
            .any(|l| l.0 == log::Level::Error && l.1.contains(stale)),
        "{logs:?}"
    );
    assert!(fx.forge.pulls.borrow().is_empty(), "no PR for a stale head");
    assert_eq!(pass.alerts.len(), 1, "a person is told once per repo");
    assert_eq!(pass.alerts[0].kind, "branch-protection");
    assert_eq!(fx.origin_head(), main, "main is untouched");
    assert_eq!(origin_branch_head(&fx, &branch), retained, "never forced");
    assert_eq!(fx.forge.ref_sha(CLAIM_REF), None, "claim released");
    assert!(host.resync_worktrees().is_empty());

    // Past the backoff the head is as stale as before: still no PR, and the
    // branch is left alone.
    host.now
        .set(t0() + ChronoDuration::hours(6) + ChronoDuration::seconds(1));
    let again = host.pass();
    assert!(reason(only(&again)).contains(stale), "{again:?}");
    assert!(fx.forge.pulls.borrow().is_empty(), "still no PR");
    assert_eq!(origin_branch_head(&fx, &branch), retained, "still never forced");
    assert_eq!(fx.origin_head(), main);
    assert!(again.alerts.is_empty(), "alerted once per repo");
    assert_eq!(host.memory.borrow().backoff[&host.root].failures, 2);
}

#[test]
fn a_retained_resync_branch_that_contains_the_base_still_gets_its_pull_request() {
    let fx = Fixture::new(STALE);
    let branch = format!("chore/loom-resync-v{RUNNING}");
    // An earlier try built its resync from the base this pass reads too, and
    // opened no PR. The branch is kept as it is; the PR is what is missing.
    let retained = retain_resync_branch(&fx, &branch);
    refuse_main_only(&fx);
    let host = Host::new(&fx, "host-a");
    let main = fx.origin_head();

    let pass = host.pass();
    let report = only(&pass);
    assert_eq!(report.state, WState::W1, "{report:?}");
    assert!(reason(report).contains("resync pull request open: #1 "), "{report:?}");
    assert_eq!(fx.forge.pulls.borrow().len(), 1);
    assert_eq!(fx.origin_head(), main, "main is untouched");
    assert_eq!(origin_branch_head(&fx, &branch), retained, "never forced");
    assert_eq!(fx.forge.ref_sha(CLAIM_REF), None, "claim released");
}

/// A closed daemon resync PR on the forge, as Judge leaves one it closed as
/// a duplicate: it proposed `sha` from `branch` into `base`.
fn closed_pr(fx: &Fixture, number: u64, branch: &str, sha: &str, base: &str) {
    let message = resync_message("another-host", RUNNING);
    let (title, body) = message.split_once("\n\n").unwrap();
    fx.forge.closed_pulls.borrow_mut().push((
        branch.to_string(),
        json!({
            "number": number,
            "html_url": format!("https://forge.test/pull/{number}"),
            "title": title,
            "body": body,
            "state": "closed",
            "head": {"ref": branch, "sha": sha, "repo": {"full_name": REPO}},
            "base": {"ref": base},
        }),
    ));
}

/// Whether the pass asked the forge to create a pull request.
fn asked_to_create(fx: &Fixture) -> bool {
    fx.forge
        .writes()
        .iter()
        .any(|c| c.starts_with("POST repos/acme/app/pulls"))
}

#[test]
fn a_closed_pull_request_at_the_retained_head_prevents_another_on_every_pass() {
    let fx = Fixture::new(STALE);
    let branch = format!("chore/loom-resync-v{RUNNING}");
    // An earlier try built its resync on the base this pass reads too, and
    // the PR for it was closed unmerged. Nothing newer is open.
    let retained = retain_resync_branch(&fx, &branch);
    refuse_main_only(&fx);
    closed_pr(&fx, 5, &branch, &retained, "main");
    let host = Host::new(&fx, "host-a");
    let main = fx.origin_head();

    let pass = host.pass();
    let report = only(&pass);
    assert_eq!(report.state, WState::W1, "{report:?}");
    let text = reason(report);
    for want in ["pull-request route: ", "#5", &retained[..12], "was closed"] {
        assert!(text.contains(want), "{want}: {text}");
    }
    assert!(!asked_to_create(&fx), "{:?}", fx.forge.writes());
    assert!(fx.forge.pulls.borrow().is_empty(), "no second PR");
    assert!(fx.forge.labels.borrow().is_empty(), "no review label");
    assert!(host.waived.borrow().is_empty() && host.landed.borrow().is_empty(), "no landing");
    assert!(fx.forge.comments.borrow().is_empty());
    assert_eq!(pass.alerts.len(), 1, "a person is told once per repo");
    assert_eq!(pass.alerts[0].kind, "branch-protection");
    assert_eq!(fx.origin_head(), main, "main is untouched");
    assert_eq!(origin_branch_head(&fx, &branch), retained, "never forced");
    assert_eq!(fx.forge.ref_sha(CLAIM_REF), None, "claim released");

    // Past the backoff the same commit gets the same answer, and no alert
    // twice.
    host.now
        .set(t0() + ChronoDuration::hours(6) + ChronoDuration::seconds(1));
    let again = host.pass();
    let text = reason(only(&again));
    assert!(text.contains("#5") && text.contains(&retained[..12]), "{text}");
    assert!(!asked_to_create(&fx));
    assert!(fx.forge.pulls.borrow().is_empty(), "still no PR");
    assert!(fx.forge.labels.borrow().is_empty());
    assert!(host.waived.borrow().is_empty() && host.landed.borrow().is_empty());
    assert!(again.alerts.is_empty(), "alerted once per repo");
    assert_eq!(host.memory.borrow().backoff[&host.root].failures, 2);
    assert_eq!(origin_branch_head(&fx, &branch), retained, "still never forced");
    assert_eq!(fx.origin_head(), main);
}

#[test]
fn a_closed_pull_request_at_another_commit_leaves_the_retained_head_eligible() {
    let fx = Fixture::new(STALE);
    let branch = format!("chore/loom-resync-v{RUNNING}");
    let retained = retain_resync_branch(&fx, &branch);
    refuse_main_only(&fx);
    // The PR that was closed proposed some other commit from this branch.
    closed_pr(&fx, 5, &branch, &"b".repeat(40), "main");
    let host = Host::new(&fx, "host-a");

    let pass = host.pass();
    let report = only(&pass);
    assert_eq!(report.state, WState::W1, "{report:?}");
    assert!(reason(report).contains("resync pull request open: #1 "), "{report:?}");
    assert_eq!(fx.forge.pulls.borrow().len(), 1, "a head never proposed opens, once");
    assert_eq!(*fx.forge.labels.borrow(), vec![(1, "loom:review-requested".to_string())]);
    assert_eq!(*host.landed.borrow(), vec![(REPO.to_string(), 1)]);
    assert_eq!(origin_branch_head(&fx, &branch), retained, "never forced");
    assert_eq!(fx.forge.ref_sha(CLAIM_REF), None, "claim released");

    // Past the backoff the PR is open: reused, never a second one.
    host.now.set(t0() + ChronoDuration::hours(7));
    let again = host.pass();
    assert!(reason(only(&again)).contains("resync pull request open: #1 "), "{again:?}");
    assert_eq!(fx.forge.pulls.borrow().len(), 1);
}

#[test]
fn closed_pull_requests_from_another_repository_leave_the_retained_head_eligible() {
    let fx = Fixture::new(STALE);
    let branch = format!("chore/loom-resync-v{RUNNING}");
    let retained = retain_resync_branch(&fx, &branch);
    refuse_main_only(&fx);
    // GitHub's owner:branch filter also includes heads from other repos
    // under the same owner. Neither a matching nor an unreadable SHA on
    // that fork can say anything about the local resync proposal.
    closed_pr(&fx, 5, &branch, &retained, "main");
    closed_pr(&fx, 6, &branch, "", "main");
    closed_pr(&fx, 7, &branch, "", "main");
    for (_, pr) in fx.forge.closed_pulls.borrow_mut().iter_mut() {
        pr["head"]["repo"]["full_name"] = json!("acme/app-fork");
    }
    fx.forge.closed_pulls.borrow_mut()[2].1["head"]["sha"] = json!({"invalid": true});
    // Even without a readable repository, a different SHA rules out a match.
    closed_pr(&fx, 8, &branch, &"b".repeat(40), "main");
    fx.forge.closed_pulls.borrow_mut()[3].1["head"]["repo"] = json!(null);
    let host = Host::new(&fx, "host-a");

    let pass = host.pass();
    let report = only(&pass);
    assert_eq!(report.state, WState::W1, "{report:?}");
    assert!(reason(report).contains("resync pull request open: #1 "), "{report:?}");
    assert_eq!(fx.forge.pulls.borrow().len(), 1);
    assert_eq!(*fx.forge.labels.borrow(), vec![(1, "loom:review-requested".to_string())]);
    assert_eq!(*host.landed.borrow(), vec![(REPO.to_string(), 1)]);
    assert_eq!(origin_branch_head(&fx, &branch), retained, "never forced");
    assert_eq!(fx.forge.ref_sha(CLAIM_REF), None, "claim released");

    host.now.set(t0() + ChronoDuration::hours(7));
    let again = host.pass();
    assert!(reason(only(&again)).contains("resync pull request open: #1 "), "{again:?}");
    assert_eq!(
        fx.forge
            .writes()
            .iter()
            .filter(|c| c.starts_with("POST repos/acme/app/pulls"))
            .count(),
        1,
        "the local PR is reused"
    );
}

#[test]
fn a_closed_pull_request_on_a_later_page_prevents_another() {
    let fx = Fixture::new(STALE);
    let branch = format!("chore/loom-resync-v{RUNNING}");
    let retained = retain_resync_branch(&fx, &branch);
    refuse_main_only(&fx);
    // A hundred closed PRs from the branch fill the first page; the one that
    // proposed the retained head is behind them.
    // An unreadable row on page one must not hide a known match on page two.
    closed_pr(&fx, 1, &branch, "", "main");
    for n in 2..=100 {
        closed_pr(&fx, n, &branch, &format!("{n:040x}"), "main");
    }
    closed_pr(&fx, 101, &branch, &retained, "main");
    fx.forge.closed_pulls.borrow_mut()[1].1["head"]["repo"] = json!(null);
    fx.forge.closed_pulls.borrow_mut()[1].1["head"]["sha"] = json!(retained);
    fx.forge.closed_pulls.borrow_mut()[100].1["head"]["repo"]["full_name"] = json!("Acme/App");
    let host = Host::new(&fx, "host-a");

    let pass = host.pass();
    let text = reason(only(&pass));
    assert!(text.contains("#101") && text.contains(&retained[..12]), "{text}");
    assert!(!asked_to_create(&fx));
    assert!(fx.forge.pulls.borrow().is_empty());
    assert!(fx.forge.labels.borrow().is_empty());
    assert!(host.waived.borrow().is_empty() && host.landed.borrow().is_empty());
    assert!(
        fx.forge
            .calls
            .borrow()
            .iter()
            .any(|c| c.contains("state=closed") && c.contains("page=2")),
        "the history was read to its second page: {:?}",
        fx.forge.calls
    );
    assert_eq!(origin_branch_head(&fx, &branch), retained, "never forced");
}

#[test]
fn an_unreadable_closed_pull_request_sha_skips_creation_until_the_sha_is_available() {
    let fx = Fixture::new(STALE);
    let branch = format!("chore/loom-resync-v{RUNNING}");
    let retained = retain_resync_branch(&fx, &branch);
    refuse_main_only(&fx);
    closed_pr(&fx, 5, &branch, &retained, "main");
    let host = Host::new(&fx, "host-a");

    // The last page has only readable nonmatches. An incomplete earlier page
    // must still prevent creation when the search reaches the end.
    for n in 6..=105 {
        closed_pr(&fx, n, &branch, &format!("{n:040x}"), "main");
    }
    for mut head in [
        json!({"ref": branch}),
        json!({"ref": branch, "sha": null}),
        json!({"ref": branch, "sha": ""}),
        json!({"ref": branch, "sha": &retained[..12]}),
        json!({"ref": branch, "sha": "z".repeat(40)}),
        json!({"ref": branch, "sha": "0".repeat(40)}),
        json!({"ref": branch, "sha": {"invalid": true}}),
    ] {
        head["repo"] = json!({"full_name": REPO});
        fx.forge.closed_pulls.borrow_mut()[0].1["head"] = head;
        let pass = host.pass();
        assert!(!asked_to_create(&fx), "incomplete history opened a PR: {:?}", fx.forge.writes());
        let text = reason(only(&pass));
        assert!(text.contains("#5") && text.contains("head SHA"), "{text}");
        assert!(host.memory.borrow().backoff.is_empty(), "retry on the next tick");
        assert_eq!(fx.forge.ref_sha(CLAIM_REF), None, "claim released");
        host.now.set(host.now.get() + ChronoDuration::seconds(60));
    }

    fx.forge.closed_pulls.borrow_mut()[0].1["head"]["sha"] = json!(retained);
    let retry = host.pass();
    let text = reason(only(&retry));
    assert!(
        text.contains("#5") && text.contains(&retained[..12]) && text.contains("was closed"),
        "{text}"
    );
    assert!(!asked_to_create(&fx));
}

#[test]
fn an_unreadable_closed_pull_request_repository_skips_creation_until_it_is_available() {
    let fx = Fixture::new(STALE);
    let branch = format!("chore/loom-resync-v{RUNNING}");
    let retained = retain_resync_branch(&fx, &branch);
    refuse_main_only(&fx);
    closed_pr(&fx, 5, &branch, &retained, "main");
    let host = Host::new(&fx, "host-a");

    for head in [
        json!({"ref": branch, "sha": retained}),
        json!({"ref": branch, "sha": retained, "repo": null}),
        json!({"ref": branch, "sha": retained, "repo": {}}),
        json!({"ref": branch, "sha": retained, "repo": {"full_name": ""}}),
        json!({"ref": branch, "sha": retained, "repo": {"full_name": "app"}}),
        json!({"ref": branch, "sha": retained, "repo": {"full_name": 42}}),
    ] {
        fx.forge.closed_pulls.borrow_mut()[0].1["head"] = head;
        let pass = host.pass();
        let text = reason(only(&pass));
        assert!(text.contains("#5") && text.contains("head repository"), "{text}");
        assert!(!asked_to_create(&fx));
        assert!(host.memory.borrow().backoff.is_empty(), "retry on the next tick");
        assert_eq!(fx.forge.ref_sha(CLAIM_REF), None, "claim released");
        host.now.set(host.now.get() + ChronoDuration::seconds(60));
    }

    fx.forge.closed_pulls.borrow_mut()[0].1["head"]["repo"] = json!({"full_name": REPO});
    let retry = host.pass();
    let text = reason(only(&retry));
    assert!(
        text.contains("#5") && text.contains(&retained[..12]) && text.contains("was closed"),
        "{text}"
    );
    assert!(!asked_to_create(&fx));
}

#[test]
fn an_unreadable_closed_pull_request_history_skips_creation_and_the_next_pass_reads_it() {
    // A 200 with a JSON object instead of the PR array is also an unreadable page.
    for fault in [Fault::Status(503), Fault::Status(200), Fault::Unreachable] {
        let fx = Fixture::new(STALE);
        let branch = format!("chore/loom-resync-v{RUNNING}");
        let retained = retain_resync_branch(&fx, &branch);
        refuse_main_only(&fx);
        closed_pr(&fx, 5, &branch, &retained, "main");
        fx.forge.fault("state=closed", fault);
        let host = Host::new(&fx, "host-a");

        let pass = host.pass();
        let text = reason(only(&pass));
        assert!(text.contains("listing closed PRs for "), "{text}");
        assert!(!asked_to_create(&fx), "nothing is opened on an unreadable history");
        assert!(fx.forge.pulls.borrow().is_empty());
        assert!(fx.forge.labels.borrow().is_empty());
        assert!(
            host.memory.borrow().backoff.is_empty(),
            "not a failure: the next tick reads it again"
        );
        assert_eq!(fx.forge.ref_sha(CLAIM_REF), None, "claim released");

        host.now.set(t0() + ChronoDuration::seconds(60));
        let retry = host.pass();
        let text = reason(only(&retry));
        assert!(text.contains("#5") && text.contains(&retained[..12]), "{text}");
        assert!(!asked_to_create(&fx));
        assert!(fx.forge.pulls.borrow().is_empty(), "still no second PR");
    }
}

#[test]
fn a_merged_resync_pull_request_makes_the_repo_current_and_clears_the_alert() {
    let fx = Fixture::new(STALE);
    refuse_main_only(&fx);
    let host = Host::new(&fx, "host-a");
    assert_eq!(only(&host.pass()).state, WState::W1);
    // The merge queue lands the PR: main gains the resync commit.
    let branch = format!("refs/heads/chore/loom-resync-v{RUNNING}");
    let sha = git(&fx.origin, &["rev-parse", &branch]);
    git(&fx.origin, &["update-ref", "-d", &branch]);
    fx.forge.pulls.borrow_mut().clear();
    let hook = fx.origin.join("hooks/pre-receive");
    fs::remove_file(&hook).unwrap();
    git(&fx.seed, &["fetch", "origin", "--", &sha]);
    git(&fx.seed, &["merge", "--ff-only", &sha]);
    git(&fx.seed, &["push", "origin", "HEAD:main"]);
    host.now.set(t0() + ChronoDuration::hours(7));
    assert_eq!(only(&host.pass()).state, WState::W0);
    assert!(host.memory.borrow().backoff.is_empty(), "the alert's backoff is gone");
}

// ----------------------------------------------------------------------------
// A backoff ends when the clone's own origin/<default> shows nothing owed
// (#18014)
// ----------------------------------------------------------------------------

const PROTECTED: &str = "resync.branch-protection";

/// A ledger fed each finished pass, and every `(rule, state)` it published.
type Published = Arc<Mutex<Vec<(String, State)>>>;

fn alert_ledger() -> (Ledger, Published) {
    let seen: Published = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    (Ledger::at(None, move |a| sink.lock().unwrap().push((a.rule, a.state))), seen)
}

/// Fold `pass` into `ledger` as the daemon does after a pass, and return
/// everything the ledger has published so far.
fn fold(
    ledger: &mut Ledger,
    seen: &Published,
    host: &Host<'_>,
    pass: &WorkspacePass,
) -> Vec<(String, State)> {
    super::loom_ui::fold(ledger, &host.memory.borrow(), pass);
    seen.lock().unwrap().clone()
}

/// A host whose push was refused and left resync pull request #1 open: the
/// Critical alert is raised, and the backoff runs to the returned instant.
fn stranded<'f>(fx: &'f Fixture, name: &'static str) -> (Host<'f>, WorkspacePass, DateTime<Utc>) {
    refuse_main_only(fx);
    let host = Host::new(fx, name);
    let stale = fx.origin_head();
    let pass = host.pass();
    let report = only(&pass);
    assert_eq!(report.state, WState::W1, "{report:?}");
    assert!(reason(report).contains("resync pull request open: #1 "), "{report:?}");
    assert_eq!(pass.alerts.len(), 1, "{pass:?}");
    let until = t0() + ChronoDuration::hours(6);
    {
        let memory = host.memory.borrow();
        let b = &memory.backoff[&host.root];
        assert_eq!(
            (b.kind, b.failures, b.next_attempt, b.pr_open),
            (FailureKind::Protected, 1, until, true)
        );
        assert_eq!(b.commit.as_deref(), Some(stale.as_str()), "found at the stale commit");
    }
    (host, pass, until)
}

/// The merge queue has landed: the rule is lifted, and this host's resync
/// branch and pull request are gone.
fn landed(fx: &Fixture) {
    let branch = format!("refs/heads/chore/loom-resync-v{RUNNING}");
    git(&fx.origin, &["update-ref", "-d", &branch]);
    fx.forge.pulls.borrow_mut().clear();
    fs::remove_file(fx.origin.join("hooks/pre-receive")).unwrap();
}

/// Resync pull request #1 merges: main gains the resync commit.
fn merge_resync_pr(fx: &Fixture) -> String {
    let branch = format!("refs/heads/chore/loom-resync-v{RUNNING}");
    let sha = git(&fx.origin, &["rev-parse", &branch]);
    landed(fx);
    git(&fx.seed, &["fetch", "--quiet", "origin", "--", &sha]);
    git(&fx.seed, &["merge", "--quiet", "--ff-only", &sha]);
    git(&fx.seed, &["push", "--quiet", "origin", "HEAD:refs/heads/main"]);
    sha
}

/// A newer host resyncs the default branch to `version`, whose files need
/// `requires`.
fn newer_host_resyncs(fx: &Fixture, version: &str, requires: &str) -> String {
    landed(fx);
    let payload = Payload::from_defaults(
        fx.new_defaults.clone(),
        Stamp {
            version: v(version),
            commit: Some("b".repeat(40)),
            requires_daemon: requires.to_string(),
            release_build: true,
        },
    );
    fx.push_from_seed("resync by a newer host", |seed| {
        let outcome = resync_workspace_with(&payload, seed).unwrap();
        assert!(matches!(outcome, ResyncOutcome::Applied { .. }), "{outcome:?}");
    });
    fx.origin_head()
}

/// The clone's own `origin/main` comes to show what landed on the remote:
/// what the checkout step's fetch does, as it goes on asking a repo whose
/// push was refused.
fn origin_main_shows(host: &Host<'_>) -> String {
    git(
        &host.root,
        &[
            "fetch",
            "--quiet",
            "origin",
            "+refs/heads/main:refs/remotes/origin/main",
        ],
    );
    git(&host.root, &["rev-parse", "refs/remotes/origin/main"])
}

/// What the backoff stands at: failures, deadline, kind, and the open PR.
fn standing(host: &Host<'_>) -> (u32, DateTime<Utc>, FailureKind, bool) {
    let memory = host.memory.borrow();
    let b = &memory.backoff[&host.root];
    (b.failures, b.next_attempt, b.kind, b.pr_open)
}

#[test]
fn a_merged_resync_pull_request_ends_the_backoff_inside_the_window_from_the_clone_alone() {
    let fx = Fixture::new(STALE);
    let (host, first, until) = stranded(&fx, "host-a");
    let (mut ledger, seen) = alert_ledger();
    assert_eq!(fold(&mut ledger, &seen, &host, &first), [(PROTECTED.to_string(), State::Open)]);
    let queries = host.heads.requests.get();
    let calls = fx.forge.calls.borrow().len();

    // The PR merges, and the clone's own origin/main shows it.
    let merged = merge_resync_pr(&fx);
    host.advance(INTERVAL);
    assert!(host.now.get() < until, "still inside the backoff");
    assert_eq!(origin_main_shows(&host), merged);

    // The next pass reports the repo's new state, and the backoff is over,
    // with no head query, ls-remote, fetch, claim or pull request.
    let mut pass = None;
    let logs = crate::test_log_capture::capture_logs(|| pass = Some(host.pass()));
    let pass = pass.unwrap();
    let report = only(&pass);
    assert_eq!(report.state, WState::W0, "{report:?}");
    assert_eq!(report.reason, None, "{report:?}");
    assert_eq!(network(&pass), (0, 0, 0), "no head query, ls-remote or fetch");
    assert_eq!(host.heads.requests.get(), queries, "the forge was not asked");
    assert_eq!(fx.forge.calls.borrow().len(), calls, "no claim");
    assert!(fx.forge.pulls.borrow().is_empty(), "no pull request");
    assert!(pass.alerts.is_empty());
    assert!(host.memory.borrow().backoff.is_empty(), "{pass:?}");
    assert_eq!(
        fold(&mut ledger, &seen, &host, &pass),
        [
            (PROTECTED.to_string(), State::Open),
            (PROTECTED.to_string(), State::Resolved)
        ]
    );
    let said: Vec<_> = logs
        .iter()
        .filter(|(_, m)| m.contains("the backoff is over"))
        .collect();
    assert_eq!(said.len(), 1, "{logs:?}");
    assert_eq!(said[0].0, log::Level::Info, "{logs:?}");
    assert!(said[0].1.contains(&merged[..12]), "{logs:?}");

    // It stays current, at the one head query every pass costs.
    host.advance(INTERVAL);
    let again = host.pass();
    assert_eq!(only(&again).state, WState::W0);
    assert_eq!(network(&again), (1, 0, 0));
    assert!(host.memory.borrow().backoff.is_empty());
    assert_eq!(fold(&mut ledger, &seen, &host, &again).len(), 2, "nothing flaps");
}

#[test]
fn a_merged_resync_of_a_newer_release_ends_the_backoff_inside_the_window_and_after_it() {
    for (requires, state, name) in [
        ("0.19.772", WState::RepoAhead, "repo-ahead"),
        ("0.19.900", WState::W4, "W4"),
    ] {
        // Inside the backoff: this host (0.19.880) owes a repo that a newer
        // host resynced to 0.19.890 nothing, so the failure is over.
        let fx = Fixture::new(STALE);
        let (host, first, until) = stranded(&fx, "host-a");
        let (mut ledger, seen) = alert_ledger();
        assert_eq!(fold(&mut ledger, &seen, &host, &first).len(), 1);
        let calls = fx.forge.calls.borrow().len();
        let merged = newer_host_resyncs(&fx, "0.19.890", requires);
        host.advance(INTERVAL);
        assert!(host.now.get() < until, "{name}: still inside the backoff");
        assert_eq!(origin_main_shows(&host), merged);
        let pass = host.pass();
        let report = only(&pass);
        assert_eq!(report.state, state, "{name}: {report:?}");
        assert_eq!(report.installed.as_deref(), Some("0.19.890"), "{name}: {report:?}");
        assert_eq!(network(&pass), (0, 0, 0), "{name}: no head query, ls-remote or fetch");
        assert_eq!(fx.forge.calls.borrow().len(), calls, "{name}: no claim");
        assert!(host.memory.borrow().backoff.is_empty(), "{name}: {pass:?}");
        assert_eq!(
            fold(&mut ledger, &seen, &host, &pass),
            [
                (PROTECTED.to_string(), State::Open),
                (PROTECTED.to_string(), State::Resolved)
            ],
            "{name}"
        );

        // After the backoff too: the clone has not fetched, so the pass does.
        let fx = Fixture::new(STALE);
        let (host, first, until) = stranded(&fx, "host-b");
        let (mut ledger, seen) = alert_ledger();
        assert_eq!(fold(&mut ledger, &seen, &host, &first).len(), 1);
        let merged = newer_host_resyncs(&fx, "0.19.890", requires);
        host.now.set(until + ChronoDuration::seconds(1));
        let pass = host.pass();
        let report = only(&pass);
        assert_eq!(report.state, state, "{name}: {report:?}");
        assert_eq!(network(&pass), (1, 0, 1), "{name}: one head query, one fetch");
        assert_eq!(git(&host.root, &["rev-parse", "refs/remotes/origin/main"]), merged);
        assert!(host.memory.borrow().backoff.is_empty(), "{name}: {pass:?}");
        assert_eq!(
            fold(&mut ledger, &seen, &host, &pass),
            [
                (PROTECTED.to_string(), State::Open),
                (PROTECTED.to_string(), State::Resolved)
            ],
            "{name}"
        );
    }
}

#[test]
fn an_unmoved_default_branch_leaves_the_backoff_and_its_alert_as_they_were() {
    let fx = Fixture::new(STALE);
    let (host, first, until) = stranded(&fx, "host-a");
    let (mut ledger, seen) = alert_ledger();
    fold(&mut ledger, &seen, &host, &first);
    let stood = standing(&host);
    let first_reason = reason(only(&first)).to_string();
    let calls = fx.forge.calls.borrow().len();
    let queries = host.heads.requests.get();
    for minutes in [1i64, 30, 359] {
        host.now.set(t0() + ChronoDuration::minutes(minutes));
        assert!(host.now.get() < until, "still inside the backoff");
        let pass = host.pass();
        assert_eq!(only(&pass).state, WState::W1, "{pass:?}");
        assert_eq!(reason(only(&pass)), first_reason, "{pass:?}");
        assert_eq!(network(&pass), (0, 0, 0));
        assert_eq!(standing(&host), stood, "{pass:?}");
        assert_eq!(fold(&mut ledger, &seen, &host, &pass).len(), 1, "still open: nothing flaps");
    }
    assert_eq!(host.heads.requests.get(), queries);
    assert_eq!(fx.forge.calls.borrow().len(), calls);
    assert_eq!(fx.forge.pulls.borrow().len(), 1);
}

#[test]
fn a_default_branch_that_moved_to_a_still_stale_commit_keeps_the_backoff_and_its_alert() {
    let fx = Fixture::new(STALE);
    let (host, first, until) = stranded(&fx, "host-a");
    let (mut ledger, seen) = alert_ledger();
    fold(&mut ledger, &seen, &host, &first);
    let stood = standing(&host);
    let first_reason = reason(only(&first)).to_string();
    let found_at = host.memory.borrow().backoff[&host.root].commit.clone();
    let calls = fx.forge.calls.borrow().len();

    // Someone lands unrelated work; the clone's origin/main shows it.
    fs::remove_file(fx.origin.join("hooks/pre-receive")).unwrap();
    fx.push_from_seed("unrelated work", |seed| write(&seed.join("src.txt"), "x\n"));
    host.advance(INTERVAL);
    let moved = origin_main_shows(&host);
    assert_ne!(Some(moved.as_str()), found_at.as_deref(), "the branch moved");
    assert!(host.now.get() < until, "still inside the backoff");

    // Still stale at the new commit: the backoff paces the retry as before.
    let pass = host.pass();
    let report = only(&pass);
    assert_eq!(report.state, WState::W1, "{report:?}");
    assert_eq!(reason(report), first_reason, "{report:?}");
    assert_eq!(report.commit.as_deref(), found_at.as_deref(), "the finding it backs off from");
    assert_eq!(network(&pass), (0, 0, 0));
    assert_eq!(standing(&host), stood);
    assert_eq!(fx.forge.calls.borrow().len(), calls, "no claim, no push");
    assert_eq!(fx.forge.pulls.borrow().len(), 1, "no second pull request");
    assert_eq!(fold(&mut ledger, &seen, &host, &pass).len(), 1, "the alert stays open");
    // The new commit was read, so its verdict is kept for after the backoff.
    assert_eq!(host.memory.borrow().verdicts[&host.root].commit, moved);
}

#[test]
fn an_interrupted_newer_resync_on_the_default_branch_is_no_completed_merge() {
    let fx = Fixture::new(STALE);
    let (host, first, until) = stranded(&fx, "host-a");
    let (mut ledger, seen) = alert_ledger();
    fold(&mut ledger, &seen, &host, &first);
    let stood = standing(&host);
    let calls = fx.forge.calls.borrow().len();

    // `repo-ahead`, but a newer daemon's resync that did not finish: its
    // files are a mix of two releases, so the PR may still be unmerged.
    fs::remove_file(fx.origin.join("hooks/pre-receive")).unwrap();
    let interrupted = metadata("0.19.800", Some("0.19.772")).replacen(
        "{\n",
        "{\n  \"resync_pending\": \"0.19.890\",\n",
        1,
    );
    fx.push_from_seed("interrupted resync", |seed| {
        write(&seed.join(INSTALL_METADATA_PATH), &interrupted)
    });
    host.advance(INTERVAL);
    origin_main_shows(&host);
    assert!(host.now.get() < until, "still inside the backoff");

    let pass = host.pass();
    let report = only(&pass);
    assert_eq!(report.state, WState::W1, "the remembered finding: {report:?}");
    assert!(reason(report).starts_with("backoff until "), "{report:?}");
    assert_eq!(network(&pass), (0, 0, 0));
    assert_eq!(standing(&host), stood);
    assert_eq!(fx.forge.calls.borrow().len(), calls);
    assert_eq!(fold(&mut ledger, &seen, &host, &pass).len(), 1, "the alert stays open");
}

#[test]
fn a_pass_that_cannot_classify_the_moved_default_branch_keeps_the_alert() {
    // The commit origin/main moved to has metadata this daemon cannot read.
    let fx = Fixture::new(STALE);
    let (host, first, until) = stranded(&fx, "host-a");
    let (mut ledger, seen) = alert_ledger();
    fold(&mut ledger, &seen, &host, &first);
    let stood = standing(&host);
    let calls = fx.forge.calls.borrow().len();
    fs::remove_file(fx.origin.join("hooks/pre-receive")).unwrap();
    fx.push_from_seed("broken metadata", |seed| {
        write(&seed.join(INSTALL_METADATA_PATH), "{ not json")
    });
    host.advance(INTERVAL);
    origin_main_shows(&host);
    assert!(host.now.get() < until, "still inside the backoff");
    let pass = host.pass();
    assert_eq!(only(&pass).state, WState::W1, "the remembered finding: {pass:?}");
    assert!(reason(only(&pass)).starts_with("backoff until "), "{pass:?}");
    assert_eq!(network(&pass), (0, 0, 0));
    assert_eq!(standing(&host), stood);
    assert_eq!(fx.forge.calls.borrow().len(), calls);
    assert_eq!(fold(&mut ledger, &seen, &host, &pass).len(), 1, "the alert stays open");

    // Or this host cannot classify anything: a non-release build.
    let fx = Fixture::new(STALE);
    let (host, first, until) = stranded(&fx, "host-b");
    let (mut ledger, seen) = alert_ledger();
    fold(&mut ledger, &seen, &host, &first);
    let stood = standing(&host);
    merge_resync_pr(&fx);
    host.advance(INTERVAL);
    origin_main_shows(&host);
    assert!(host.now.get() < until, "still inside the backoff");
    let pass = host.pass_with(Mode::Write, &|| Err(NotCurrent::NotAReleaseBuild), None);
    assert_eq!(only(&pass).state, WState::W1, "the remembered finding: {pass:?}");
    assert!(reason(only(&pass)).contains("backoff until "), "{pass:?}");
    assert_eq!(network(&pass), (0, 0, 0));
    assert_eq!(standing(&host), stood);
    assert_eq!(fold(&mut ledger, &seen, &host, &pass).len(), 1, "the alert stays open");
}

#[test]
fn a_host_that_may_not_write_still_notices_the_merge() {
    // `fleet.autoApply` off: the pass runs in Check mode.
    let fx = Fixture::new(STALE);
    let (host, first, until) = stranded(&fx, "host-a");
    let (mut ledger, seen) = alert_ledger();
    fold(&mut ledger, &seen, &host, &first);
    let merged = merge_resync_pr(&fx);
    host.advance(INTERVAL);
    assert!(host.now.get() < until, "still inside the backoff");
    assert_eq!(origin_main_shows(&host), merged);
    let pass = host.pass_with(Mode::Check, &|| Ok(()), None);
    assert!(!pass.online);
    assert_eq!(only(&pass).state, WState::W0, "{pass:?}");
    assert_eq!(network(&pass), (0, 0, 0));
    assert!(host.memory.borrow().backoff.is_empty(), "{pass:?}");
    assert_eq!(fold(&mut ledger, &seen, &host, &pass).len(), 2, "resolved");

    // Paused: a Write pass whose gate refuses.
    let fx = Fixture::new(STALE);
    let (host, first, until) = stranded(&fx, "host-b");
    let (mut ledger, seen) = alert_ledger();
    fold(&mut ledger, &seen, &host, &first);
    let merged = merge_resync_pr(&fx);
    host.advance(INTERVAL);
    assert!(host.now.get() < until, "still inside the backoff");
    assert_eq!(origin_main_shows(&host), merged);
    let pass = host.pass_with(Mode::Write, &|| Err(NotCurrent::Draining), None);
    assert_eq!(only(&pass).state, WState::W0, "{pass:?}");
    assert_eq!(network(&pass), (0, 0, 0));
    assert!(host.memory.borrow().backoff.is_empty(), "{pass:?}");
    assert_eq!(fold(&mut ledger, &seen, &host, &pass).len(), 2, "resolved");
}

#[test]
fn the_checkout_step_is_what_shows_the_merge_to_a_backed_off_resync() {
    // The resync half asks nothing of a backed-off repo; the checkout half
    // goes on asking it, so the clone's origin/main shows the merge and the
    // next resync pass, with no request of its own, ends the backoff.
    let fx = Fixture::new(STALE);
    let (host, first, until) = stranded(&fx, "host-a");
    let (mut ledger, seen) = alert_ledger();
    fold(&mut ledger, &seen, &host, &first);
    let stale = fx.origin_head();
    let merged = merge_resync_pr(&fx);
    assert_ne!(merged, stale);
    assert_eq!(git(&host.root, &["rev-parse", "refs/remotes/origin/main"]), stale);

    let step = online::checkout_after(&first, &host.root);
    assert_eq!((step.probes, step.fetches), (1, 1), "{step:?}");
    assert_eq!(git(&host.root, &["rev-parse", "refs/remotes/origin/main"]), merged);

    host.advance(INTERVAL);
    let pass = host.pass();
    assert_eq!(only(&pass).state, WState::W0, "{pass:?}");
    assert_eq!(network(&pass), (0, 0, 0), "the resync half asked nothing");
    assert!(host.memory.borrow().backoff.is_empty(), "{pass:?}");
    assert_eq!(fold(&mut ledger, &seen, &host, &pass).len(), 2, "resolved");
    assert!(host.now.get() < until);
}

#[test]
fn other_failures_double_the_backoff_and_alert_on_the_third() {
    assert_eq!(Memory::delay(INTERVAL, 1), Duration::from_secs(60));
    assert_eq!(Memory::delay(INTERVAL, 2), Duration::from_secs(120));
    assert_eq!(Memory::delay(INTERVAL, 3), Duration::from_secs(240));
    assert_eq!(Memory::delay(INTERVAL, 9), Duration::from_secs(15_360));
    assert_eq!(Memory::delay(INTERVAL, 10), BACKOFF_CAP, "capped at 6h");
    assert_eq!(Memory::delay(INTERVAL, 400), BACKOFF_CAP);

    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    let mut alerts = Vec::new();
    for (n, wait) in [(1u32, 60), (2, 120), (3, 240)] {
        // The forge is down for the claim.
        fx.forge
            .fault("POST repos/acme/app/git/commits", Fault::Status(503));
        let pass = host.pass();
        let report = only(&pass);
        assert_eq!(report.state, WState::W1);
        let until = host.now.get() + ChronoDuration::seconds(wait);
        assert!(
            reason(report).starts_with(&format!("backoff until {}: claim: ", stamp(until))),
            "failure {n}: {report:?}"
        );
        assert!(reason(report).contains("503"));
        alerts.push(pass.alerts.len());
        host.now.set(until + ChronoDuration::seconds(1));
    }
    assert_eq!(alerts, vec![0, 0, 1], "alert on the third consecutive failure");

    // The forge is back: the resync lands and the count starts over.
    assert_eq!(only(&host.pass()).state, WState::W0);
    assert!(host.memory.borrow().backoff.is_empty());
}

// ----------------------------------------------------------------------------
// Skips, modes, bounds
// ----------------------------------------------------------------------------

#[test]
fn the_source_repo_a_non_github_remote_and_an_uninstalled_repo_are_skipped() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");

    let source = fx.clone_as("loom-source");
    write(&source.join(".loom-source"), "");
    let elsewhere = fx.clone_as("gitea-hosted");
    write(&elsewhere.join(".not-github"), "");
    fx.push_from_seed("uninstall loom", |seed| {
        fs::remove_file(seed.join(INSTALL_METADATA_PATH)).unwrap();
    });

    let roots = [source, elsewhere, host.root.clone()];
    let pass = host.pass_over(&roots, Mode::Write, &|| Ok(()), None);
    let found: Vec<(WState, &str)> = pass
        .workspaces
        .iter()
        .map(|w| (w.state, reason(w)))
        .collect();
    assert_eq!(
        found,
        vec![
            (WState::Skipped, "the Loom source repo installs from its own tree"),
            (WState::Skipped, "forge-unsupported: origin is not a GitHub remote"),
            (WState::Skipped, "Loom is not installed on the default branch"),
        ]
    );
    assert!(fx.forge.calls.borrow().is_empty());
    assert!(pass.alerts.is_empty());
}

#[test]
fn a_repo_this_host_may_not_write_is_reported_and_not_claimed() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    write(&host.root.join(".read-only-credential"), "");
    let before = fx.origin_head();
    for _ in 0..2 {
        let pass = host.pass();
        let report = only(&pass);
        assert_eq!(report.state, WState::W1);
        assert_eq!(
            reason(report),
            "not written from this host: the credential has READ on acme/app, not WRITE"
        );
        // This host's standing, not a failure of the repo: another host may
        // be able to write it.
        assert!(pass.alerts.is_empty());
    }
    assert!(host.memory.borrow().backoff.is_empty());
    assert!(fx.forge.calls.borrow().is_empty(), "no claim without write scope");
    assert_eq!(fx.origin_head(), before);
}

#[test]
fn check_mode_classifies_and_never_claims_or_writes() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    let before = fx.origin_head();
    let pass = host.pass_with(Mode::Check, &|| Ok(()), None);
    assert_eq!(only(&pass).state, WState::W1);
    assert_eq!(pass.host, None, "the host is in H0; it just may not write");
    assert!(fx.forge.calls.borrow().is_empty());
    assert_eq!(fx.origin_head(), before);
    assert!(host.resync_worktrees().is_empty());
}

#[test]
fn at_most_one_resync_per_pass() {
    let fx = Fixture::new(STALE);
    let other = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    let second = other.clone_as("second-repo");
    let roots = [host.root.clone(), second];

    let first = host.pass_over(&roots, Mode::Write, &|| Ok(()), None);
    let states: Vec<WState> = first.workspaces.iter().map(|w| w.state).collect();
    assert_eq!(states, vec![WState::W0, WState::W1], "one W2, the other waits a tick");
    let next = host.pass_over(&roots, Mode::Write, &|| Ok(()), None);
    let states: Vec<WState> = next.workspaces.iter().map(|w| w.state).collect();
    assert_eq!(states, vec![WState::W0, WState::W0]);
}

#[test]
fn the_operators_checkout_is_never_touched_and_a_stale_worktree_is_cleaned() {
    let fx = Fixture::new(STALE);
    let host = Host::new(&fx, "host-a");
    // Uncommitted work in the main checkout, on a file the resync changes,
    // plus an untracked file.
    let dirty = host.root.join(".loom/scripts/a.sh");
    fs::write(&dirty, "#!/bin/sh\necho MY LOCAL EDIT\n").unwrap();
    write(&host.root.join("notes.txt"), "scratch\n");
    // What a killed process leaves behind.
    let stale = host
        .root
        .join(".loom/worktrees")
        .join(format!("{WORKTREE_PREFIX}999999"));
    write(&stale.join("leftover"), "x\n");

    // The operator's last fetch, which a fetch of ours must not overwrite.
    // The branch moves first, so this pass does have to fetch.
    fx.push_from_seed("unrelated work", |seed| write(&seed.join("src.txt"), "x\n"));
    let fetch_head = host.root.join(".git/FETCH_HEAD");
    fs::write(&fetch_head, "the operator's own\n").unwrap();

    let head = git(&host.root, &["rev-parse", "HEAD"]);
    let branch = git(&host.root, &["rev-parse", "refs/heads/main"]);
    let status = git(&host.root, &["status", "--porcelain"]);

    assert_eq!(only(&host.pass()).state, WState::W0);

    assert_eq!(fs::read(&dirty).unwrap(), b"#!/bin/sh\necho MY LOCAL EDIT\n");
    assert_eq!(fs::read(host.root.join("notes.txt")).unwrap(), b"scratch\n");
    assert_eq!(git(&host.root, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&host.root, &["rev-parse", "refs/heads/main"]), branch, "not fast-forwarded");
    assert_eq!(git(&host.root, &["status", "--porcelain"]), status);
    assert_eq!(fs::read(&fetch_head).unwrap(), b"the operator's own\n", "FETCH_HEAD is theirs");
    assert!(!stale.exists(), "the leftover worktree is removed");
    assert!(host.resync_worktrees().is_empty());
    assert_eq!(
        fx.origin_file(".loom/scripts/a.sh"),
        "#!/bin/sh\necho new",
        "origin got the payload"
    );
}

// ----------------------------------------------------------------------------
// Status
// ----------------------------------------------------------------------------

#[test]
fn status_shows_each_workspace_and_an_old_snapshot_still_reads() {
    let pass = WorkspacePass {
        running: RUNNING.to_string(),
        host: Some(NotCurrent::Draining.host_note()),
        workspaces: vec![
            WorkspaceReport {
                root: PathBuf::from("/src/app"),
                repo: Some("acme/app".to_string()),
                state: WState::W1,
                installed: Some("0.19.800".to_string()),
                requires_daemon: None,
                reason: Some("claim held by host-b since 2026-10-08T12:00:00Z".to_string()),
                hold: None,
                refusal: None,
                commit: None,
            },
            WorkspaceReport {
                root: PathBuf::from("/src/lib"),
                repo: None,
                state: WState::RepoAhead,
                installed: None,
                requires_daemon: None,
                reason: None,
                hold: None,
                refusal: None,
                commit: None,
            },
        ],
        ..WorkspacePass::default()
    };
    assert_eq!(
        pass.lines(),
        vec![
            "  workspaces: host not H0: draining; reporting only",
            "  workspace acme/app: W1 (claim held by host-b since 2026-10-08T12:00:00Z), \
             installed 0.19.800",
            "  workspace /src/lib: repo-ahead",
        ]
    );
    let json = serde_json::to_value(&pass).unwrap();
    assert_eq!(json["workspaces"][1]["state"], "repo-ahead");
    assert_eq!(json["workspaces"][0]["state"], "W1");
    assert!(json.get("alerts").is_none());
    assert_eq!(serde_json::from_value::<WorkspacePass>(json).unwrap(), pass);
    assert!(WorkspacePass::default().is_unset());
    assert!(WorkspacePass::default().lines().is_empty());
}

#[path = "workspace_resync_bounds.rs"]
mod bounds;
mod dogfood;
#[path = "workspace_resync_heads.rs"]
mod head_check;
#[path = "workspace_resync_hold.rs"]
mod hold_pass;
#[path = "workspace_resync_linked.rs"]
mod linked;
#[path = "workspace_resync_online.rs"]
mod online;
#[path = "workspace_resync_supersede.rs"]
mod supersede;
#[path = "workspace_resync_surfaces.rs"]
mod surfaces;
#[path = "workspace_resync_wait.rs"]
mod wait_note;
