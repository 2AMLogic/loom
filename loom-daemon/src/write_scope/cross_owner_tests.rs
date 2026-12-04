//! #12606: a write to a repository owned by another account than the daemon
//! workspace root's is vetted under the credential it carries.
//!
//! The fleet shape: the daemon process runs under the workspace-root owner's
//! writer (`GH_CONFIG_DIR` = owner A's), and every managed checkout of another
//! owner B is registered against B's per-owner writer (#5401 / #5431). The
//! `gh` facade sends a write from B's checkout under B's writer
//! (`GhInvocation::env_plan`). The #9548 gate in front of the daemon's
//! in-process `GhForge` writes (the Champion re-evaluation ladder, dependency
//! parks, step refusals) used to probe the *process* credential instead, so
//! every such write was refused "not in this App installation" although the
//! write itself would have succeeded.
//!
//! The fake `gh` here answers like GitHub does for App installation tokens:
//! B's writer lists B's repository in `installation/repositories`, A's writer
//! does not and gets a 404 for B's repository. It logs `GH_CONFIG_DIR` and
//! argv for every call, so the tests can say which credential each call ran
//! under.

use crate::test_git_helpers::run as git;
use std::path::{Path, PathBuf};

use super::*;
use crate::operator_decision::cli::GhForge;
use crate::step_dispatch::reeval_ladder;
use crate::step_role::StepRole;
use crate::telemetry::kinds::write_scope_refused::RefusalClass;

use crate::env_test_support::EnvGuard;

const OWNER_B: &str = "xowner-b-12606";
const OWNER_C: &str = "xowner-c-13306";

/// The two-owner host: A's writer as the process credential, B's checkout
/// registered against B's writer, and the fake `gh`.
struct TwoOwners {
    _tmp: tempfile::TempDir,
    _env: EnvGuard,
    tmp: PathBuf,
    root_b: PathBuf,
    repo_b: String,
    a_cfg: PathBuf,
    b_cfg: PathBuf,
    log: PathBuf,
    /// The scratch machine workspace registry (`LOOM_WORKSPACES_PATH`).
    registry: PathBuf,
}

impl TwoOwners {
    /// `b_writes`: whether B's writer installation covers B's repository (the
    /// negative control turns it off).
    fn new(register_root: bool, b_writes: bool) -> Self {
        Self::build(register_root, b_writes, Vec::new())
    }

    /// [`TwoOwners::new`] with `extra_listed`: further repositories B's
    /// writer installation covers (#13306).
    fn build(register_root: bool, b_writes: bool, extra_listed: Vec<String>) -> Self {
        crate::credential_preflight::clear_owner_root_registry();
        probe::clear_memory();
        let tmp = tempfile::tempdir().unwrap();
        let tmp_dir = tmp.path().to_path_buf();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let repo_b = format!("{OWNER_B}/r{}", &id[..10]);
        let a_cfg = tmp.path().join("gh-config-owner-a");
        let b_cfg = tmp.path().join("gh-config-by-owner").join(OWNER_B);
        std::fs::create_dir_all(&a_cfg).unwrap();
        std::fs::create_dir_all(&b_cfg).unwrap();
        let root_b = tmp.path().join("checkout-b");
        std::fs::create_dir_all(root_b.join(".loom")).unwrap();
        git(&root_b, &["init", "-q"]);
        git(
            &root_b,
            &[
                "remote",
                "add",
                "origin",
                &format!("https://github.com/{repo_b}.git"),
            ],
        );
        if register_root {
            crate::credential_preflight::register_root_gh_config_dir(&root_b, &b_cfg);
        }
        crate::credential_preflight::register_owner_gh_config_dir(OWNER_B, &b_cfg);

        let log = tmp.path().join("gh.log");
        let mut listing = if b_writes {
            vec![repo_b.clone()]
        } else {
            vec![format!("{OWNER_B}/some-other-repo")]
        };
        listing.extend(extra_listed);
        let gh = tmp.path().join("gh");
        let script = format!(
            "#!/bin/sh\n\
             printf '%s|%s\\n' \"$GH_CONFIG_DIR\" \"$*\" >> '{log}'\n\
             if [ \"$GH_CONFIG_DIR\" = '{b}' ]; then\n\
               case \"$*\" in\n\
                 'api repos/{repo}-read-only --jq'*) echo '{{\"pull\":true}}'; exit 0;;\n\
                 *installation/repositories*) printf '%s\\n' {listing}; exit 0;;\n\
                 'api repos/{repo} --jq'*) echo '{{}}'; exit 0;;\n\
                 'api repos/{repo}/issues/7') echo '{{\"body\":\"held\",\"labels\":[]}}'; exit 0;;\n\
                 'api repos/{repo}/pulls/7') echo '{{\"head\":{{\"sha\":\"{head}\"}}}}'; exit 0;;\n\
                 'api -X PATCH repos/{repo}/issues/7'*) echo '{{}}'; exit 0;;\n\
               esac\n\
             fi\n\
             case \"$*\" in\n\
               *installation/repositories*) printf '%s\\n' someone-else/unrelated; exit 0;;\n\
             esac\n\
             echo 'gh: Not Found (HTTP 404)' >&2\n\
             exit 1\n",
            log = log.display(),
            b = b_cfg.display(),
            head = LADDER_HEAD,
            listing = listing.join(" "),
            repo = repo_b,
        );
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let cache = tmp.path().join("write-scope-cache");
        let registry = tmp.path().join("workspaces.json");
        let env = EnvGuard::set("GH_CONFIG_DIR", &a_cfg)
            .and_set("LOOM_GH_BIN", Some(gh.as_os_str()))
            .and_set("LOOM_WRITE_SCOPE_CACHE_DIR", Some(cache.as_os_str()))
            .and_set("LOOM_INSTALLATION_SNAPSHOT", Some(std::ffi::OsStr::new("0")))
            .and_set("LOOM_WORKSPACES_PATH", Some(registry.as_os_str()))
            .and_set("LOOM_AUTO_TRUST", Some(std::ffi::OsStr::new("0")))
            .and_set("GH_TOKEN", None)
            .and_set("GITHUB_TOKEN", None)
            .and_set("GH_REPO", None)
            .and_set("LOOM_REPO", None);
        Self {
            _tmp: tmp,
            _env: env,
            tmp: tmp_dir,
            root_b,
            repo_b,
            a_cfg,
            b_cfg,
            log,
            registry,
        }
    }

