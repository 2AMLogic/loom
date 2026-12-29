//! #11957: per-owner credentials are established after a failed startup mint,
//! retried with bounded backoff, and expire the refusals cached without them.
//!
//! Every test holds the default `serial_test` key: the per-owner registries
//! are process-global, and the `credential_preflight` tests that clear them
//! (`clear_owner_root_registry`) hold that key.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

use super::*;
use crate::forge_repo_facts::installation::tests::{page, Listing};
use crate::forge_repo_facts::test_support::Env;
use crate::write_scope::probe::{self, CacheScope, Permission, PermissionProbe};

/// A minter that answers from a script of outcomes (the last one repeats)
/// and counts its calls.
struct ScriptedMinter {
    outcomes: RefCell<Vec<GithubAppOutcome>>,
    calls: Cell<usize>,
}

impl ScriptedMinter {
    fn new(outcomes: Vec<GithubAppOutcome>) -> Self {
        Self {
            outcomes: RefCell::new(outcomes),
            calls: Cell::new(0),
        }
    }
}

impl GithubAppMinter for ScriptedMinter {
    fn mint(&self, _owner_repo: &str) -> GithubAppOutcome {
        self.calls.set(self.calls.get() + 1);
        let mut o = self.outcomes.borrow_mut();
        if o.len() > 1 {
            o.remove(0)
        } else {
            o[0].clone()
        }
    }
}

fn minted() -> GithubAppOutcome {
    GithubAppOutcome::Minted {
        token: "ghs_test_not_a_secret".into(),
        installation_id: "2".into(),
        app_id: "1".into(),
        expires_at: "2099-01-01T00:00:00Z".into(),
    }
}

fn timed_out() -> GithubAppOutcome {
    GithubAppOutcome::Error("`bash` timed out after 90s".into())
}

/// Points the probe's disk cache at a scratch directory for one test.
struct ScratchCache;

impl ScratchCache {
    fn new(dir: &Path) -> Self {
        std::env::set_var("LOOM_WRITE_SCOPE_CACHE_DIR", dir.join("write-scope"));
        probe::clear_memory();
        Self
    }
}

impl Drop for ScratchCache {
    fn drop(&mut self) {
        std::env::remove_var("LOOM_WRITE_SCOPE_CACHE_DIR");
        probe::clear_memory();
    }
}

/// A probe under the process credential (`key_dir: None`) that counts how
/// often the cache in front of it lets a question through.
struct Counting {
    answer: RefCell<Permission>,
    calls: Cell<usize>,
}

impl PermissionProbe for Counting {
    fn permission(&self, _repo: &str) -> Permission {
        self.calls.set(self.calls.get() + 1);
        self.answer.borrow().clone()
    }
    fn cache_scope(&self) -> CacheScope {
        CacheScope::GitHub
    }
}

fn unique(prefix: &str) -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("{prefix}{}", &id[..12])
}

/// The incident: the startup mint timed out, so no per-owner pass ran and
/// the cross-owner root was gated under the home owner's credential, which
/// refused it as outside its installation and cached that. The first
/// refresh tick that mints again runs the pass: the root gets its owner's
/// credential, the gate admits it, and the cached refusal is expired.
#[test]
#[serial_test::serial(write_scope_cache)]
fn a_failed_startup_mint_then_a_good_refresh_registers_owners_and_clears_refusals() {
    failed_startup_then_refresh_body();
}

