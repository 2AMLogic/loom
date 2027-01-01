use super::probe::{classify_repo_permissions, Permission, PermissionProbe};
use super::target::{gh_target, parse_remote_config, parse_remote_url};
use super::*;
use crate::test_git_helpers::run as git;
use std::cell::Cell;

// ---- gh's base-repo resolution --------------------------------------------

#[test]
fn remote_urls_parse_in_every_common_shape() {
    for (url, host, nwo) in [
        ("git@github.com:acme/widgets.git", "github.com", "acme/widgets"),
        ("git@github.com-work:acme/widgets", "github.com-work", "acme/widgets"),
        ("https://github.com/acme/widgets.git", "github.com", "acme/widgets"),
        ("https://x-access-token@github.com/acme/widgets/", "github.com", "acme/widgets"),
        ("ssh://git@github.com:22/acme/widgets.git", "github.com", "acme/widgets"),
        ("https://GHE.example.com/acme/widgets", "ghe.example.com", "acme/widgets"),
    ] {
        assert_eq!(parse_remote_url(url), Some((host.to_string(), nwo.to_string())), "{url}");
    }
    for bad in [
        "/srv/git/widgets.git",
        "file:///srv/widgets",
        "https://github.com/acme",
        "",
    ] {
        assert_eq!(parse_remote_url(bad), None, "{bad}");
    }
}

fn remotes(config: &str) -> Vec<super::target::Remote> {
    parse_remote_config(config)
}

const FORK: &str = "remote.origin.url https://github.com/me/widgets.git\n\
     remote.origin.fetch +refs/heads/*:refs/remotes/origin/*\n\
     remote.upstream.url https://github.com/acme/widgets.git\n";

#[test]
fn an_upstream_remote_outranks_origin_as_gh_does() {
    let t = gh_target(&remotes(FORK), None).unwrap();
    assert_eq!(t.nwo, "acme/widgets");
    assert_eq!(t.via, "remote `upstream`");
}

#[test]
fn github_outranks_origin_and_other_names_do_not() {
    let r = remotes(
        "remote.fork.url git@github.com:me/w.git\nremote.origin.url git@github.com:acme/w.git\n",
    );
    assert_eq!(gh_target(&r, None).unwrap().nwo, "acme/w", "`fork` ranks below origin");
    let r = remotes(
        "remote.origin.url git@github.com:acme/w.git\nremote.github.url git@github.com:x/w.git\n",
    );
    assert_eq!(gh_target(&r, None).unwrap().nwo, "x/w");
}

#[test]
fn a_set_default_pin_and_gh_repo_override_the_ranking() {
    let pinned = format!("{FORK}remote.origin.gh-resolved base\n");
    assert_eq!(gh_target(&remotes(&pinned), None).unwrap().nwo, "me/widgets");
    let named = format!("{FORK}remote.upstream.gh-resolved me/widgets\n");
    assert_eq!(gh_target(&remotes(&named), None).unwrap().nwo, "me/widgets");
    let t = gh_target(&remotes(FORK), Some("github.com/other/thing")).unwrap();
    assert_eq!(t.nwo, "other/thing");
}

#[test]
fn remotes_on_another_host_are_not_candidates() {
    let r = remotes(
        "remote.origin.url git@github.com:acme/w.git\n\
         remote.upstream.url https://gitlab.com/else/w.git\n",
    );
    assert_eq!(gh_target(&r, None).unwrap().nwo, "acme/w");
    assert_eq!(gh_target(&[], None), None);
}

// ---- the decision ----------------------------------------------------------

pub(super) struct FakeProbe {
    answer: Permission,
    pub(super) calls: Cell<u32>,
}

impl FakeProbe {
    pub(super) fn new(answer: Permission) -> Self {
        Self {
            answer,
            calls: Cell::new(0),
        }
    }
}

impl PermissionProbe for FakeProbe {
    fn permission(&self, _repo: &str) -> Permission {
        self.calls.set(self.calls.get() + 1);
        self.answer.clone()
    }

    fn cache_scope(&self) -> probe::CacheScope {
        probe::CacheScope::GitHub
    }
}

fn target(nwo: &str) -> Option<GhTarget> {
    Some(GhTarget {
        nwo: nwo.into(),
        via: "remote `upstream`".into(),
    })
}

fn run(
    t: Option<GhTarget>,
    explicit: bool,
    origin: Option<&str>,
    managed: &[&str],
    probe: &FakeProbe,
) -> Verdict {
    let m = |r: &str| managed.iter().any(|x| x.eq_ignore_ascii_case(r));
    decide(
        &Inputs {
            target: t,
            explicit,
            attended_explicit: false,
            origin,
            managed: &m,
        },
        probe,
    )
}

#[test]
fn a_managed_writable_origin_is_allowed_case_insensitively() {
    let p = FakeProbe::new(Permission::Write);
    assert_eq!(
        run(target("Acme/Widgets"), false, Some("acme/widgets"), &["acme/widgets"], &p),
        Verdict::Allow("Acme/Widgets".into())
    );
}

#[test]
fn an_upstream_target_is_refused_before_any_probe() {
    let p = FakeProbe::new(Permission::Write);
    let v = run(target("acme/widgets"), false, Some("me/widgets"), &["acme/widgets"], &p);
    let Verdict::Deny(why) = v else {
        panic!("upstream must be refused")
    };
    assert!(why.contains("not its origin me/widgets"), "{why}");
    assert!(why.contains("gh repo set-default me/widgets"), "{why}");
    assert_eq!(p.calls.get(), 0, "no forge call for a mis-targeted checkout");
}

#[test]
fn an_unmanaged_repo_is_refused_even_with_write_access() {
    let p = FakeProbe::new(Permission::Write);
    let v = run(target("other/repo"), true, Some("acme/widgets"), &["acme/widgets"], &p);
    assert!(
        matches!(&v, Verdict::Deny(w) if w.contains("not a repository this installation manages"))
    );
    assert_eq!(p.calls.get(), 0);
}

#[test]
fn an_attended_explicit_repo_is_allowed_when_writable_even_if_unmanaged() {
    let m = |_: &str| false;
    let writable = FakeProbe::new(Permission::Write);
    let v = decide(
        &Inputs {
            target: target("2AMLogic/sg13g2-opamp"),
            explicit: true,
            attended_explicit: true,
            origin: Some("2AMLogic/2am"),
            managed: &m,
        },
        &writable,
    );
    assert_eq!(v, Verdict::Allow("2AMLogic/sg13g2-opamp".into()));
    assert_eq!(writable.calls.get(), 1);

    // Public repo without WRITE permission still fails closed under rule 3.
    let read_only = FakeProbe::new(Permission::Insufficient("repository role `pull`".into()));
    let denied = decide(
        &Inputs {
            target: target("someone/public-repo"),
            explicit: true,
            attended_explicit: true,
            origin: Some("2AMLogic/2am"),
            managed: &m,
        },
        &read_only,
    );
    assert!(
        matches!(denied, Verdict::Deny(ref w) if w.contains("cannot write")),
        "{denied:?}"
    );

    // Without an explicit `--repo`, attended_explicit does NOT waive origin or managed rules.
    let implicit = decide(
        &Inputs {
            target: target("2AMLogic/sg13g2-opamp"),
            explicit: false,
            attended_explicit: true,
            origin: Some("2AMLogic/2am"),
            managed: &m,
        },
        &writable,
    );
    assert!(
        matches!(implicit, Verdict::Deny(ref w) if w.contains("not its origin")),
        "{implicit:?}"
    );
    let implicit_same_origin_unmanaged = decide(
        &Inputs {
            target: target("2AMLogic/2am"),
            explicit: false,
            attended_explicit: true,
            origin: Some("2AMLogic/2am"),
            managed: &m,
        },
        &writable,
    );
    assert!(
        matches!(implicit_same_origin_unmanaged, Verdict::Deny(ref w) if w.contains("not a repository this installation manages")),
        "{implicit_same_origin_unmanaged:?}"
    );
}

#[test]
fn read_access_and_an_unverifiable_probe_both_fail_closed() {
    let read = FakeProbe::new(Permission::Insufficient("repository role `pull`".into()));
    let v = run(target("acme/widgets"), false, Some("acme/widgets"), &["acme/widgets"], &read);
    assert!(matches!(&v, Verdict::Deny(w) if w.contains("cannot write") && w.contains("pull")));
    let down = FakeProbe::new(Permission::Unknown("HTTP 502".into()));
    let v = run(target("acme/widgets"), false, Some("acme/widgets"), &["acme/widgets"], &down);
    assert!(matches!(&v, Verdict::Deny(w) if w.contains("could not verify")));
}

#[test]
fn no_target_or_no_origin_is_refused() {
    let p = FakeProbe::new(Permission::Write);
    assert!(!run(None, false, None, &[], &p).is_allowed());
    assert!(!run(target("acme/widgets"), false, None, &["acme/widgets"], &p).is_allowed());
}