    /// A further checkout whose `origin` names `repo`, with a `.loom`
    /// directory when `loom_installed` (which alone makes it managed,
    /// [`is_managed`]).
    fn checkout(&self, name: &str, repo: &str, loom_installed: bool) -> PathBuf {
        let root = self.tmp.join(name);
        std::fs::create_dir_all(&root).unwrap();
        if loom_installed {
            std::fs::create_dir_all(root.join(".loom")).unwrap();
        }
        git(&root, &["init", "-q"]);
        git(
            &root,
            &[
                "remote",
                "add",
                "origin",
                &format!("https://github.com/{repo}.git"),
            ],
        );
        root
    }

    /// Register `root` in the machine workspace registry while the "daemon"
    /// runs (#13306), the way a surface that persists the registry does:
    /// `ipc` is `handle_register_workspace`'s load-add-save; otherwise the
    /// roster pass's [`crate::fleet_sync::apply_change`]. Neither binds the
    /// root to a writer: the production lookup has to.
    fn register_at_runtime(&self, root: &Path, via_ipc: bool) {
        use crate::workspace_registry::WorkspaceRegistry;
        if via_ipc {
            let mut registry = WorkspaceRegistry::load(&self.registry).unwrap();
            registry.add(root, None).unwrap();
            registry.save(&self.registry).unwrap();
            return;
        }
        crate::fleet_sync::apply_change(
            &self.registry,
            &crate::fleet_store::roster::Change::Add {
                name: root.display().to_string(),
                path: root.to_path_buf(),
                weight: 1,
                maintain_only: false,
            },
        )
        .unwrap();
    }

    /// Verify both the installation probed by the first dispatch and the
    /// credential a subsequent write from the same checkout carries.
    fn assert_dispatch_uses_b_writer(&self, root: &Path) {
        assert!(gate_root_with(root, &default_gh(), "dispatch"), "{}", root.display());
        let calls = self.calls();
        let b = Self::dir(&self.b_cfg);
        assert!(
            calls
                .iter()
                .any(|(_, argv)| argv.contains("installation/repositories")),
            "expected an installation probe: {calls:?}"
        );
        assert!(calls.iter().all(|(dir, _)| dir == &b), "expected only B's writer: {calls:?}");

        let mut cmd = std::process::Command::new("true");
        crate::credential_preflight::apply_gh_config_for_root(&mut cmd, root);
        assert!(cmd
            .get_envs()
            .any(|(k, v)| k == "GH_CONFIG_DIR" && v == Some(self.b_cfg.as_os_str())));
    }

    /// `(GH_CONFIG_DIR, argv)` of every `gh` call so far.
    fn calls(&self) -> Vec<(String, String)> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once('|'))
            .map(|(d, a)| (d.to_string(), a.to_string()))
            .collect()
    }

    fn dir(p: &Path) -> String {
        p.display().to_string()
    }
}

impl Drop for TwoOwners {
    fn drop(&mut self) {
        crate::credential_preflight::clear_owner_root_registry();
        probe::clear_memory();
    }
}