/// The gate reads the process-global `LOOM_REPO` / `GH_REPO`, whose test
/// writers hold the default key (nested, as `write_scope_test_support`
/// documents).
#[serial_test::serial]
fn failed_startup_then_refresh_body() {
    let env = Env::new(&[]);
    let _cache = ScratchCache::new(env.tmp.path());
    let fake = Listing::new(env.tmp.path());
    let (home, other) = (unique("home-"), unique("xo-"));
    let (home_repo, other_repo) = (format!("{home}/loom"), format!("{other}/app"));
    let workspace = env.repo("ws", &[("origin", &format!("https://github.com/{home_repo}.git"))]);
    let root = env.repo("b", &[("origin", &format!("https://github.com/{other_repo}.git"))]);
    std::fs::create_dir_all(root.join(".loom")).unwrap();
    let managed = vec![
        (workspace.clone(), home_repo.clone()),
        (root.clone(), other_repo.clone()),
    ];

    // Startup: the primary mint failed, so no pass ran.
    let mut retry = CrossOwnerRetry::after_startup(None);
    assert!(retry.pending());
    assert_eq!(crate::credential_preflight::gh_config_dir_for_root(&root), None);

    // Gated under the process credential, whose installation lists only the
    // home owner's repos: refused, and the refusal is cached.
    fake.set("page1", &page(1, &[(1, &home_repo, false)]));
    let gate = || crate::write_scope::gate_root_with(&root, &fake.gh, "cross-owner test");
    assert!(!gate(), "not in the home owner's installation");
    // The same question asked under the process credential is answered from
    // that cached refusal (the probe behind the cache would say WRITE).
    let process = probe::Cached {
        inner: Counting {
            answer: RefCell::new(Permission::Write),
            calls: Cell::new(0),
        },
        key_dir: None,
    };
    assert!(matches!(process.permission(&other_repo), Permission::Insufficient(_)));
    assert_eq!(process.inner.calls.get(), 0, "the gate's refusal is cached");

    // The refresh tick mints again: the pass is due and establishes the owner.
    assert!(retry.due(), "due on the first good tick after a failed startup");
    let minter = ScriptedMinter::new(vec![minted()]);
    let pass = establish_cross_owner_credentials(&workspace, &home, &managed, &minter);
    retry.record(&pass);
    assert_eq!(pass.established, vec![other.clone()]);
    assert!(pass.complete());
    assert!(!retry.pending(), "no further passes once complete");
    assert!(!retry.due());
    assert_eq!(minter.calls.get(), 1, "one mint, for the cross owner only");

    let owner_dir = github_app_gh_config_dir_for_owner(&workspace, &other);
    assert_eq!(
        crate::credential_preflight::gh_config_dir_for_root(&root),
        Some(owner_dir.clone())
    );
    assert_eq!(
        crate::credential_preflight::gh_config_dir_for_owner_slug(&other_repo),
        Some(owner_dir.clone())
    );
    assert!(owner_dir.join("hosts.yml").exists(), "the owner token is published");

    // The root is now gated under its owner's credential, which lists it.
    fake.set("page1", &page(2, &[(1, &home_repo, false), (2, &other_repo, false)]));
    assert!(gate(), "the cross-owner root may write without a restart");
    let calls = fake.calls();
    assert!(
        calls.iter().any(|c| c.contains("installation/repositories")
            && c.contains(&*owner_dir.to_string_lossy())),
        "re-probed under the owner's credential: {calls:?}"
    );

    // The refusal cached under the process credential was expired.
    assert_eq!(process.permission(&other_repo), Permission::Write, "re-probed");
    assert_eq!(process.inner.calls.get(), 1);
}

/// #18042: a restart re-binds each cross-owner root, which forgets the
/// listing read before it. When the refetch then meets one failing page,
/// dispatch keeps writing to every repo on the listing verified 100s ago.
#[test]
#[serial_test::serial(write_scope_cache)]
fn a_slow_page_after_a_restart_does_not_stop_dispatch_to_listed_repos() {
    slow_page_after_restart_body();
}