#[test]
fn repo_permissions_classify_user_roles() {
    assert_eq!(classify_repo_permissions(r#"{"push":true}"#), Some(Permission::Write));
    assert_eq!(
        classify_repo_permissions(r#"{"maintain":true,"push":false}"#),
        Some(Permission::Write)
    );
    assert_eq!(
        classify_repo_permissions(r#"{"admin":false,"push":false,"triage":true,"pull":true}"#),
        Some(Permission::Insufficient("repository role `triage`".into()))
    );
    // An App installation token's all-false shape is not a verdict on its own.
    assert_eq!(
        classify_repo_permissions(r#"{"admin":false,"maintain":false,"pull":false,"push":false}"#),
        Some(Permission::Insufficient("repository role `none`".into()))
    );
    assert_eq!(classify_repo_permissions("not json"), None);
}

// ---- a real checkout -------------------------------------------------------

#[test]
fn a_fork_checkout_with_an_upstream_remote_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"]);
    git(
        dir.path(),
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/me/widgets.git",
        ],
    );
    git(
        dir.path(),
        &[
            "remote",
            "add",
            "upstream",
            "https://github.com/acme/widgets.git",
        ],
    );
    std::fs::create_dir(dir.path().join(".loom")).unwrap();
    let v = root_writable(dir.path());
    let Verdict::Deny(why) = v else {
        panic!("a write resolved through `upstream` must be refused, got {v:?}")
    };
    assert!(
        why.contains("acme/widgets") && why.contains("not its origin me/widgets"),
        "{why}"
    );
}

#[test]
fn an_unqualified_read_names_the_repository_gh_resolves_from_the_checkout() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"]);
    git(
        dir.path(),
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/me/widgets.git",
        ],
    );
    git(
        dir.path(),
        &[
            "remote",
            "add",
            "upstream",
            "https://github.com/acme/widgets.git",
        ],
    );
    // `upstream` outranks `origin`, as it does for gh itself.
    assert_eq!(read_target_in(dir.path(), None).as_deref(), Some("acme/widgets"));
    // The repository gh is handed wins over every remote.
    assert_eq!(
        read_target_in(dir.path(), Some("github.com/other/place")).as_deref(),
        Some("other/place")
    );
    // A directory that is not a checkout has no target.
    let bare = tempfile::tempdir().unwrap();
    assert_eq!(read_target_in(bare.path(), None), None);
}

#[test]
#[serial_test::serial(write_scope_cache)]
fn the_cache_answers_repeat_questions_without_a_second_probe() {
    let dir = tempfile::tempdir().unwrap();
    std::env::remove_var("LOOM_WRITE_SCOPE_TTL_SECS");
    // SAFETY-free: the variable is read only by this module's cache.
    std::env::set_var("LOOM_WRITE_SCOPE_CACHE_DIR", dir.path().join("c"));
    probe::clear_memory();
    let cached = probe::Cached {
        inner: FakeProbe::new(Permission::Write),
        key_dir: Some(dir.path().join("cred-a")),
    };
    assert_eq!(cached.permission("acme/cache-test"), Permission::Write);
    assert_eq!(cached.permission("acme/cache-test"), Permission::Write);
    assert_eq!(cached.inner.calls.get(), 1, "memory hit");
    probe::clear_memory();
    assert_eq!(cached.permission("acme/cache-test"), Permission::Write);
    assert_eq!(cached.inner.calls.get(), 1, "disk hit");
    let other = probe::Cached {
        inner: FakeProbe::new(Permission::Insufficient("x".into())),
        key_dir: Some(dir.path().join("cred-b")),
    };
    assert!(matches!(other.permission("acme/cache-test"), Permission::Insufficient(_)));
    assert_eq!(other.inner.calls.get(), 1, "a different credential probes again");
    std::env::remove_var("LOOM_WRITE_SCOPE_CACHE_DIR");
}

/// #13152: a snapshot miss is cached for a minute only, so a repo added to
/// the installation later is re-probed soon.
#[test]
#[serial_test::serial(write_scope_cache)]
fn a_not_in_installation_answer_is_cached_for_a_minute_only() {
    let dir = tempfile::tempdir().unwrap();
    std::env::remove_var("LOOM_WRITE_SCOPE_TTL_SECS");
    std::env::set_var("LOOM_WRITE_SCOPE_CACHE_DIR", dir.path().join("c"));
    probe::clear_memory();
    let kd = dir.path().join("cred-m");
    let cached = probe::Cached {
        inner: FakeProbe::new(Permission::Insufficient(probe::NOT_IN_INSTALLATION.into())),
        key_dir: Some(kd.clone()),
    };
    let key = probe::cache_key(Some(&kd), &cached.cache_scope(), "acme/new").unwrap();
    assert!(matches!(cached.permission("acme/new"), Permission::Insufficient(_)));
    assert!(matches!(cached.permission("acme/new"), Permission::Insufficient(_)));
    assert_eq!(cached.inner.calls.get(), 1, "a fresh miss is reused");
    // Two minutes on (memory dropped, disk entry aged): re-probed.
    probe::clear_memory();
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 120;
    let body = serde_json::json!({
        "write": false, "detail": probe::NOT_IN_INSTALLATION, "at": at
    });
    std::fs::write(probe::cache_dir().join(format!("{key}.json")), body.to_string()).unwrap();
    let _ = cached.permission("acme/new");
    assert_eq!(cached.inner.calls.get(), 2, "a miss older than a minute is re-probed");
    std::env::remove_var("LOOM_WRITE_SCOPE_CACHE_DIR");
}

/// #13306: a writer token minted before a repo joined the installation lists
/// the installation without it. The probe re-mints once and re-reads, so the
/// repo is answered WRITE; a repo that stays absent after the re-mint is
/// still refused, and a failed re-mint stays fail-closed.
#[test]
fn a_repo_absent_from_a_stale_writer_listing_is_admitted_after_a_remint() {
    use crate::forge_repo_facts::installation::tests::{page, Listing};
    use crate::forge_repo_facts::test_support::Env;
    let env = Env::new(&[]);
    let fake = Listing::new(env.tmp.path());
    fake.set("page1", &page(1, &[(1, "remintco/old", false)]));
    let probe = probe::GhProbe::new(fake.gh.clone(), Some(env.tmp.path().join("cfg-writer")));
    let dir = fake.dir.clone();
    let minted = std::rc::Rc::new(Cell::new(0));
    let seen = minted.clone();
    probe::TEST_REMINT.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |_repo: &str| {
            seen.set(seen.get() + 1);
            std::fs::write(
                dir.join("page1"),
                page(2, &[(1, "remintco/old", false), (2, "remintco/new", true)]),
            )
            .unwrap();
            Some(std::path::PathBuf::new())
        }));
    });
    assert_eq!(probe.permission("remintco/new"), Permission::Write);
    assert_eq!(minted.get(), 1, "one forced mint");
    assert_eq!(fake.listing_calls(), 2, "{:?}", fake.calls());
    // A repo the fresh token also lacks stays refused; the owner's debounce
    // window keeps this from minting again.
    assert!(matches!(probe.permission("remintco/gone"), Permission::Insufficient(_)));
    assert_eq!(minted.get(), 1, "debounced per owner");
    probe::TEST_REMINT.with(|slot| *slot.borrow_mut() = None);
}

/// The library-test fixture is admitted by the real decision, and only
/// because its credential reports WRITE: the same registered checkout with a
/// `pull` answer is refused. Neither answer is cached across the two, since
/// each fixture has its own repository.
#[test]
#[serial_test::serial]
fn a_registered_fixture_is_admitted_only_with_write() {
    use crate::write_scope_test_support::WritableRoot;
    let dir = tempfile::tempdir().unwrap();
    let ws = WritableRoot::register(&dir.path().join("writable"));
    assert_eq!(
        root_writable_with(&dir.path().join("writable"), &ws.gh),
        Verdict::Allow(ws.repo.clone())
    );
    let ro = WritableRoot::read_only(&dir.path().join("read-only"), None);
    let v = root_writable_with(&dir.path().join("read-only"), &ro.gh);
    assert!(
        matches!(&v, Verdict::Deny(w) if w.contains("cannot write") && w.contains("pull")),
        "{v:?}"
    );
}

// ---- the per-owner writer route (#13929) -----------------------------------

use crate::credential_preflight::GithubAppOutcome;