/// The head the fake forge answers for PR 7 (#16798): the rung names it.
const LADDER_HEAD: &str = "79219f91aa6cc9b41d3bb79a619789a655248539";

/// The fleet case end to end: the Champion ladder marker written through the
/// daemon's `GhForge` from B's checkout. The gate probes B's writer and
/// admits the write, and the PATCH itself runs under B's writer. A's writer
/// (the process credential) is never asked about B's repository, and no
/// other credential (a reader's included) carries the write.
#[test]
// Two keys, nested as `write_scope_test_support` documents: the
// `write_scope_cache` group outside, because `TwoOwners` sets the
// process-global `LOOM_WRITE_SCOPE_CACHE_DIR` every writer in that group
// shares, and the default key inside, because the gate reads `LOOM_REPO` /
// `GH_REPO`, whose writers hold it. The other TwoOwners tests nest the same
// two keys for the same reasons.
#[serial_test::serial(write_scope_cache)]
fn the_ladder_write_on_a_cross_owner_repo_runs_and_is_vetted_under_the_item_owners_writer() {
    the_ladder_write_on_a_cross_owner_repo_runs_and_is_vetted_under_the_item_owners_writer_body();
}

#[serial_test::serial]
fn the_ladder_write_on_a_cross_owner_repo_runs_and_is_vetted_under_the_item_owners_writer_body() {
    for register_root in [true, false] {
        let h = TwoOwners::new(register_root, true);
        let mut forge = GhForge::new(h.root_b.clone(), Some(h.repo_b.clone()))
            .with_call_site("step_ledger.reeval_ladder");
        let rec = reeval_ladder::record(&mut forge, 7, StepRole::ChampionMerge, chrono::Utc::now());
        assert!(rec.is_ok(), "register_root={register_root}: {rec:?}");
        // #16798: the rung names the head the PR is at, read through the
        // same per-owner writer as the body read.
        assert_eq!(rec.unwrap().head.as_deref(), Some(LADDER_HEAD));

        let calls = h.calls();
        assert!(
            calls
                .iter()
                .any(|(_, a)| a.contains(&format!("api repos/{}/pulls/7", h.repo_b))),
            "the head was read: {calls:?}"
        );
        let b = TwoOwners::dir(&h.b_cfg);
        let patches: Vec<_> = calls.iter().filter(|(_, a)| a.contains("PATCH")).collect();
        assert_eq!(patches.len(), 1, "{calls:?}");
        assert_eq!(patches[0].0, b, "the write carries B's writer: {calls:?}");
        let probes: Vec<_> = calls
            .iter()
            .filter(|(_, a)| {
                a.contains("installation/repositories")
                    || a.starts_with(&format!("api repos/{} --jq", h.repo_b))
            })
            .collect();
        assert!(!probes.is_empty(), "the gate probed: {calls:?}");
        for (dir, argv) in &probes {
            assert_eq!(dir, &b, "the probe `{argv}` ran under the write's credential: {calls:?}");
        }
        let a = TwoOwners::dir(&h.a_cfg);
        assert!(
            calls.iter().all(|(dir, _)| dir == &b),
            "nothing ran under A's writer ({a}) or any other credential: {calls:?}"
        );
    }
}

/// #12621: the spawn-time refusal's ledger write (`step_end::record_refusal`)
/// targets the work item's repo, so a checkout registered only under its repo
/// owner writes under that owner's writer, not the process credential.
#[test]
#[serial_test::serial(write_scope_cache)]
fn the_refusal_ledger_write_targets_the_item_repo_and_runs_under_the_owners_writer() {
    the_refusal_ledger_write_targets_the_item_repo_and_runs_under_the_owners_writer_body();
}

#[serial_test::serial]
fn the_refusal_ledger_write_targets_the_item_repo_and_runs_under_the_owners_writer_body() {
    for register_root in [true, false] {
        let h = TwoOwners::new(register_root, true);
        let _repo = EnvGuard::set("LOOM_REPO", &h.repo_b);
        let reg = crate::sweep_registry::SweepRegistry::new(
            crate::sweep_registry::SweepRegistryConfig::new(h.root_b.clone()),
        );
        let mut forge = crate::step_dispatch::step_end::refusal_forge(&reg, &h.root_b);
        let rec = reeval_ladder::record(&mut forge, 7, StepRole::ChampionMerge, chrono::Utc::now());
        assert!(rec.is_ok(), "register_root={register_root}: {rec:?}");

        let calls = h.calls();
        let b = TwoOwners::dir(&h.b_cfg);
        assert!(calls.iter().any(|(_, a)| a.contains("PATCH")), "the write was sent: {calls:?}");
        assert!(
            calls.iter().all(|(dir, _)| dir == &b),
            "nothing ran under the process credential: {calls:?}"
        );
    }
}