#[serial_test::serial]
fn slow_page_after_restart_body() {
    let env = Env::new(&[]);
    let _cache = ScratchCache::new(env.tmp.path());
    let fake = Listing::new(env.tmp.path());
    // What an App installation token is served by the per-repo leg.
    fake.set("repo", "{}");
    let (home, other) = (unique("home-"), unique("xo-"));
    let workspace = env.repo("ws", &[("origin", &format!("https://github.com/{home}/loom.git"))]);
    let repos = [1, 2, 3].map(|n| format!("{other}/app{n}"));
    let roots = repos.clone().map(|repo| {
        let name = repo.replace('/', "-");
        let root = env.repo(&name, &[("origin", &format!("https://github.com/{repo}.git"))]);
        std::fs::create_dir_all(root.join(".loom")).unwrap();
        root
    });
    let managed: Vec<_> = roots.iter().cloned().zip(repos.clone()).collect();
    for (n, repo) in repos.iter().enumerate() {
        fake.set(&format!("page{}", n + 1), &page(201, &[(n as u64 + 1, repo, true)]));
    }

    // Before the restart: the owner's listing is read whole.
    let owner_dir = github_app_gh_config_dir_for_owner(&workspace, &other);
    let before = probe::Cached {
        inner: probe::GhProbe::new(fake.gh.clone(), Some(owner_dir.clone())),
        key_dir: Some(owner_dir.clone()),
    };
    assert_eq!(before.permission(&repos[0]), Permission::Write);
    assert_eq!(fake.listing_calls(), 3);

    // 100s later the daemon restarts, and page 3 has turned slow.
    crate::forge_repo_facts::test_support::advance_clock(100);
    fake.set("mode", "failpage3");
    probe::clear_memory();
    let minter = ScriptedMinter::new(vec![minted()]);
    let pass = establish_cross_owner_credentials(&workspace, &home, &managed, &minter);
    assert_eq!(pass.established, vec![other.clone()]);

    for (root, repo) in roots.iter().zip(&repos) {
        assert!(
            crate::write_scope::gate_root_with(root, &fake.gh, "dispatch"),
            "{repo}: {:?}",
            fake.calls()
        );
    }
    let probe = probe::GhProbe::new(fake.gh.clone(), Some(owner_dir));
    for repo in &repos {
        assert_eq!(probe.permission(repo), Permission::Write, "{repo}");
    }
    assert_eq!(fake.listing_calls(), 6, "one failed reread, then backoff: {:?}", fake.calls());
}

#[test]
fn a_partial_first_listing_skips_per_repo_probes_for_the_installation() {
    let env = Env::new(&[]);
    let fake = Listing::new(env.tmp.path());
    for n in 1..=3 {
        fake.set(&format!("page{n}"), &page(201, &[(n, &format!("acme/r{n}"), true)]));
    }
    fake.set("mode", "failpage3");
    let probe = probe::GhProbe::new(fake.gh.clone(), Some(env.tmp.path().join("writer")));
    for n in 1..=3 {
        assert_eq!(
            probe.permission(&format!("acme/r{n}")),
            Permission::Unknown("installation snapshot unavailable".into())
        );
    }
    assert_eq!(fake.listing_calls(), 3);
    assert_eq!(fake.calls().len(), 3, "the installation read is the only probe");
}

/// A per-owner mint that keeps failing is retried on the next good tick and
/// then with doubling gaps capped at [`MAX_RETRY_TICKS`]; an owner already
/// registered is not re-minted.
#[test]
#[serial_test::serial]
fn a_failing_owner_is_retried_with_bounded_backoff_until_it_registers() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("ws");
    let (home, ok_owner, bad_owner) = (unique("home-"), unique("ok-"), unique("bad-"));
    let managed: Vec<(PathBuf, String)> = vec![
        (tmp.path().join("ok"), format!("{ok_owner}/one")),
        (tmp.path().join("bad"), format!("{bad_owner}/two")),
    ];
    // ok-owner mints first time; bad-owner fails until the sixth attempt.
    let minter = ScriptedMinter::new(vec![
        minted(),
        timed_out(),
        timed_out(),
        timed_out(),
        timed_out(),
        timed_out(),
        minted(),
    ]);
    let startup = establish_cross_owner_credentials(&workspace, &home, &managed, &minter);
    assert_eq!(startup.established, vec![ok_owner.clone()]);
    assert_eq!(startup.failed, vec![bad_owner.clone()]);
    let mut retry = CrossOwnerRetry::after_startup(Some(&startup));

    // Tick indices (1-based) at which a pass runs: next tick, then gaps of
    // 2, 4, 8, 12 ticks.
    let mut ran_at = Vec::new();
    for tick in 1..=40 {
        if !retry.due() {
            continue;
        }
        ran_at.push(tick);
        let pass = establish_cross_owner_credentials(&workspace, &home, &managed, &minter);
        retry.record(&pass);
        if pass.complete() {
            assert_eq!(pass.established.len(), 2);
            break;
        }
    }
    assert_eq!(ran_at, vec![1, 3, 7, 15, 27]);
    assert!(!retry.pending());
    // 1 (ok) + 1 (bad) at startup, then bad only: ok-owner is already
    // registered and never re-minted.
    assert_eq!(minter.calls.get(), 2 + ran_at.len());
    assert!(crate::credential_preflight::gh_config_dir_for_root(&managed[1].0).is_some());
}