/// A workspace whose config gives `covered` per-owner `writers[]` Apps, plus
/// a managed checkout of a repo owned by `checkout_owner` and a fake `gh`
/// that answers WRITE only when the probe carries an established
/// `GH_CONFIG_DIR` — the ambient credential it starts with must read as
/// `pull`, so a pass proves the probe really switched to the minted
/// credential. Returns `(checkout, gh, repo, gh_bin_dir)`; the caller mints
/// with its own stub and holds the bin dir for the test's duration.
fn writer_route_fixture(
    dir: &Path,
    checkout_owner: &str,
    covered: &[&str],
) -> (PathBuf, PathBuf, String, tempfile::TempDir) {
    use crate::test_git_helpers::run as git;
    let ws = dir.join("ws");
    std::fs::create_dir_all(ws.join(".loom")).unwrap();
    let writers: Vec<_> = covered
        .iter()
        .map(|owner| {
            serde_json::json!({"appId": "99", "privateKeyPath": "/tmp/key.pem", "owners": [owner]})
        })
        .collect();
    let config = serde_json::json!({"forge": {"identities": {"writers": writers}}});
    std::fs::write(ws.join(".loom/config.json"), config.to_string()).unwrap();

    let id = uuid::Uuid::new_v4().simple().to_string();
    let repo = format!("{checkout_owner}/w{}", &id[..12]);
    let checkout = dir.join("checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    git(&checkout, &["init", "-q"]);
    git(
        &checkout,
        &[
            "remote",
            "add",
            "origin",
            &format!("https://github.com/{repo}.git"),
        ],
    );
    std::fs::create_dir_all(checkout.join(".loom")).unwrap();

    // WRITE (push) only under the published per-owner credential; any other
    // `GH_CONFIG_DIR` (including the ambient host one a test process can
    // inherit) and an unset one answer `pull`, so an un-established probe
    // must refuse.
    let bin = tempfile::tempdir().unwrap();
    let gh = bin.path().join("gh");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = api ] && [ \"$2\" = 'repos/{repo}' ]; then\n\
         case \"${{GH_CONFIG_DIR:-}}\" in\n\
         *gh-config-by-owner/{checkout_owner}) echo '{{\"push\":true}}';;\n\
         *) echo '{{\"pull\":true}}';;\n\
         esac\n\
         exit 0\n\
         fi\n\
         if [ \"$1\" = api ] && [ \"$2\" = installation/repositories ]; then\n\
         echo 'fake gh: not an App installation token' >&2\n\
         exit 1\n\
         fi\n\
         echo \"fake gh: unexpected call: $*\" >&2\n\
         exit 1\n"
    );
    std::fs::write(&gh, &script).unwrap();
    #[allow(clippy::permissions_set_readonly_false)]
    {
        std::fs::set_permissions(&gh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    // The gh script must outlive the returned PathBuf; the tempdir is
    // released when the caller's `bin` binding drops at test end.
    (checkout, gh, repo, bin)
}

fn mint_ok(
    calls: &Cell<u32>,
) -> impl Fn(&crate::forge_identity::Identity, &str) -> GithubAppOutcome + '_ {
    move |_identity, _repo| {
        calls.set(calls.get() + 1);
        GithubAppOutcome::Minted {
            token: "ghs_test_token".into(),
            installation_id: "1".into(),
            app_id: "99".into(),
            expires_at: "2030-01-01T00:00:00Z".into(),
        }
    }
}

/// An owner a `forge.identities.writers[]` entry covers, whose writer can
/// mint, is probed under that writer: the mint ran, the credential was
/// published and registered, and the decision is Allow — today it is a false
/// `pull` refusal, because a CLI process has nothing registered (#13929).
#[test]
#[serial_test::serial]
fn may_write_probes_under_a_per_owner_writer_that_can_mint() {
    crate::credential_preflight::clear_owner_root_registry();
    let dir = tempfile::tempdir().unwrap();
    let (checkout, gh, repo, _bin) =
        writer_route_fixture(dir.path(), "loom-fixture", &["loom-fixture"]);
    let ws = dir.path().join("ws");
    let mints = Cell::new(0);
    let v = may_write_decision_cli(&checkout, Some(&repo), &gh, &ws, &mint_ok(&mints));
    assert_eq!(mints.get(), 1, "one mint for the covered owner");
    assert_eq!(v, Verdict::Allow(repo.clone()), "{v:?}");
    assert_eq!(
        crate::credential_preflight::gh_config_dir_for_owner_slug(&repo),
        Some(ws.join(".loom/gh-config-by-owner/loom-fixture")),
        "the minted credential is registered for the owner"
    );
    crate::credential_preflight::clear_owner_root_registry();
}

/// An owner no `writers[]` entry covers is never minted for: no mint runs,
/// and the decision is today's ambient answer — here a `pull` refusal
/// (fail closed, unchanged) (#13929).
#[test]
#[serial_test::serial]
fn may_write_without_a_covering_writer_entry_stays_the_ambient_refusal() {
    crate::credential_preflight::clear_owner_root_registry();
    let dir = tempfile::tempdir().unwrap();
    // The fixture's owner is `loom-fixture`; the config covers only `acme`.
    let (checkout, gh, repo, _bin) = writer_route_fixture(dir.path(), "loom-fixture", &["acme"]);
    let ws = dir.path().join("ws");
    let mints = Cell::new(0);
    let v = may_write_decision_cli(&checkout, Some(&repo), &gh, &ws, &mint_ok(&mints));
    assert_eq!(mints.get(), 0, "no mint for an uncovered owner");
    assert!(matches!(&v, Verdict::Deny(w) if w.contains("pull")), "{v:?}");
    crate::credential_preflight::clear_owner_root_registry();
}

/// A covered owner whose mint fails keeps the fail-closed refusal (exit 1
/// upstream), and the refusal names the mint failure instead of leaving the
/// ambient credential's answer as the whole story (#13929).
#[test]
#[serial_test::serial]
fn a_failed_mint_on_the_writer_covered_path_names_it_in_the_refusal() {
    crate::credential_preflight::clear_owner_root_registry();
    let dir = tempfile::tempdir().unwrap();
    let (checkout, gh, repo, _bin) =
        writer_route_fixture(dir.path(), "loom-fixture", &["loom-fixture"]);
    let ws = dir.path().join("ws");
    let mint = |_identity: &crate::forge_identity::Identity, _repo: &str| {
        GithubAppOutcome::Error("private key unreadable".into())
    };
    let v = may_write_decision_cli(&checkout, Some(&repo), &gh, &ws, &mint);
    match &v {
        Verdict::Deny(w) => {
            assert!(w.contains("could not mint"), "{v:?}");
            assert!(w.contains("private key unreadable"), "{v:?}");
            assert!(w.contains("loom-fixture"), "{v:?}");
        }
        other => panic!("expected a Deny, got {other:?}"),
    }
    crate::credential_preflight::clear_owner_root_registry();
}

/// Write a disk-cache entry as if the probe had recorded it `age` ago. It is
/// the on-disk format `probe::Cached` reads; the probe itself has no seeding
/// hook.
pub(super) fn seed_disk(key_dir: Option<&Path>, repo: &str, write: bool, age: std::time::Duration) {
    seed_disk_for(key_dir, &probe::CacheScope::GitHub, repo, write, age);
}

/// [`seed_disk`] under an explicit cache scope.
pub(super) fn seed_disk_for(
    key_dir: Option<&Path>,
    scope: &probe::CacheScope,
    repo: &str,
    write: bool,
    age: std::time::Duration,
) {
    let dir = probe::cache_dir();
    assert!(crate::forge_etag_store::private_dir(&dir, true));
    let key = probe::cache_key(key_dir, scope, repo).expect("a keyed scope");
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .saturating_sub(age.as_secs());
    let body = serde_json::json!({"write": write, "detail": "seeded", "at": at}).to_string();
    let path = dir.join(format!("{key}.json"));
    crate::fs_util::write_atomic(
        &path,
        body.as_bytes(),
        crate::fs_util::AtomicOpts {
            private: true,
            sync_dir: false,
        },
    )
    .unwrap();
}

#[test]
#[serial_test::serial(write_scope_cache)]
fn an_unanswerable_reprobe_keeps_a_recent_write_but_not_an_old_one() {
    let dir = tempfile::tempdir().unwrap();
    std::env::remove_var("LOOM_WRITE_SCOPE_TTL_SECS");
    std::env::set_var("LOOM_WRITE_SCOPE_CACHE_DIR", dir.path().join("g"));
    probe::clear_memory();
    let hour = std::time::Duration::from_secs(3600);
    let down = || probe::Cached {
        inner: FakeProbe::new(Permission::Unknown("HTTP 502".into())),
        key_dir: Some(dir.path().join("cred-g")),
    };
    // Verified two hours ago: past the TTL, inside the 24 h grace.
    seed_disk(Some(&dir.path().join("cred-g")), "acme/grace", true, 2 * hour);
    let p = down();
    assert_eq!(p.permission("acme/grace"), Permission::Write);
    assert_eq!(p.inner.calls.get(), 1, "it did re-probe");
    // Verified 25 hours ago: the outage now refuses.
    probe::clear_memory();
    seed_disk(Some(&dir.path().join("cred-g")), "acme/old", true, 25 * hour);
    assert!(matches!(down().permission("acme/old"), Permission::Unknown(_)));
    // A definitive "no" is never overridden by an earlier yes.
    probe::clear_memory();
    seed_disk(Some(&dir.path().join("cred-g")), "acme/revoked", false, 2 * hour);
    assert!(matches!(down().permission("acme/revoked"), Permission::Unknown(_)));
    std::env::remove_var("LOOM_WRITE_SCOPE_CACHE_DIR");
}

#[test]
#[serial_test::serial(write_scope_cache)]
fn the_attended_waiver_needs_a_live_write_not_a_cached_or_graced_one() {
    let dir = tempfile::tempdir().unwrap();
    std::env::remove_var("LOOM_WRITE_SCOPE_TTL_SECS");
    std::env::set_var("LOOM_WRITE_SCOPE_CACHE_DIR", dir.path().join("g"));
    probe::clear_memory();
    let key_dir = Some(dir.path().join("cred-g"));
    let hour = std::time::Duration::from_secs(3600);
    let m = |_: &str| false;
    let decide_with = |cached: &probe::Cached<FakeProbe>, attended: bool| {
        decide(
            &Inputs {
                target: target("acme/unmanaged"),
                explicit: true,
                attended_explicit: attended,
                origin: Some("2AMLogic/2am"),
                managed: &m,
            },
            cached,
        )
    };
    // A warm WRITE (two hours old) with a currently inconclusive probe: the
    // normal path keeps the grace, the waiver path refuses.
    seed_disk(key_dir.as_deref(), "acme/unmanaged", true, 2 * hour);
    let down = probe::Cached {
        inner: FakeProbe::new(Permission::Unknown("HTTP 502".into())),
        key_dir: key_dir.clone(),
    };
    assert!(matches!(decide_with(&down, true), Verdict::Deny(_)));
    // A fresh cached WRITE is not trusted either: the live probe answers.
    probe::clear_memory();
    seed_disk(key_dir.as_deref(), "acme/unmanaged", true, std::time::Duration::ZERO);
    let revoked = probe::Cached {
        inner: FakeProbe::new(Permission::Insufficient("repository role `pull`".into())),
        key_dir: key_dir.clone(),
    };
    assert!(matches!(decide_with(&revoked, true), Verdict::Deny(_)));
    assert_eq!(revoked.inner.calls.get(), 1, "the live probe ran");
    // A live WRITE passes.
    probe::clear_memory();
    let ok = probe::Cached {
        inner: FakeProbe::new(Permission::Write),
        key_dir,
    };
    assert_eq!(decide_with(&ok, true), Verdict::Allow("acme/unmanaged".into()));
    std::env::remove_var("LOOM_WRITE_SCOPE_CACHE_DIR");
}

/// Restores what the #17002 tests hold — this thread's dispatch `TMPDIR`
/// stand-in and its pinned cache root — to none when dropped, on a failed
/// assertion too: `--test-threads=1` runs the next test on this same thread,
/// which would otherwise resolve state dirs under a directory that no longer
/// exists, and a cache root that is not its own.
struct TmpdirRestore;

impl TmpdirRestore {
    fn hold() -> Self {
        Self
    }
}

impl Drop for TmpdirRestore {
    fn drop(&mut self) {
        crate::forge_etag_store::set_test_tmpdir(None);
        probe::set_test_cache_root(None);
    }
}

/// A real per-dispatch `TMPDIR`, as both spawners give a session.
fn dispatch_tmpdir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A dispatch begins: this thread's process now runs with `root/name` as its
/// session `TMPDIR`, as both spawners give a dispatched session. It is the
/// thread's stand-in, never the process variable: that one is process-global,
/// every sibling test's `tempfile::tempdir()` follows it, and a fixture so
/// created went with this directory when the scenario dropped it (#17920).
fn enter_dispatch(root: &Path, name: &str) {
    crate::forge_etag_store::set_test_tmpdir(Some(dispatch_tmpdir(root, name)));
}

/// #17002: a dispatched session gets a private `TMPDIR` that is reclaimed
/// with it, so a WRITE the earlier dispatch verified was buried under that
/// dispatch's `TMPDIR`, and the next one — whose probe cannot answer because
/// the installation REST quota is exhausted — had nothing to stand on. The
/// default cache directory lives at the host-wide temp root instead: under
/// another `TMPDIR`, with a cold memory cache, the remembered WRITE still
/// answers for the credential that verified it, and only for it.
#[test]
#[serial_test::serial(write_scope_cache)]
fn a_write_remembered_under_another_tmpdir_covers_an_unanswerable_probe() {
    let dir = tempfile::tempdir().unwrap();
    let _restore = TmpdirRestore::hold();
    std::env::remove_var("LOOM_WRITE_SCOPE_CACHE_DIR");
    std::env::remove_var("LOOM_WRITE_SCOPE_TTL_SECS");
    let host = dir.path().join("host");
    probe::set_test_cache_root(Some(host.clone()));
    probe::clear_memory();
    let hour = std::time::Duration::from_secs(3600);
    let writer = dir.path().join("cred-writer");

    // The earlier dispatch, under its own `TMPDIR`: WRITE verified two hours
    // ago — past the TTL, inside the 24 h grace.
    enter_dispatch(dir.path(), "tmp-earlier-dispatch");
    seed_disk_for(Some(&writer), &probe::CacheScope::GitHub, "acme/outage", true, 2 * hour);

    // This dispatch: another `TMPDIR`, a cold memory cache, and a probe that
    // cannot answer (the installation listing refused for quota).
    enter_dispatch(dir.path(), "tmp-this-dispatch");
    probe::clear_memory();
    let cannot_answer = || {
        FakeProbe::new(Permission::Unknown(
            "installation snapshot unavailable and the repository role is not WRITE".into(),
        ))
    };
    let down = probe::Cached {
        inner: cannot_answer(),
        key_dir: Some(writer.clone()),
    };
    assert_eq!(down.permission("acme/outage"), Permission::Write);
    assert_eq!(
        probe::cache_dir(),
        host.join("loom-write-scope"),
        "the directory does not move with a session's TMPDIR"
    );
    // Only the credential that verified it is covered.
    let other = probe::Cached {
        inner: cannot_answer(),
        key_dir: Some(dir.path().join("cred-other")),
    };
    assert!(matches!(other.permission("acme/outage"), Permission::Unknown(_)));
    // A live quota that answers "no" is never overridden by an earlier yes.
    probe::clear_memory();
    let revoked = probe::Cached {
        inner: FakeProbe::new(Permission::Insufficient("repository role `pull`".into())),
        key_dir: Some(writer),
    };
    assert!(matches!(revoked.permission("acme/outage"), Permission::Insufficient(_)));
}

/// #17002, through the real probe: the earlier dispatch verified WRITE from
/// the installation listing. Two hours on, that listing is refused for quota
/// and `repos/<nwo>` serves the all-`false` role an App token always gets,
/// so nothing can answer. Under another `TMPDIR` the WRITE the earlier
/// dispatch remembered still stands in.
#[test]
#[serial_test::serial(write_scope_cache)]
fn an_exhausted_installation_quota_is_ridden_out_on_an_earlier_dispatches_write() {
    use crate::forge_repo_facts::installation::tests::{page, Listing};
    use crate::forge_repo_facts::test_support::Env;
    use crate::rate_limit_breaker::{RateLimitBreakerConfig, SharedRateLimitBreaker};

    let env = Env::new(&[]);
    let fake = Listing::new(env.tmp.path());
    fake.set("page1", &page(1, &[(1, "acme/outage", true)]));
    let _restore = TmpdirRestore::hold();
    std::env::remove_var("LOOM_WRITE_SCOPE_CACHE_DIR");
    std::env::remove_var("LOOM_WRITE_SCOPE_TTL_SECS");
    probe::set_test_cache_root(Some(env.tmp.path().join("host")));
    probe::clear_memory();
    let cfg = env.tmp.path().join("cfg-writer");
    let cached = probe::Cached {
        inner: probe::GhProbe::new(fake.gh.clone(), Some(cfg.clone())),
        key_dir: Some(cfg.clone()),
    };
    let breaker = std::sync::Arc::new(SharedRateLimitBreaker::new(RateLimitBreakerConfig {
        enabled: true,
        ..RateLimitBreakerConfig::default()
    }));
    crate::rate_limit_breaker::with_test_global(breaker, || {
        // The earlier dispatch, under its own `TMPDIR`: the listing names it.
        enter_dispatch(env.tmp.path(), "tmp-earlier-dispatch");
        assert_eq!(cached.permission("acme/outage"), Permission::Write);
        assert_eq!(fake.listing_calls(), 1, "{:?}", fake.calls());

        // Two hours on: the snapshot is stale, the entry is past its TTL...
        crate::forge_repo_facts::test_support::advance_clock(2 * 3600);
        let key = probe::cache_key(Some(&cfg), &cached.cache_scope(), "acme/outage").unwrap();
        let two_hours_ago = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 2 * 3600;
        let aged =
            serde_json::json!({"write": true, "detail": "", "at": two_hours_ago, "cred": ""});
        std::fs::write(probe::cache_dir().join(format!("{key}.json")), aged.to_string()).unwrap();
        // ...and the installation's REST quota is exhausted, while
        // `repos/<nwo>` serves the all-`false` role an App token always gets.
        fake.set("mode", "limited");
        fake.set("reset", &(chrono::Utc::now().timestamp() + 1800).to_string());
        fake.set(
            "repo",
            r#"{"admin":false,"maintain":false,"push":false,"triage":false,"pull":false}"#,
        );

        // This dispatch: another `TMPDIR`, a cold memory cache.
        enter_dispatch(env.tmp.path(), "tmp-this-dispatch");
        probe::clear_memory();
        assert_eq!(cached.permission("acme/outage"), Permission::Write);
        assert_eq!(fake.listing_calls(), 2, "it did ask the exhausted listing: {:?}", fake.calls());

        // Only the credential that verified it is covered.
        let other_cfg = env.tmp.path().join("cfg-other");
        let other = probe::Cached {
            inner: probe::GhProbe::new(fake.gh.clone(), Some(other_cfg.clone())),
            key_dir: Some(other_cfg),
        };
        assert!(matches!(other.permission("acme/outage"), Permission::Unknown(_)));
    });
}

/// #17920 regression, with no timing in it: while a #17002 scenario runs on
/// another thread, a sibling test creates its fixture the way
/// `WritableRoot` and `forge_repo_facts`' `Env` do — `tempfile::tempdir()`,
/// which follows the process `TMPDIR`. The channels order the two strictly
/// (the fixture exists before the scenario ends), so a scenario that
/// repoints the process `TMPDIR` at its own directory takes the fixture with
/// it when that directory is dropped, every time.
#[test]
#[serial_test::serial(write_scope_cache)]
fn a_sibling_fixture_outlives_a_dispatch_tmpdir_scenario_running_beside_it() {
    use crate::write_scope_test_support::WritableRoot;

    let scenario = tempfile::tempdir().unwrap();
    let root = scenario.path().to_path_buf();
    let host = root.join("host");
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (created_tx, created_rx) = std::sync::mpsc::channel::<()>();
    let running = std::thread::spawn(move || {
        // What a #17002 scenario holds while it runs.
        let _restore = TmpdirRestore::hold();
        probe::set_test_cache_root(Some(host));
        enter_dispatch(&root, "tmp-this-dispatch");
        entered_tx.send(()).unwrap();
        created_rx.recv().unwrap();
    });

    entered_rx.recv().unwrap();
    let sibling = tempfile::tempdir().unwrap();
    let ws = WritableRoot::register(&sibling.path().join("writable"));
    created_tx.send(()).unwrap();
    running.join().unwrap();
    // The scenario is over and its whole temp directory, session `TMPDIR`
    // included, is gone.
    drop(scenario);

    assert!(ws.gh.exists(), "the sibling's fake gh went with the scenario's directory");
    let out = std::process::Command::new(&ws.gh)
        .args(["api", &format!("repos/{}", ws.repo)])
        .output()
        .expect("the sibling's fake gh still starts");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "{\"push\":true}");
    assert!(
        sibling.path().join("writable").join(".loom").is_dir(),
        "the sibling's checkout stays too"
    );
}