/// The gate's own decision names the credential it probed: B's writer for
/// B's checkout, whether the checkout or only B's owner slug is registered.
#[test]
#[serial_test::serial(write_scope_cache)]
fn may_write_from_probes_the_credential_the_write_carries() {
    may_write_from_probes_the_credential_the_write_carries_body();
}

#[serial_test::serial]
fn may_write_from_probes_the_credential_the_write_carries_body() {
    let h = TwoOwners::new(true, true);
    let (d, dir) = may_write_decision(&h.root_b, Some(&h.repo_b), &default_gh());
    assert_eq!(d.verdict, Verdict::Allow(h.repo_b.clone()));
    assert_eq!(dir.as_deref(), Some(h.b_cfg.as_path()));
    // No explicit repo: the write's target is the checkout's origin and its
    // credential the checkout's registration.
    let (d, dir) = may_write_decision(&h.root_b, None, &default_gh());
    assert_eq!(d.verdict, Verdict::Allow(h.repo_b.clone()));
    assert_eq!(dir.as_deref(), Some(h.b_cfg.as_path()));
}

/// Re-registering a checkout can change its repository without changing its writer.
#[test]
#[serial_test::serial(write_scope_cache)]
fn first_dispatch_after_same_owner_reregistration_checks_the_new_repo() {
    first_dispatch_after_same_owner_reregistration_checks_the_new_repo_body();
}

#[serial_test::serial]
fn first_dispatch_after_same_owner_reregistration_checks_the_new_repo_body() {
    use crate::workspace_registry::WorkspaceRegistry;

    let h = TwoOwners::new(true, true);
    // Exercise the registered-workspace path through is_managed as well.
    std::fs::remove_dir(h.root_b.join(".loom")).unwrap();
    let mut registry = WorkspaceRegistry::default();
    let set_origin = |repo: &str| {
        git(
            &h.root_b,
            &[
                "remote",
                "set-url",
                "origin",
                &format!("https://github.com/{repo}.git"),
            ],
        );
    };
    let other = h.checkout("other", "observer/other", false);
    let read_only = format!("{}-read-only", h.repo_b);
    set_origin(&read_only);
    registry.add(&h.root_b, None).unwrap();
    registry.save_default().unwrap();
    assert!(is_managed(&other, Some("observer/other"), &read_only));
    assert!(!gate_root(&h.root_b, "dispatch"));

    assert!(registry.remove(&h.root_b));
    registry.save_default().unwrap();
    set_origin(&h.repo_b);
    registry.add(&h.root_b, None).unwrap();
    registry.save_default().unwrap();
    assert!(gate_root(&h.root_b, "dispatch"));
    assert!(!is_managed(&other, Some("observer/other"), &read_only));
    assert!(is_managed(&other, Some("observer/other"), &h.repo_b));

    let probes: Vec<_> = h
        .calls()
        .into_iter()
        .filter(|(_, args)| args.starts_with("api repos/"))
        .collect();
    let b = TwoOwners::dir(&h.b_cfg);
    assert_eq!(
        probes,
        vec![
            (b.clone(), format!("api repos/{read_only} --jq .permissions // {{}}")),
            (b, format!("api repos/{} --jq .permissions // {{}}", h.repo_b)),
        ]
    );
}

#[test]
#[serial_test::serial(write_scope_cache)]
fn dispatch_and_membership_share_remote_reads() {
    dispatch_and_membership_share_remote_reads_body();
}

#[serial_test::serial]
fn dispatch_and_membership_share_remote_reads_body() {
    let h = TwoOwners::new(true, true);
    let root = h.root_b.canonicalize().unwrap();
    h.register_at_runtime(&root, true);
    let other = h.checkout("other", "observer/other", false);

    target::REMOTE_READS.set(0);
    for _ in 0..4 {
        assert!(gate_root(&root, "dispatch"));
        assert!(is_managed(&other, Some("observer/other"), &h.repo_b));
    }
    assert_eq!(target::REMOTE_READS.get(), 1, "one read across both callers");

    // Membership refreshes the changed config before dispatch observes it.
    let read_only = format!("{}-read-only", h.repo_b);
    git(
        &root,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("https://github.com/{read_only}.git"),
        ],
    );
    assert!(is_managed(&other, Some("observer/other"), &read_only));
    assert!(!gate_root(&root, "dispatch"));
    assert_eq!(target::REMOTE_READS.get(), 2, "one read for the changed config");

    // Switching to the process credential is a real dispatch writer change.
    crate::credential_preflight::clear_owner_root_registry();
    assert!(!gate_root(&root, "dispatch"));
    assert_eq!(target::REMOTE_READS.get(), 3, "one read for the changed writer");
}

/// Nothing registered (a CLI process, a single-owner host): the gate keeps
/// probing this process's own credential, as before.
#[test]
#[serial_test::serial(write_scope_cache)]
fn with_nothing_registered_the_process_credential_is_probed() {
    with_nothing_registered_the_process_credential_is_probed_body();
}