/// A startup pass that completed owes nothing; one with nothing to plan (a
/// single-owner fleet) is complete; an App that turns out unconfigured is
/// not a failure to retry.
#[test]
#[serial_test::serial]
fn a_complete_or_empty_pass_owes_no_retry() {
    let done = CrossOwnerRetry::after_startup(Some(&CrossOwnerPass::default()));
    assert!(!done.pending());
    let tmp = tempfile::tempdir().unwrap();
    let home = unique("home-");
    let single = vec![(tmp.path().join("a"), format!("{home}/a"))];
    let minter = ScriptedMinter::new(vec![GithubAppOutcome::NotConfigured]);
    assert!(establish_cross_owner_credentials(tmp.path(), &home, &single, &minter).complete());
    assert_eq!(minter.calls.get(), 0, "nothing planned, nothing minted");
    let cross = vec![(tmp.path().join("b"), format!("{}/b", unique("xo-")))];
    let pass = establish_cross_owner_credentials(tmp.path(), &home, &cross, &minter);
    assert!(pass.complete() && pass.established.is_empty(), "{pass:?}");
}

/// Publishes a by-owner writer credential (token, config, sidecar) for `owner`
/// under `root`, as `publish_minted` leaves it.
fn publish_owner_dir(root: &Path, owner: &str) -> PathBuf {
    let dir = github_app_gh_config_dir_for_owner(root, owner);
    std::fs::create_dir_all(&dir).unwrap();
    for f in ["hosts.yml", "config.yml", "identity.json"] {
        std::fs::write(dir.join(f), "x").unwrap();
    }
    age_owner_dir(&dir, 3 * 60 * 60);
    dir
}

/// Backdates every writer file in `dir` by `secs` (the reaper spares a
/// directory published within its grace window).
fn age_owner_dir(dir: &Path, secs: u64) {
    let when = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
    for f in ["hosts.yml", "hosts.yml.tmp", "config.yml", "identity.json"] {
        if let Ok(file) = std::fs::File::options().write(true).open(dir.join(f)) {
            file.set_modified(when).unwrap();
        }
    }
}

/// #14450: the root checkout changed owner, so the old root owner's by-owner
/// directory (here without a sidecar, the case the #14445 expiry skip cannot
/// see) is removed in the primary root and in a workspace; a still-cross-owner
/// directory, a reader subdirectory and the live root credential are intact.
#[test]
#[serial_test::serial]
fn a_by_owner_dir_for_the_root_owner_is_removed_everywhere_and_cross_owners_are_kept() {
    let env = Env::new(&[]);
    let _cache = ScratchCache::new(env.tmp.path());
    let (home, other) = (unique("home-"), unique("xo-"));
    let (home_repo, other_repo) = (format!("{home}/loom"), format!("{other}/app"));
    let workspace = env.repo("ws", &[("origin", &format!("https://github.com/{home_repo}.git"))]);
    let root = env.repo("b", &[("origin", &format!("https://github.com/{other_repo}.git"))]);
    let managed = vec![
        (workspace.clone(), home_repo.clone()),
        (root.clone(), other_repo.clone()),
    ];

    // Stale: `home` is the root owner now. One copy lost its sidecar.
    let stale_primary = publish_owner_dir(&workspace, &home);
    std::fs::remove_file(stale_primary.join("identity.json")).unwrap();
    let stale_workspace = publish_owner_dir(&root, &home);
    // Live: the other owner's dir stays; a reader subdirectory under the root
    // owner's dir keeps that dir (but not its writer token).
    let live_other = publish_owner_dir(&workspace, &other);
    let reader = stale_primary.join("4486636");
    std::fs::create_dir_all(&reader).unwrap();
    std::fs::write(reader.join("hosts.yml"), "reader").unwrap();
    let live_root_cred = crate::credential_preflight::github_app_gh_config_dir(&workspace);
    std::fs::create_dir_all(&live_root_cred).unwrap();
    std::fs::write(live_root_cred.join("hosts.yml"), "live").unwrap();

    let minter = ScriptedMinter::new(vec![minted()]);
    let pass = establish_cross_owner_credentials(&workspace, &home, &managed, &minter);
    assert_eq!(pass.established, vec![other.clone()]);

    assert!(!stale_workspace.exists(), "workspace copy removed entirely");
    assert!(!stale_primary.join("hosts.yml").exists(), "writer token removed");
    assert!(!stale_primary.join("config.yml").exists());
    assert!(reader.join("hosts.yml").is_file(), "reader App credential untouched");
    assert!(live_other.join("hosts.yml").is_file(), "cross-owner dir intact");
    assert!(live_root_cred.join("hosts.yml").is_file(), "root credential intact");
}