// ---- structural: every daemon write path is scoped -------------------------

/// How a reviewed file's forge writes are scoped.
enum Scope {
    /// Calls `write_scope::` itself before writing.
    Gated,
    /// Reached only through the named file, which is `Gated`.
    Via(&'static str, &'static str),
    /// Shared executor whose callers own the scope check. Each write caller is
    /// inventoried independently because the callers' authority differs.
    ViaCallers(&'static [&'static str]),
    /// A CLI verb whose only caller is the named shell script, which vets
    /// the repo with `loom_write_repo` and passes it as `--repo`.
    ShellVetted(&'static str),
    /// A CLI verb whose target is `git remote get-url origin` or an explicit
    /// `--repo` from its caller. The named CLI must delegate to the shared
    /// resolver, which checks origin before falling back to `gh repo view`.
    OriginResolved(&'static str),
    /// An operator-run verb with an explicit, configured target, never run by
    /// an autonomous path. Not write-scoped yet; listed so the gap is visible.
    OperatorOnly(&'static str),
    /// Matches the pattern but is not a forge write.
    NotAWrite(&'static str),
}

/// Structural guard (#9548): a daemon source file that issues a forge write
/// (a comment, a label edit, a REST mutation, a GraphQL mutation) must be
/// reviewed into this list, and a file that claims to be gated must actually
/// call `write_scope`. A new write path therefore cannot silently skip the
/// managed-repo + WRITE check.
#[test]
fn daemon_write_paths_are_scoped() {
    use Scope::{Gated, NotAWrite, OperatorOnly, OriginResolved, ShellVetted, Via, ViaCallers};
    const PASS: &str = "claim_reconciliation/pass_loop.rs";
    const DISPATCH: &str = "sweep_registry/private_dispatch.rs";
    let reviewed: &[(&str, Scope)] = &[
        (PASS, Gated),
        ("claim_reconciliation.rs", Via(PASS, "reclaim + anchor passes")),
        (
            "claim_reconciliation/curating_reclaim.rs",
            Via(PASS, "Curator claim recovery: label release and re-curation comment (#14816)"),
        ),
        ("claim_reconciliation/verdict_invalidation.rs", Via(PASS, "verdict pass")),
        (
            "claim_reconciliation/unanchored_verdict.rs",
            Via(PASS, "verdict pass: anchor + unmarked-approval re-queue (#9258)"),
        ),
        ("claim_reconciliation/review_conflict.rs", Via(PASS, "conflict pass")),
        ("claim_reconciliation/merge_sequence.rs", Via(PASS, "merge-sequence pass")),
        ("claim_reconciliation/merge_sequence_stall.rs", Via(PASS, "merge-sequence stall escalation")),
        (
            "claim_reconciliation/merge_sequence_sticky.rs",
            Via(PASS, "merge-sequence sticky operator-release record"),
        ),
        (
            "claim_reconciliation/merge_sequence_landing.rs",
            Via(PASS, "merge-sequence landing-order comment upsert (#10634)"),
        ),
        ("claim_reconciliation/pass_loop/building_heal.rs", Via(PASS, "heal pass")),
        (
            "claim_reconciliation/pass_loop/merge_observation.rs",
            Via(PASS, "merge-observation pass: issue close, label strip and audit comments (#14902)"),
        ),
        (
            "claim_reconciliation/ci_gate_recovery.rs",
            Via(PASS, "CI-gate recovery pass: audit comment + label swap"),
        ),
        (
            "claim_reconciliation/orphan_stack.rs",
            Via(
                PASS,
                "orphan-stack pass (#12760): conflict label add/remove; its scratch-worktree \
                 push (orphan_stack_git.rs) rides the same gate",
            ),
        ),
        (
            "claim_reconciliation/stack_reconcile.rs",
            Via(
                PASS,
                "stack passes (#12760, #14903): the base retarget PATCH and comment POST both \
                 orphan_stack and merged_stack share; their scratch-worktree pushes \
                 (orphan_stack_git.rs) ride the same gate",
            ),
        ),
        (
            "forge_disable_auto_merge.rs",
            Via(PASS, "verdict pass; shell guard vets its own call"),
        ),
        ("quarantine_reconciliation.rs", Gated),
        // #11480: the vetoed reclaim; reached only from the reclaim pass.
        ("reclaim_pr_warning.rs", Via(PASS, "reclaim pass (#11480 claim-only release)")),
        ("fleet_sync/workspace_resync/host.rs", Gated),
        (
            "fleet_store/resync_claim.rs",
            Via(
                "fleet_sync/workspace_resync/host.rs",
                "the resync claim ref of a workspace repo the pass vetted with repo_writable (#10718)",
            ),
        ),
        (
            "fleet_sync/workspace_resync/w2.rs",
            Via(
                "fleet_sync/workspace_resync/host.rs",
                "the resync PR of a workspace repo the pass vetted with repo_writable (#12572)",
            ),
        ),
        ("fleet_sync/workspace_resync/waiver_gh.rs", Gated),
        (
            "fleet_sync/workspace_resync/supersede.rs",
            Via(
                "fleet_sync/workspace_resync/host.rs",
                "closes the older daemon resync PRs (title + branch + version trailer) of a \
                 workspace repo the pass vetted with repo_writable before w2::attempt (#13488)",
            ),
        ),
        ("worktree_ops/gh.rs", Gated),
        (
            "parent_link.rs",
            Via("cli/forge_action.rs", "`forge parent link` is vetted via write_target"),
        ),
        ("role_runner/roster.rs", Gated),
        ("dep_classify/forge.rs", OriginResolved("dep_classify/cli.rs")),
        ("cli/notify_cleared_blockers.rs", Gated),
        (
            "cli/notify_cleared_blockers/pending.rs",
            Via(
                "cli/notify_cleared_blockers.rs",
                "notice delivery, reached only after that file's `LocalWriter::target()` gate",
            ),
        ),
        (DISPATCH, Gated),
        ("work_finder/pool_preflight.rs", Gated),
        ("intake_reconcile.rs", Gated),
        ("epic_supervisor.rs", Gated),
        ("step_dispatch/review_lane_park.rs", Gated),
        // #17167: the thrash bound's Doctor-cycle-cap comment, behind gate_repo_with.
        ("step_dispatch/review_thrash.rs", Gated),
        ("intake_reconcile/singleton.rs", Gated),
        (
            "intake_reconcile/demote.rs",
            Via(
                "intake_reconcile.rs",
                "demotion step (#11820): the inline pass behind gate_root_with, and the \
                 singleton's run_repo behind may_write (gate_repo_with)",
            ),
        ),
        ("work_finder/main_red_autofile.rs", Gated),
        // #16710: the post-merge revert watch, behind gate_repo_with in
        // main_ci_watch::reconcile (the daemon tick and `main-ci-watch tick`).
        ("main_ci_watch.rs", Gated),
        (
            "main_ci_watch/forge.rs",
            Via(
                "main_ci_watch.rs",
                "revert branch push, revert PR open/label/comment/merge (#16710); \
                 `register` only reads",
            ),
        ),
        // #11853: label swap + routing comment, each behind gate_repo_with.
        ("work_finder/landed_prefilter.rs", Gated),
        (
            "sweep_registry/guards.rs",
            Via(DISPATCH, "claim flip + lease of a dispatched sweep"),
        ),
        (
            "sweep_registry/lease_step.rs",
            Via(DISPATCH, "the lease record of a dispatched sweep or step (moved from guards.rs, #11898)"),
        ),
        (
            "sweep_registry/step_spawn/builder_rollback.rs",
            Via(DISPATCH, "yields the lease + restores the label of a refused dispatched Builder step (#12822)"),
        ),
        (
            "sweep_registry/dispatch/claim_release.rs",
            Via(DISPATCH, "releases the claim of a dispatched sweep found closed post-flip (#11304)"),
        ),
        (
            "sweep_registry/watchdog/forge_comments.rs",
            Via(DISPATCH, "acts on dispatched sweeps (moved from watchdog.rs, #11743)"),
        ),
        ("sweep_registry/restore_to_ready.rs", Via(DISPATCH, "acts on dispatched sweeps")),
        (
            "sweep_registry/restore_to_ready/step_restore.rs",
            Via(DISPATCH, "releases the claim of a dispatched step sweep via run_claim_release_edit"),
        ),
        (
            "sweep_registry/roll_requeue.rs",
            Via(DISPATCH, "requeues dispatched sweeps a roll could not pause (#10831)"),
        ),
        (
            "sweep_registry/step_cap_notice.rs",
            Via(DISPATCH, "repeat-cap notice on an item whose Builder step was dispatched (#12500)"),
        ),
        (
            "sweep_registry/step_outcome_notice.rs",
            Via(DISPATCH, "noop/failed reason comment on an item whose Builder step was dispatched (#13054)"),
        ),
        ("sweep_registry/fast_fail_park.rs", Via(DISPATCH, "acts on dispatched sweeps")),
        ("sweep_registry/quarantine.rs", Via(DISPATCH, "acts on dispatched sweeps")),
        (
            "sweep_registry/prless_retry/hold.rs",
            Via(DISPATCH, "acts on dispatched sweeps"),
        ),
        (
            "sweep_registry/park_hold.rs",
            Via(DISPATCH, "body park record of a dispatched sweep's quarantine / PR-less hold"),
        ),
        (
            "sweep_registry/noop_cooldown/hold.rs",
            Via(DISPATCH, "acts on dispatched sweeps"),
        ),
        (
            "sweep_registry/outcome_journal/writeback.rs",
            Via(DISPATCH, "dispatched sweeps"),
        ),
        (
            "script_helpers/validate_phase.rs",
            Via(DISPATCH, "runs inside a dispatched sweep"),
        ),
        (
            "script_helpers/validate_phase_curator.rs",
            Via(DISPATCH, "curator recovery split out of validate_phase.rs; runs inside a dispatched sweep"),
        ),
        (
            "script_helpers/gh_route.rs",
            ViaCallers(&[
                "cli/forge_verdict_cmd.rs",
                "cli/notify_cleared_blockers.rs",
                "dep_classify/forge.rs",
                "script_helpers/validate_phase.rs",
                "script_helpers/validate_phase_curator.rs",
            ]),
        ),
        ("forge_rerun.rs", Gated),
        (
            "forge_create_issue.rs",
            Via(
                "cli/forge_action.rs",
                "the `forge create-issue` verb is vetted via may_write_from before create()",
            ),
        ),
        (
            "forge_cmd.rs",
            Via("cli/forge_action.rs", "every writing forge verb is vetted first"),
        ),
        // #17593: an ordinary comment or filing sent through the github-write
        // Worker. The Worker's key reaches every repository its policy admits,
        // so `try_comment` / `try_create_issue` ask `may_write_from_at` before
        // any request, for the agent `gh` front as for the `forge` verbs.
        ("forge_write_worker.rs", Gated),
        (
            "forge_comment.rs",
            Via("cli/forge_action.rs", "the `forge comment` verb is vetted via write_target; the internal `post_comment` sites are pre-vetted by their own callers"),
        ),
        (
            "forge_merge_queue/github.rs",
            Via(
                "cli/forge_action.rs",
                "enqueue/dequeue mutations (#10255) run only from `forge merge-queue \
                 enqueue|dequeue`, vetted via write_target before dispatch; opt-in via champion.mergeMode=queue",
            ),
        ),
        (
            "forge_merge_queue/gh_lifecycle.rs",
            Via(
                "cli/forge_action.rs",
                "PR comment (grant marker) / label POST+DELETE writes (#10256) are the \
                 `GhLifecycleForge` seam. `forge merge-queue handoff|revoke` are vetted via \
                 write_target (Handoff, Revoke) before dispatch; `reconcile` is vetted by \
                 may_write_from in lifecycle_cli.rs inside its queue-mode branch. The \
                 automated callers are behind other gates: `daemon_tick` and the disarm \
                 path's `revoke_for_root` run only from claim_reconciliation/pass_loop.rs \
                 after gate_root_with, `group_tick` only from group_schedule.rs after the \
                 same gate, and forge_disable_auto_merge.rs's call follows its \
                 shell-vetted guard. All are no-ops (no forge call) in direct mode; an \
                 unresolved mode/repo reports `NOT confirmed` rather than writing; opt-in via \
                 champion.mergeMode=queue",
            ),
        ),
        (
            "forge_merge_queue/group_github.rs",
            Via(
                "cli/forge_action.rs",
                "the merge-group commit-status POST (#10256) is `StatusApi::post_status` on \
                 `GhLifecycleForge`, reached only through `revoke_for_transition_groups`, \
                 whose callers are exactly the gh_lifecycle.rs ones above: `forge \
                 merge-queue revoke` (vetted via write_target) and `revoke_for_root` (behind \
                 gate_root_with / the shell-vetted disable-auto-merge guard). It returns \
                 before any forge call in direct mode, refuses a non-sha target, and writes \
                 `failure` (withdraws authority) on revoke. The one `success` write (#12496) \
                 is the PR-head status `authorize_and_enqueue` posts from `forge merge-queue \
                 handoff` (vetted via write_target), only after the dormant/direct execution \
                 gate and `evaluate` allowed it, pinned to the grant's approved sha, and rolled \
                 back to `failure` if the enqueue does not follow; opt-in via \
                 champion.mergeMode=queue",
            ),
        ),
        ("cli/forge_action.rs", Gated),
        ("cli/guide_docs_pr.rs", Gated),
        ("cli/forge_verdict_cmd.rs", ShellVetted("post-verdict.sh")),
        ("cli/forge_verdict_cmd/held_review.rs", Gated),
        ("role_runner/launch.rs", Gated),
        // #10832: gives back the claim label a role run a roll could not
        // resume had taken; `release_claim` gates on the root itself.
        ("role_runner/roll_resume.rs", Gated),
        (
            "roll_pause/claim_breadcrumb.rs",
            NotAWrite("parses an agent's own gh argv for the claim it took (#10832), runs none"),
        ),
        ("operator_decision/cli.rs", Gated),
        ("cli/labels_migrate.rs", Gated),
        ("cli/curation_complete.rs", Gated),
        ("cli/labels_undeclared.rs", Gated),
        ("cli/pr_lease.rs", Gated),
        (
            "cli/pr_lease/backstop.rs",
            Via(
                "cli/pr_lease.rs",
                "per-head no-change operator hold label POST/DELETE and `backstop-clear` (#15967): \
                 `Gh::{add_label,remove_label}` write only to `Gh::write_repo`, vetted by \
                 `pr_lease::write_target` (`may_write_from`) at every `Gh` construction",
            ),
        ),
        (
            "cli/pr_lease/cancelled_ci.rs",
            Via(
                "cli/pr_lease.rs",
                "cancelled-check rerun, PR-body park record and note POSTs (#17037): every write \
                 builds its repo from `Gh::write_repo` (never `{owner}/{repo}` placeholders), \
                 vetted by `pr_lease::write_target` (`may_write_from`) at every `Gh` \
                 construction, and returns without a forge call when that vetting refused",
            ),
        ),
        ("cli/lease_release.rs", Gated),
        // #17628: both writes of the native publisher. The POST asks
        // `may_write_from_with_connection`; the DELETE of a losing publisher's
        // own comment runs only once that answered Allow, against the same
        // repository.
        ("cli/lease_publish.rs", Gated),
        // #17629: the native renewal's one write, the PATCH that rewrites a
        // trusted lease comment in place. It asks
        // `may_write_from_with_connection` and keeps the repository (and the
        // Gitea connection) that answered.
        ("cli/lease_renew/forge.rs", Gated),
        (
            "fleet/drain_reset.rs",
            OperatorOnly("`fleet drain`: the operator's own worker, by name (the claim resetter, split out of fleet/drain.rs by #10089)"),
        ),
        (
            "fleet_store/propose/mod.rs",
            OperatorOnly("`fleet-config propose`: a PR against the configured store"),
        ),
        // #17954: the merge-batch publisher. Every `gh` write and every push
        // of the candidate branch asks `gate_repo_with` for the repository it
        // is about to write to.
        ("merge_pr/batch/gh_forge.rs", Gated),
        (
            "cli/merge_pr_consolidate.rs",
            OperatorOnly("`merge-pr consolidate-prepare|abort|reconcile`: run by hand against an explicit candidate PR; #9839 is the automated caller"),
        ),
        (
            "merge_pr/consolidate/reconcile.rs",
            OperatorOnly("library half of `consolidate-reconcile`, reached only via the CLI verb above"),
        ),
        (
            "forge_probe.rs",
            NotAWrite(
                "the hosted-trial probe writes to the candidate instance's disposable \
                 repo ($GITEA_QUAL_* runbook env) — never the daemon's managed forge: \
                 no gh, no forge credential path (#9789)",
            ),
        ),
        (
            "dep_recheck/decide.rs",
            NotAWrite("action names; writes go through dep_classify"),
        ),
        ("role_tick_telemetry.rs", NotAWrite("classifies commands, runs none")),
        (
            "stack_parent.rs",
            NotAWrite("reads the forge and runs local git; only its test names git's `-X theirs`"),
        ),
        (
            "gh_invocation/affinity.rs",
            NotAWrite("derives a read's routing key from argv; only its tests name `--method`"),
        ),
        (
            "gh_invocation/api_kind.rs",
            NotAWrite("classifies an invocation's argv for the github.api span attribute, runs none"),
        ),
        (
            "gh_invocation/route.rs",
            NotAWrite("templates an invocation's argv for the github.route span attribute, runs none"),
        ),
        (
            "gh_invocation/route_table.rs",
            NotAWrite("the route, command and flag vocabularies behind route.rs, runs none"),
        ),
        (
            "gh_invocation/own_writes.rs",
            NotAWrite("names the label flags to parse a write argv for the numbers it pins, runs none"),
        ),
        (
            "agent_gh/read_route.rs",
            NotAWrite(
                "classifies an agent gh argv as a gateway read; the method/field flags it names \
                 are what keep a call off the gateway, runs none (2am#4367 P4)",
            ),
        ),
        (
            "agent_gh/write_span.rs",
            NotAWrite(
                "classifies the agent's own gh write argv for a span and re-runs it unchanged \
                 as a child, in place of the exec it replaces: same argv, same credential, no \
                 target chosen and no write added by the daemon (#13170)",
            ),
        ),
        (
            "observability/pick_journal.rs",
            NotAWrite("classifies an agent gh argv for pick.decision, runs none"),
        ),
        (
            "forge_cmd/passthrough_output.rs",
            NotAWrite("reads issue/PR state with gh view and records the observed changes in the local trace journal"),
        ),
        (
            "telemetry/trace/journal/forge_output.rs",
            NotAWrite("parses gh arguments and records forge outputs in the local trace journal"),
        ),
        (
            "cli/forge_read.rs",
            NotAWrite(
                "the `verb()` diagnostic table names the `comment` verb as a string; \
                 the file routes to handle_forge_command and makes no forge call",
            ),
        ),
        ("fleet_store/gh.rs", NotAWrite("store reads: its one method is `--method GET`")),
        (
            "merge_group_ci/eligibility.rs",
            NotAWrite("read-only probe: its only calls are `api --method GET`"),
        ),
        ("tokens_pool/check.rs", NotAWrite("Anthropic API, not the forge")),
        (
            "tokens_pool/private_workspace/read_authority.rs",
            NotAWrite("read probe: its only curl call is `-X GET`, never a forge write"),
        ),
        (
            "remote_fleet_exec/mod.rs",
            NotAWrite("scp's `-X` option in a guard's argv vocabulary, runs none"),
        ),
        ("worker_spawn/egress_proxy/server.rs", NotAWrite("HTTP method check in a proxy")),
        (
            "observability/otlp/relay/server.rs",
            NotAWrite("HTTP method check in the loopback relay receiver"),
        ),
        (
            "fleet_dispatch/server.rs",
            NotAWrite("HTTP method check in the captain's claim-arbiter listener"),
        ),
        (
            "host_loss/imds.rs",
            NotAWrite("IMDSv2 token `PUT` to the link-local metadata endpoint, not the forge"),
        ),
    ];
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let writes = regex::Regex::new(
        r#""--add-label"|"--remove-label"|"comment"|"--method"|"-X"|"(POST|PATCH|PUT|DELETE)"|mutation\s*\(\$|mutation\s*\{"#,
    )
    .unwrap();
    let is_test = |rel: &str| {
        rel.ends_with("tests.rs")
            || rel.contains("/tests/")
            || rel.starts_with("tests/")
            || rel.contains("test_support")
    };
    let mut unreviewed = Vec::new();
    let mut sources: Vec<(String, String)> = Vec::new();
    let mut stack = vec![src.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let rel = path
                .strip_prefix(&src)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            if !is_test(&rel) {
                sources.push((rel.clone(), text.clone()));
            }
            if !is_test(&rel) && writes.is_match(&text) && !reviewed.iter().any(|(f, _)| *f == rel)
            {
                unreviewed.push(rel);
            }
        }
    }
    assert!(
        unreviewed.is_empty(),
        "new daemon forge-write paths must be scoped by crate::write_scope (#9548) and listed \
         here: {unreviewed:?}"
    );
    let gated = |f: &str| {
        std::fs::read_to_string(src.join(f))
            .unwrap_or_default()
            .contains("write_scope::")
    };
    let matches =
        |f: &str| writes.is_match(&std::fs::read_to_string(src.join(f)).unwrap_or_default());
    let calls = regex::Regex::new(r"(?:^|[^.\w])gh_write\s*(?:\(|as\b)").unwrap();
    for (file, scope) in reviewed {
        match scope {
            Gated => assert!(gated(file), "{file} is listed as gated but never calls write_scope"),
            Via(parent, why) => {
                assert!(
                    gated(parent)
                        && reviewed
                            .iter()
                            .any(|(f, s)| f == parent && matches!(s, Gated)),
                    "{file} ({why}) is reached via {parent}, which must be a gated entry"
                );
                assert!(matches(file), "stale entry: {file} ({why}) no longer writes");
            }
            ViaCallers(parents) => {
                let mut actual: Vec<_> = sources
                    .iter()
                    .filter(|(path, text)| {
                        path.as_str() != *file
                            && text
                                .lines()
                                .any(|line| !line.contains("fn gh_write(") && calls.is_match(line))
                    })
                    .map(|(path, _)| path.as_str())
                    .collect();
                actual.sort_unstable();
                assert_eq!(actual.as_slice(), *parents, "{file}: shared write callers changed");
                for parent in *parents {
                    assert!(
                        reviewed.iter().any(|(path, scope)| {
                            *path == *parent
                                && matches!(
                                    scope,
                                    Gated | Via(..) | ShellVetted(..) | OriginResolved(..)
                                )
                        }),
                        "{file}: shared write caller {parent} has no scoped entry"
                    );
                }
            }
            ShellVetted(script) => {
                let text = std::fs::read_to_string(src.join("../../defaults/scripts").join(script))
                    .unwrap_or_default();
                assert!(
                    text.contains("loom_write_repo") && matches(file),
                    "{file} relies on {script} vetting its --repo with loom_write_repo"
                );
            }
            OriginResolved(caller) => {
                // Limit each check to the resolver itself, excluding docs, other
                // functions and test fixtures that can mention the same commands.
                fn resolve_repo_body(source: &str) -> &str {
                    let (_, definition) =
                        source.split_once("fn resolve_repo(").expect("resolve_repo");
                    let (_, body) = definition.split_once('{').expect("start of resolve_repo");
                    let (body, _) = body.split_once("\n}").expect("end of resolve_repo");
                    body.trim()
                }

                assert!(matches(file), "stale entry: {file} no longer writes");
                let cli = std::fs::read_to_string(src.join(caller)).unwrap();
                assert_eq!(
                    resolve_repo_body(&cli),
                    r#"crate::script_helpers::resolve_repo(cwd, "dep.repo_view")"#,
                    "{file} relies on {caller} delegating to the shared resolver"
                );

                let shared = std::fs::read_to_string(src.join("script_helpers/mod.rs")).unwrap();
                let body = resolve_repo_body(&shared);
                // The origin read is the shared cached `git remote get-url
                // origin` (#16638); it must still come before the gh fallback.
                let origin = body.find("git_utils::origin_url_bounded(dir");
                let fallback = body.find(r#"["repo", "view""#);
                assert!(
                    matches!((origin, fallback), (Some(origin), Some(fallback)) if origin < fallback),
                    "{file} relies on the shared resolver checking origin before gh repo view"
                );
            }
            OperatorOnly(why) | NotAWrite(why) => {
                assert!(matches(file), "stale entry: {file} ({why})");
            }
        }
    }
    // The reconciliation gate sits in front of every pass it covers.
    let pass = std::fs::read_to_string(src.join(PASS)).unwrap();
    let gate_at = pass.find("write_scope::gate_root").unwrap();
    let first_pass = pass.find("forge::reconcile_workspace(").unwrap();
    assert!(gate_at < first_pass, "the write-scope gate must precede the passes");
}

/// The shell counterpart of [`daemon_write_paths_are_scoped`] (#9548): a
/// script in `defaults/scripts` (or its `lib/`) that writes to the forge on a
/// code line must vet its target with `loom_write_repo`, or be reviewed into
/// `EXEMPT` with the reason it needs no vetting. Stale exemptions fail too.
#[test]
fn shell_write_paths_are_vetted() {
    const EXEMPT: &[(&str, &str)] = &[
        ("create-issue.sh", "files through forge_gh_create_issue_rl_safe, which vets"),
        ("lib/github-app-token.sh", "POSTs to the App token endpoint, not to a repo"),
        ("check-duplicate.sh", "`gh issue create` appears only in its usage text"),
        ("land-resync-commit.sh", "`gh pr create` appears only in a printed hint"),
        ("worktree.sh", "`gh pr create` appears only in a printed hint"),
        ("docs-guide-lock.sh", "`gh pr create` appears only in its usage text"),
    ];
    let scripts = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults/scripts");
    let writes = regex::Regex::new(
        r#"\bgh (issue|pr) (comment|edit|close|reopen|merge|create|ready|review|lock)\b|\bgh label (create|edit|delete)\b|(-X|--method) *"?(POST|PATCH|PUT|DELETE)\b|\bforge_gh_(comment|swap_label|remove_label|reopen_issue|create_issue)_rl_safe\b|\bforge_merge_pr\b"#,
    )
    .unwrap();
    let writes_on_code = |text: &str| {
        text.lines()
            .map(str::trim_start)
            .any(|l| !l.starts_with('#') && writes.is_match(l))
    };
    let mut offenders = Vec::new();
    for dir in [scripts.clone(), scripts.join("lib")] {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("sh") {
                continue;
            }
            let rel = path
                .strip_prefix(&scripts)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let exempt = EXEMPT.iter().find(|(f, _)| *f == rel);
            if let Some((f, why)) = exempt {
                assert!(writes_on_code(&text), "stale exemption: {f} ({why}) no longer matches");
                continue;
            }
            if writes_on_code(&text) && !text.contains("loom_write_repo") {
                offenders.push(rel);
            }
        }
    }
    offenders.sort();
    assert!(
        offenders.is_empty(),
        "shell scripts that write to the forge must vet the repo with loom_write_repo \
         (lib/forge-helpers.sh) and name it on the write, or be listed here with a reason \
         (#9548): {offenders:?}"
    );
}

// ---- write_scope.refused telemetry (#12168) --------------------------------

fn classified(
    t: Option<GhTarget>,
    explicit: bool,
    origin: Option<&str>,
    managed: &[&str],
    probe: &FakeProbe,
) -> Decision {
    let m = |r: &str| managed.iter().any(|x| x.eq_ignore_ascii_case(r));
    decide_classified(
        &Inputs {
            target: t,
            explicit,
            attended_explicit: false,
            origin,
            managed: &m,
        },
        probe,
    )
}

fn refusals_from_gate(decision: &Decision, times: usize) -> Vec<WriteScopeRefusedRecord> {
    let root = Path::new("/nonexistent/write-scope-telemetry");
    let (_, captured) = crate::observability::ops::capture::capture(|| {
        for _ in 0..times {
            gate("write-scope-telemetry".into(), root, decision, "claim reconciliation");
        }
    });
    captured
        .records
        .into_iter()
        .filter_map(|r| match r {
            crate::telemetry::TelemetryRecord::WriteScopeRefused(r) => Some(r),
            _ => None,
        })
        .collect()
}

#[test]
fn every_deny_branch_has_its_refusal_class() {
    let w = FakeProbe::new(Permission::Write);
    let ni = FakeProbe::new(Permission::Insufficient(probe::NOT_IN_INSTALLATION.into()));
    let ro = FakeProbe::new(Permission::Insufficient("repository role `read`".into()));
    let unk = FakeProbe::new(Permission::Unknown("timeout".into()));
    let cases = [
        (classified(None, false, None, &[], &w), RefusalClass::NoTarget, None),
        (
            classified(target("a/b"), false, Some("c/d"), &["a/b"], &w),
            RefusalClass::TargetMismatch,
            Some("a/b"),
        ),
        (
            classified(target("a/b"), false, None, &["a/b"], &w),
            RefusalClass::TargetMismatch,
            Some("a/b"),
        ),
        (
            classified(target("a/b"), true, None, &[], &w),
            RefusalClass::UnmanagedRepo,
            Some("a/b"),
        ),
        (
            classified(target("a/b"), true, None, &["a/b"], &ni),
            RefusalClass::NotInInstallation,
            Some("a/b"),
        ),
        (
            classified(target("a/b"), true, None, &["a/b"], &ro),
            RefusalClass::InsufficientPermission,
            Some("a/b"),
        ),
        (
            classified(target("a/b"), true, None, &["a/b"], &unk),
            RefusalClass::Unverifiable,
            Some("a/b"),
        ),
    ];
    for (decision, class, repo) in cases {
        assert!(!decision.verdict.is_allowed());
        assert_eq!(decision.class, Some(class));
        assert_eq!(decision.repo.as_deref(), repo);
    }
    let ok = classified(target("a/b"), true, None, &["a/b"], &w);
    assert!(ok.verdict.is_allowed());
    assert_eq!(ok.class, None);
}

/// #13978: only the `NotInInstallation` refusal names the interim `gh issue
/// create` route; every other class keeps its text, and the verdict is unchanged.
#[test]
fn only_the_not_in_installation_refusal_names_the_gh_issue_create_route() {
    let ni = FakeProbe::new(Permission::Insufficient(probe::NOT_IN_INSTALLATION.into()));
    let ro = FakeProbe::new(Permission::Insufficient("repository role `read`".into()));
    let unk = FakeProbe::new(Permission::Unknown("timeout".into()));
    let why = |d: Decision| match d.verdict {
        Verdict::Deny(w) => w,
        v => panic!("expected a deny, got {v:?}"),
    };

    let w = why(classified(target("a/b"), true, None, &["a/b"], &ni));
    assert!(w.contains("gh issue create -R a/b"), "{w}");
    assert!(w.contains("gh-issue-create-rest-fallback.md"), "{w}");
    assert!(w.contains(probe::NOT_IN_INSTALLATION), "{w}");

    for (name, probe) in [("insufficient", &ro), ("unverifiable", &unk)] {
        let w = why(classified(target("a/b"), true, None, &["a/b"], probe));
        assert!(!w.contains("gh issue create"), "{name}: {w}");
    }
    let w = why(classified(target("a/b"), true, None, &[], &ni));
    assert!(!w.contains("gh issue create"), "unmanaged: {w}");
    let w = why(classified(None, false, None, &[], &ni));
    assert!(!w.contains("gh issue create"), "no target: {w}");
}

#[test]
fn a_deny_through_the_gate_emits_one_record_each_time_while_the_warn_dedupes() {
    let unk = FakeProbe::new(Permission::Unknown("timeout".into()));
    let d = classified(target("acme/widgets"), true, None, &["acme/widgets"], &unk);
    let records = refusals_from_gate(&d, 3);
    assert_eq!(records.len(), 3, "the count is not deduplicated");
    for r in &records {
        assert_eq!(r.reason, RefusalClass::Unverifiable);
        assert_eq!(r.repo.as_deref(), Some("acme/widgets"));
        assert_eq!(r.call_site, "claim reconciliation");
        assert!(!r.credential.is_empty());
    }
}

#[test]
fn an_allow_through_the_gate_emits_nothing() {
    let w = FakeProbe::new(Permission::Write);
    let d = classified(target("acme/widgets"), true, None, &["acme/widgets"], &w);
    assert!(refusals_from_gate(&d, 2).is_empty());
}

#[test]
fn a_deny_with_no_known_repo_omits_it_and_without_a_sink_does_not_panic() {
    let w = FakeProbe::new(Permission::Write);
    let d = classified(None, false, None, &[], &w);
    let records = refusals_from_gate(&d, 1);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].repo, None);
    assert_eq!(records[0].reason, RefusalClass::NoTarget);
    // Outside a capture and with no global sink, the gate still just refuses.
    let root = Path::new("/nonexistent/write-scope-telemetry");
    assert!(!crate::observability::ops::capture::without_global_sink(|| gate(
        "k2".into(),
        root,
        &d,
        "x"
    )));
}