#[serial_test::serial]
fn with_nothing_registered_the_process_credential_is_probed_body() {
    let h = TwoOwners::new(false, true);
    crate::credential_preflight::clear_owner_root_registry();
    let (d, dir) = may_write_decision(&h.root_b, Some(&h.repo_b), &default_gh());
    assert_eq!(dir, None);
    assert!(
        matches!(&d.verdict, Verdict::Deny(w) if w.contains(probe::NOT_IN_INSTALLATION)),
        "A's writer does not cover B's repository: {:?}",
        d.verdict
    );
    let a = TwoOwners::dir(&h.a_cfg);
    assert!(h.calls().iter().all(|(dir, _)| dir == &a), "{:?}", h.calls());
}

/// A refused `GhForge` write is exported: one `write_scope.refused` record
/// naming the call site, the repository and its owner, and the credential and
/// whose writer it is, so a cross-owner refusal is visible in telemetry.
#[test]
#[serial_test::serial(write_scope_cache)]
fn a_refused_ladder_write_exports_a_record_with_both_owners() {
    a_refused_ladder_write_exports_a_record_with_both_owners_body();
}

#[serial_test::serial]
fn a_refused_ladder_write_exports_a_record_with_both_owners_body() {
    let h = TwoOwners::new(true, false);
    let ((), captured) = crate::observability::ops::capture::capture(|| {
        let mut forge = GhForge::new(h.root_b.clone(), Some(h.repo_b.clone()))
            .with_call_site("step_ledger.reeval_ladder");
        let err = reeval_ladder::record(&mut forge, 7, StepRole::ChampionMerge, chrono::Utc::now())
            .unwrap_err();
        assert!(err.error.contains("refusing the write (#9548)"), "{}", err.error);
    });
    let records: Vec<_> = captured
        .records
        .into_iter()
        .filter_map(|r| match r {
            crate::telemetry::TelemetryRecord::WriteScopeRefused(r) => Some(r),
            _ => None,
        })
        .collect();
    assert_eq!(records.len(), 1, "{records:?}");
    let r = &records[0];
    assert_eq!(r.call_site, "step_ledger.reeval_ladder");
    assert_eq!(r.repo.as_deref(), Some(h.repo_b.as_str()));
    assert_eq!(r.repo_owner.as_deref(), Some(OWNER_B));
    assert_eq!(r.credential, format!("gh-config:{OWNER_B}"));
    assert_eq!(r.credential_owner.as_deref(), Some(OWNER_B));
    assert_eq!(r.reason, RefusalClass::NotInInstallation);
    assert!(
        h.calls().iter().all(|(_, a)| !a.contains("PATCH")),
        "a refused write is never sent"
    );
}

/// The per-call checks export too, with the process credential named as
/// `process` when nothing is registered.
#[test]
#[serial_test::serial(write_scope_cache)]
fn a_refused_may_write_from_names_the_process_credential() {
    a_refused_may_write_from_names_the_process_credential_body();
}

#[serial_test::serial]
fn a_refused_may_write_from_names_the_process_credential_body() {
    let h = TwoOwners::new(false, true);
    crate::credential_preflight::clear_owner_root_registry();
    let (v, captured) = crate::observability::ops::capture::capture(|| {
        may_write_from_at(&h.root_b, Some(&h.repo_b), "test.site")
    });
    assert!(!v.is_allowed());
    let r = captured
        .records
        .into_iter()
        .find_map(|r| match r {
            crate::telemetry::TelemetryRecord::WriteScopeRefused(r) => Some(r),
            _ => None,
        })
        .expect("a record");
    assert_eq!(r.call_site, "test.site");
    assert_eq!(r.credential, "gh-process-default");
    assert_eq!(r.credential_owner.as_deref(), Some("process"));
    assert_eq!(r.repo_owner.as_deref(), Some(OWNER_B));
}

fn unique() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..10].to_string()
}

/// #13306: a workspace registered while the daemon runs is in no startup
/// plan, so nothing bound it to its owner's writer, and its first dispatch
/// gate asked the process credential — A's writer — which refused it as
/// outside its installation until a restart. The gate now resolves the root
/// from its `origin` at first use: the probe runs under B's writer, admits
/// the repository, and the write it admits is bound to the same one. A's
/// writer is never asked. Through both surfaces that persist the registry
/// behind the daemon's back: the roster pass's add and the
/// `RegisterWorkspace` handler's write.
#[test]
#[serial_test::serial(write_scope_cache)]
fn a_workspace_registered_at_runtime_is_gated_under_its_owners_writer_at_first_use() {
    a_workspace_registered_at_runtime_is_gated_under_its_owners_writer_at_first_use_body();
}