/// An owner whose managed repos are all gone is reaped from the primary root;
/// an empty `managed` (a failed registry read) reaps nothing, and a missing
/// by-owner directory is a no-op.
#[test]
#[serial_test::serial]
fn an_unmanaged_owner_dir_is_reaped_but_an_empty_managed_list_reaps_nothing() {
    let env = Env::new(&[]);
    let _cache = ScratchCache::new(env.tmp.path());
    let (home, gone) = (unique("home-"), unique("gone-"));
    let home_repo = format!("{home}/loom");
    let workspace = env.repo("ws", &[("origin", &format!("https://github.com/{home_repo}.git"))]);
    let minter = ScriptedMinter::new(vec![minted()]);

    let gone_dir = publish_owner_dir(&workspace, &gone);
    establish_cross_owner_credentials(&workspace, &home, &[], &minter);
    assert!(gone_dir.join("hosts.yml").is_file(), "empty managed list: nothing reaped");

    let managed = vec![(workspace.clone(), home_repo)];
    establish_cross_owner_credentials(&workspace, &home, &managed, &minter);
    assert!(!gone_dir.exists(), "no managed repo left under that owner");

    // Missing by-owner directory: no-op, no panic.
    let bare = env.tmp.path().join("bare");
    establish_cross_owner_credentials(&bare, &home, &managed, &minter);
    assert_eq!(minter.calls.get(), 0, "no cross owner, no mint");
}

/// #14548: reaping an owner's by-owner directory also evicts the registrations
/// naming it, so no `gh_config_dir_for_owner_slug` caller is pointed at a
/// directory with no `hosts.yml`; an owner registered against another
/// directory is untouched, and an owner that comes back is re-minted rather
/// than short-circuited on the stale registration.
#[test]
#[serial_test::serial]
fn reaping_an_owner_dir_evicts_its_registry_entries_so_the_owner_re_mints() {
    crate::credential_preflight::clear_owner_root_registry();
    let env = Env::new(&[]);
    let _cache = ScratchCache::new(env.tmp.path());
    let (home, gone, kept) = (unique("home-"), unique("gone-"), unique("kept-"));
    let (home_repo, gone_repo) = (format!("{home}/loom"), format!("{gone}/app"));
    let workspace = env.repo("ws", &[("origin", &format!("https://github.com/{home_repo}.git"))]);
    let minter = ScriptedMinter::new(vec![minted()]);

    let gone_dir = publish_owner_dir(&workspace, &gone);
    register_owner_gh_config_dir(&gone, &gone_dir);
    register_owner_refresh_source(&gone_repo, &gone_dir);
    // Registered against a directory the reap does not remove.
    let elsewhere = env.tmp.path().join("elsewhere");
    register_owner_gh_config_dir(&kept, &elsewhere);

    let managed = vec![(workspace.clone(), home_repo.clone())];
    establish_cross_owner_credentials(&workspace, &home, &managed, &minter);

    assert!(!gone_dir.exists(), "stale owner dir reaped");
    assert_eq!(gh_config_dir_for_owner_slug(&gone_repo), None, "slug registration evicted");
    assert!(
        !crate::credential_preflight::owner_refresh_sources()
            .iter()
            .any(|(_, d)| d == &gone_dir),
        "refresh source evicted"
    );
    assert_eq!(
        gh_config_dir_for_owner_slug(&format!("{kept}/x")),
        Some(elsewhere),
        "a registration naming another directory is kept"
    );
    assert_eq!(minter.calls.get(), 0);

    // The owner returns: it is minted again instead of reusing the registration.
    let back = vec![
        (workspace.clone(), home_repo),
        (workspace.clone(), gone_repo.clone()),
    ];
    let pass = establish_cross_owner_credentials(&workspace, &home, &back, &minter);
    assert_eq!(pass.established, vec![gone.clone()]);
    assert_eq!(minter.calls.get(), 1, "re-minted after eviction");
    assert!(gone_dir.join("hosts.yml").is_file());
    crate::credential_preflight::clear_owner_root_registry();
}