#[serial_test::serial]
fn a_workspace_registered_at_runtime_is_gated_under_its_owners_writer_at_first_use_body() {
    for via_ipc in [false, true] {
        let late_repo = format!("{OWNER_B}/late-{}", unique());
        // The startup state: B's writer established, B's one checkout bound.
        let h = TwoOwners::build(true, true, vec![late_repo.clone()]);
        // A second B workspace arrives while the daemon runs. Nothing binds it.
        let late = h.checkout("late", &late_repo, true);
        h.register_at_runtime(&late, via_ipc);

        h.assert_dispatch_uses_b_writer(&late);
    }
}

/// #13306: the resolution widens nothing. An unmanaged checkout, one Loom
/// installed but never registered, a cross-owner repository whose owner has
/// no writer, and an owner whose directory the registry no longer names (one
/// the stale-credential reap evicted, #14548) are refused as before, under
/// the process credential — the only one the fake is ever asked — although
/// B's writer would list every one of them.
#[test]
#[serial_test::serial(write_scope_cache)]
fn an_unmanaged_unregistered_or_unwritten_target_stays_refused_under_the_process_credential() {
    an_unmanaged_unregistered_or_unwritten_target_stays_refused_under_the_process_credential_body();
}

#[serial_test::serial]
fn an_unmanaged_unregistered_or_unwritten_target_stays_refused_under_the_process_credential_body() {
    let repos: Vec<String> = ["unmanaged", "stray", "late"]
        .iter()
        .map(|n| format!("{OWNER_B}/{n}-{}", unique()))
        .collect();
    let c_repo = format!("{OWNER_C}/rc-{}", unique());
    let h = TwoOwners::build(true, true, [repos.clone(), vec![c_repo.clone()]].concat());

    // Registered, but its owner (C) has no writer here: B's is another
    // owner's and cannot stand in for it.
    let c_root = h.checkout("c", &c_repo, true);
    h.register_at_runtime(&c_root, false);
    assert!(!gate_root_with(&c_root, &default_gh(), "dispatch"));
    assert_eq!(crate::credential_preflight::gh_config_dir_for_root(&c_root), None);

    // Managed (a `.loom` checkout) but never registered: no plan covers it,
    // and the lookup resolves registered workspaces only.
    let stray = h.checkout("stray", &repos[1], true);
    assert!(!gate_root_with(&stray, &default_gh(), "dispatch"));

    // Not managed at all (the registry above is no longer empty, so the
    // checkout is not a registry-less daemon's own workspace): refused
    // before any credential is consulted.
    let unmanaged = h.checkout("unmanaged", &repos[0], false);
    assert!(!gate_root_with(&unmanaged, &default_gh(), "dispatch"));
    assert!(
        h.calls().iter().all(|(_, argv)| !argv.contains(&repos[0])),
        "an unmanaged target is never probed: {:?}",
        h.calls()
    );

    // Registered under B once the registry had stopped naming B's directory.
    let late = h.checkout("late", &repos[2], true);
    h.register_at_runtime(&late, true);
    crate::credential_preflight::unregister_owner_gh_config_dir(&h.b_cfg);
    assert!(!gate_root_with(&late, &default_gh(), "dispatch"));
    assert_eq!(crate::credential_preflight::gh_config_dir_for_root(&late), None);

    let calls = h.calls();
    let (a, b) = (TwoOwners::dir(&h.a_cfg), TwoOwners::dir(&h.b_cfg));
    assert!(
        calls.iter().any(|(_, argv)| argv.contains(&repos[2])),
        "the registered ones were probed: {calls:?}"
    );
    assert!(
        calls.iter().all(|(dir, _)| dir == &a),
        "only A's writer was asked, never B's ({b}): {calls:?}"
    );
}

/// #13306: a root the lookup already answered "no owner writer" for is
/// resolved again once its owner gains one — the refresh tick establishing B
/// after a startup mint that failed (#11957) — so the refusal is not for the
/// life of the process.
#[test]
#[serial_test::serial(write_scope_cache)]
fn a_root_refused_before_its_owner_had_a_writer_is_admitted_once_it_has_one() {
    a_root_refused_before_its_owner_had_a_writer_is_admitted_once_it_has_one_body();
}