/// A failed registry read leaves `managed` as only the root fallback: the
/// no-plan arm must reap nothing, while the root-owner directory (independent
/// of `managed`) is still reaped (#14450).
#[test]
#[serial_test::serial]
fn a_failed_registry_read_reaps_no_unmanaged_owner_but_still_reaps_the_root_owner() {
    let env = Env::new(&[]);
    let _cache = ScratchCache::new(env.tmp.path());
    let (home, gone) = (unique("home-"), unique("gone-"));
    let home_repo = format!("{home}/loom");
    let workspace = env.repo("ws", &[("origin", &format!("https://github.com/{home_repo}.git"))]);
    let minter = ScriptedMinter::new(vec![minted()]);

    let gone_dir = publish_owner_dir(&workspace, &gone);
    let root_dir = publish_owner_dir(&workspace, &home);
    let managed = vec![(workspace.clone(), home_repo)];
    establish_cross_owner_credentials_with(&workspace, &home, &managed, false, &minter);
    assert!(
        gone_dir.join("hosts.yml").is_file(),
        "unreadable registry: unmanaged owner kept"
    );
    assert!(!root_dir.exists(), "root-owner dir reaped regardless");

    establish_cross_owner_credentials_with(&workspace, &home, &managed, true, &minter);
    assert!(!gone_dir.exists(), "readable registry: unmanaged owner reaped");
}

/// #14450 review: a root-owner by-owner directory published moments ago (the
/// fleet store's memoized writer, a forced refresh), with or without its
/// sidecar, is not reaped; once it ages past the grace window the next pass
/// removes it.
#[test]
#[serial_test::serial]
fn a_just_published_root_owner_dir_survives_until_it_ages_out() {
    let env = Env::new(&[]);
    let _cache = ScratchCache::new(env.tmp.path());
    let home = unique("home-");
    let home_repo = format!("{home}/loom");
    let workspace = env.repo("ws", &[("origin", &format!("https://github.com/{home_repo}.git"))]);
    let managed = vec![(workspace.clone(), home_repo)];
    let minter = ScriptedMinter::new(vec![minted()]);

    let dir = publish_owner_dir(&workspace, &home);
    std::fs::remove_file(dir.join("identity.json")).unwrap(); // sidecar write failed
    age_owner_dir(&dir, 60); // one minute old
    establish_cross_owner_credentials(&workspace, &home, &managed, &minter);
    assert!(dir.join("hosts.yml").is_file(), "fresh publication kept");

    age_owner_dir(&dir, 3 * 60 * 60);
    establish_cross_owner_credentials(&workspace, &home, &managed, &minter);
    assert!(!dir.exists(), "aged out: reaped on the next pass");
}

/// #15159: GitHub owner names are case-insensitive. A managed root whose origin
/// spells the root owner in another case is not a cross-owner: the plan and the
/// reaper agree, so its by-owner directory is reaped and nothing is minted for
/// it (before, the pass planned and re-minted what it had just reaped).
#[test]
#[serial_test::serial]
fn a_case_divergent_root_owner_dir_is_reaped_without_a_mint() {
    let env = Env::new(&[]);
    let _cache = ScratchCache::new(env.tmp.path());
    let home = format!("Home-{}", &unique("")[..8]);
    let lower = home.to_ascii_lowercase();
    assert_ne!(home, lower);
    let (home_repo, lower_repo) = (format!("{home}/loom"), format!("{lower}/app"));
    let workspace = env.repo("ws", &[("origin", &format!("https://github.com/{home_repo}.git"))]);
    let root = env.repo("b", &[("origin", &format!("https://github.com/{lower_repo}.git"))]);
    let managed = vec![(workspace.clone(), home_repo), (root, lower_repo)];

    let dir = publish_owner_dir(&workspace, &lower); // older than REAP_GRACE
    let minter = ScriptedMinter::new(vec![minted()]);
    let pass = establish_cross_owner_credentials(&workspace, &home, &managed, &minter);

    assert_eq!(minter.calls.get(), 0, "no mint for the root owner: {pass:?}");
    assert!(pass.established.is_empty(), "{pass:?}");
    assert!(!dir.exists(), "the root owner's dir is reaped");
}