#[serial_test::serial]
fn a_root_refused_before_its_owner_had_a_writer_is_admitted_once_it_has_one_body() {
    let late_repo = format!("{OWNER_B}/late-{}", unique());
    let h = TwoOwners::build(false, true, vec![late_repo.clone()]);
    // Keep another writer registered on both sides of B's registration.
    crate::credential_preflight::clear_owner_root_registry();
    let d_cfg = h.tmp.join("gh-config-by-owner/xowner-d");
    std::fs::create_dir_all(&d_cfg).unwrap();
    crate::credential_preflight::register_owner_gh_config_dir("xowner-d", &d_cfg);
    let late = h.checkout("late", &late_repo, true);
    h.register_at_runtime(&late, false);
    let (a, b) = (TwoOwners::dir(&h.a_cfg), TwoOwners::dir(&h.b_cfg));

    assert!(!gate_root_with(&late, &default_gh(), "dispatch"));
    assert!(
        h.calls().iter().all(|(dir, _)| dir == &a),
        "refused under the process credential: {:?}",
        h.calls()
    );

    crate::credential_preflight::register_owner_gh_config_dir(OWNER_B, &h.b_cfg);
    assert!(gate_root_with(&late, &default_gh(), "dispatch"));
    assert_eq!(
        crate::credential_preflight::gh_config_dir_for_root(&late),
        Some(h.b_cfg.clone())
    );
    let calls = h.calls();
    assert!(
        calls
            .iter()
            .any(|(dir, argv)| dir == &b && argv.contains("installation/repositories")),
        "re-probed under B's writer: {calls:?}"
    );
}

/// The probe's reads are read-for-write: pinned to the credential under test,
/// never reader-only, and that credential is not set aside for routing
/// (#12564 / #12588 make every other daemon read reader-only).
#[test]
fn the_probe_reads_stay_on_the_gated_writes_credential() {
    let dir = PathBuf::from("/tmp/gh-config-by-owner/xowner-b-12606");
    let p = probe::GhProbe::new(PathBuf::from("gh"), Some(dir.clone()));
    for args in [
        &["repos/a/b", "--jq", ".permissions // {}"][..],
        &["installation/repositories", "--paginate"][..],
    ] {
        let inv = p.invocation(args);
        assert!(!inv.is_reader_only(), "{args:?} is pinned to the writer");
        let inv = inv.route_site_credential();
        assert!(!inv.has_site_credential_set_aside(), "{args:?} keeps its credential");
        let plan = inv.env_plan(None);
        let cfg = plan
            .iter()
            .find(|e| e.key == "GH_CONFIG_DIR")
            .and_then(|e| e.value.clone());
        assert_eq!(cfg, Some(dir.clone().into_os_string()), "{args:?}");
    }
}

/// #13306: a lookup made before the workspace reached the registry is not an
/// answer. The registry file is then written by another surface, and the next
/// lookup binds the root to its owner's writer instead of replaying a cached
/// miss.
#[test]
#[serial_test::serial(write_scope_cache)]
fn a_lookup_before_registration_does_not_pin_the_root_to_the_process_credential() {
    a_lookup_before_registration_does_not_pin_the_root_to_the_process_credential_body();
}

#[serial_test::serial]
fn a_lookup_before_registration_does_not_pin_the_root_to_the_process_credential_body() {
    let late_repo = format!("{OWNER_B}/late-{}", unique());
    let h = TwoOwners::build(true, true, vec![late_repo.clone()]);
    let late = h.checkout("late", &late_repo, true);
    assert_eq!(crate::credential_preflight::gh_config_dir_for_root(&late), None);
    h.register_at_runtime(&late, true);
    assert_eq!(
        crate::credential_preflight::gh_config_dir_for_root(&late),
        Some(h.b_cfg.clone())
    );
}

/// #13306: owner names are case-insensitive, so an `origin` spelling the
/// established owner in another case finds the established writer.
#[test]
#[serial_test::serial(write_scope_cache)]
fn an_origin_spelling_the_owner_in_another_case_finds_its_writer() {
    an_origin_spelling_the_owner_in_another_case_finds_its_writer_body();
}

#[serial_test::serial]
fn an_origin_spelling_the_owner_in_another_case_finds_its_writer_body() {
    let late_repo = format!("{}/late-{}", OWNER_B.to_uppercase(), unique());
    let h = TwoOwners::build(true, true, Vec::new());
    let late = h.checkout("late", &late_repo, true);
    h.register_at_runtime(&late, false);
    assert_eq!(
        crate::credential_preflight::gh_config_dir_for_root(&late),
        Some(h.b_cfg.clone())
    );
}

/// #13306: a binding made at lookup time does not outlive the registration it
/// was made for: removed from the registry and added again under another
/// owner, the root binds to that owner's writer, and removed outright it
/// binds to none.
#[test]
#[serial_test::serial(write_scope_cache)]
fn a_binding_is_revalidated_when_the_workspace_is_replaced() {
    a_binding_is_revalidated_when_the_workspace_is_replaced_body();
}

#[serial_test::serial]
fn a_binding_is_revalidated_when_the_workspace_is_replaced_body() {
    use crate::workspace_registry::WorkspaceRegistry;
    let c_repo = format!("{OWNER_C}/rc-{}", unique());
    let h = TwoOwners::build(true, true, Vec::new());
    let c_cfg = h.tmp.join("gh-config-by-owner").join(OWNER_C);
    std::fs::create_dir_all(&c_cfg).unwrap();
    crate::credential_preflight::register_owner_gh_config_dir(OWNER_C, &c_cfg);

    let late = h.checkout("late", &format!("{OWNER_B}/late-{}", unique()), true);
    h.register_at_runtime(&late, true);
    assert_eq!(
        crate::credential_preflight::gh_config_dir_for_root(&late),
        Some(h.b_cfg.clone())
    );

    let mut registry = WorkspaceRegistry::load(&h.registry).unwrap();
    registry.remove(&late);
    registry.save(&h.registry).unwrap();
    git(
        &late,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("https://github.com/{c_repo}.git"),
        ],
    );
    h.register_at_runtime(&late, true);
    assert_eq!(crate::credential_preflight::gh_config_dir_for_root(&late), Some(c_cfg));

    let mut registry = WorkspaceRegistry::load(&h.registry).unwrap();
    registry.remove(&late);
    registry.save(&h.registry).unwrap();
    assert_eq!(crate::credential_preflight::gh_config_dir_for_root(&late), None);
}

/// #13306: a bind never republishes a writer that was evicted: with the
/// owner's writer gone it binds nothing and leaves no root registration.
#[test]
#[serial_test::serial(write_scope_cache)]
fn a_bind_after_the_writer_was_evicted_binds_nothing() {
    a_bind_after_the_writer_was_evicted_binds_nothing_body();
}

#[serial_test::serial]
fn a_bind_after_the_writer_was_evicted_binds_nothing_body() {
    let h = TwoOwners::build(true, true, Vec::new());
    let late = h.checkout("late", &format!("{OWNER_B}/late-{}", unique()), true);
    crate::credential_preflight::unregister_owner_gh_config_dir(&h.b_cfg);
    assert!(crate::credential_preflight::bind_root_to_registered_owner(
        &std::fs::canonicalize(&late).unwrap(),
        &format!("{OWNER_B}/x")
    )
    .is_none());
    assert_eq!(crate::credential_preflight::gh_config_dir_for_root(&late), None);
}

#[test]
#[serial_test::serial(write_scope_cache)]
fn first_dispatch_after_reregistering_a_process_owned_path_uses_the_new_owner() {
    first_dispatch_after_reregistering_a_process_owned_path_uses_the_new_owner_body();
}

#[serial_test::serial]
fn first_dispatch_after_reregistering_a_process_owned_path_uses_the_new_owner_body() {
    use crate::workspace_registry::WorkspaceRegistry;

    let repo = format!("{OWNER_B}/new-{}", unique());
    let h = TwoOwners::build(true, true, vec![repo.clone()]);
    // This checkout is managed through the registry alone.
    let root = h.checkout("reused", "owner-a/old", false);
    h.register_at_runtime(&root, false);
    assert_eq!(crate::credential_preflight::gh_config_dir_for_root(&root), None);

    // The old registration may already have gone through dispatch, caching
    // its target remotes as well as looking up its writer.
    assert!(!gate_root_with(&root, &default_gh(), "dispatch"));
    let prior_calls = h.calls();
    assert!(!prior_calls.is_empty());
    assert!(prior_calls
        .iter()
        .all(|(dir, _)| dir == &TwoOwners::dir(&h.a_cfg)));
    std::fs::write(&h.log, "").unwrap();

    let mut registry = WorkspaceRegistry::load(&h.registry).unwrap();
    assert!(registry.remove(&root));
    registry.save(&h.registry).unwrap();
    git(
        &root,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("https://github.com/{repo}.git"),
        ],
    );
    h.register_at_runtime(&root, false);

    h.assert_dispatch_uses_b_writer(&root);
}

#[test]
#[serial_test::serial(write_scope_cache)]
fn dispatch_uses_the_replacement_writer_for_an_already_bound_root() {
    dispatch_uses_the_replacement_writer_for_an_already_bound_root_body();
}

#[serial_test::serial]
fn dispatch_uses_the_replacement_writer_for_an_already_bound_root_body() {
    use crate::credential_preflight::{gh_config_dir_for_root, register_owner_gh_config_dir};

    let repo = format!("{OWNER_B}/new-{}", unique());
    let h = TwoOwners::build(true, true, vec![repo.clone()]);
    let root = h.checkout("late", &repo, true);
    h.register_at_runtime(&root, true);
    let old_writer = h.tmp.join("old-writer");
    std::fs::create_dir(&old_writer).unwrap();
    register_owner_gh_config_dir(OWNER_B, &old_writer);
    assert_eq!(gh_config_dir_for_root(&root), Some(old_writer));

    register_owner_gh_config_dir(OWNER_B, &h.b_cfg);
    h.assert_dispatch_uses_b_writer(&root);
}
