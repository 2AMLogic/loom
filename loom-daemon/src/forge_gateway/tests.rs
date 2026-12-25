#![allow(clippy::unwrap_used)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::time::Instant;

use serde_json::json;

use super::*;
use crate::forge_bucket_book::Resource;

const KEY: &str = "gp_0123456789abcdef0123456789abcdef";

/// The published-profile state is process-global: tests that move it run
/// one at a time.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// #14775: a fixture that moves the process-global gateway state
/// ([`set_active`] through `Refresher::pass_with`) runs its body in a child
/// copy of this test binary. The `serial` mutex above only orders publishers
/// inside this module; the synthetic gateway leaks past it to every other
/// fixture of this process — an unscoped reader-only read elsewhere answers
/// `host_has_read_pool()` with it and sheds before its fake CLI can answer.
/// The public test names stay as wrappers, so the default suite and focused
/// filters still exercise each body.
fn in_a_child_process(child: &str) {
    assert_gateway_child(child, &mut gateway_child(child));
}

fn gateway_child(child: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        &format!("forge_gateway::tests::{child}"),
        "--ignored",
        "--test-threads=1",
        "--format",
        "pretty",
        "--color",
        "never",
    ]);
    cmd
}

fn assert_gateway_child(child: &str, cmd: &mut std::process::Command) {
    let output = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let single_pass = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;";
    assert!(
        output.status.success() && stdout.lines().any(|line| line.starts_with(single_pass)),
        "gateway fixture child `{child}` did not run exactly one passing test ({})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status,
    );
}

#[test]
#[should_panic(expected = "test result: ok. 0 passed; 0 failed;")]
fn a_missing_gateway_child_is_refused_even_with_a_successful_exit() {
    in_a_child_process("missing_gateway_fixture_child");
}

fn cfg(owners: &[(&str, &str)]) -> Value {
    let refs: serde_json::Map<String, Value> = owners
        .iter()
        .map(|(o, r)| ((*o).to_string(), json!(r)))
        .collect();
    json!({"forge": {"gateway": {"origin": "https://gw.example.com", "keyRefs": refs}}})
}

/// A fake outside world: a fixed gh, keys by ref.
struct Fake {
    gh: Option<GhVersion>,
    keys: BTreeMap<String, Result<String, String>>,
    reads: RefCell<u32>,
}

impl Fake {
    fn new(gh: Option<GhVersion>) -> Self {
        Self {
            gh,
            keys: BTreeMap::new(),
            reads: RefCell::new(0),
        }
    }
    fn key(mut self, r: &str, k: Result<&str, &str>) -> Self {
        self.keys
            .insert(r.to_string(), k.map(str::to_string).map_err(str::to_string));
        self
    }
}

impl Deps for Fake {
    fn gh(&self, _: &Path) -> Option<(PathBuf, GhVersion)> {
        self.gh.map(|v| (PathBuf::from("/opt/gh/bin/gh"), v))
    }
    fn read_key(&self, r: &KeyRef, _aws: &AwsAccess<'_>) -> Result<String, String> {
        *self.reads.borrow_mut() += 1;
        let KeyRef::File(p) = r else {
            return Err("ssm not faked".into());
        };
        self.keys
            .get(&p.to_string_lossy().into_owned())
            .cloned()
            .unwrap_or_else(|| Err("no such fake key".into()))
    }
}

fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

#[test]
fn an_absent_or_null_block_is_off_without_a_word() {
    for v in [
        json!({}),
        json!({"forge": {}}),
        json!({"forge": {"gateway": null}}),
    ] {
        assert_eq!(parse(&v), (None, Vec::<String>::new()), "{v}");
    }
}

#[test]
fn a_valid_block_parses_owners_lowercased_and_accepts_key_refs() {
    let (c, w) = parse(&cfg(&[("2AMLogic", "file:/k/a"), ("rjwalters", "ssm:///gp/r/key")]));
    let c = c.unwrap();
    assert!(w.is_empty(), "{w:?}");
    assert_eq!(c.api_host, "gw.example.com");
    assert_eq!(c.key_refs["2amlogic"], KeyRef::File("/k/a".into()));
    assert_eq!(c.key_refs["rjwalters"], KeyRef::Ssm("/gp/r/key".into()));
    let alias = json!({"forge": {"gateway": {"origin": "gw.example.com",
        "key_refs": {"acme": "file:/k"}}}});
    assert_eq!(parse(&alias).0.unwrap().key_refs.len(), 1);
}

#[test]
fn git_key_refs_parse_apart_from_the_relay_keys_and_feed_the_fingerprint() {
    // #14935: the Git-enabled profile's key is a separate ref block; the
    // relay API keys of `keyRefs` have no Git access and stay unchanged.
    let v = json!({"forge": {"gateway": {"origin": "gw.example.com",
        "keyRefs": {"acme": "file:/k/api"},
        "git": {"keyRefs": {"2AMLogic": "file:/k/git", "rjwalters": "ssm:///gp/r/git"}}}}});
    let (c, w) = parse(&v);
    let c = c.unwrap();
    assert!(w.is_empty(), "{w:?}");
    assert!(!c.git_key_refs.contains_key("acme"), "relay API keys do not gain git access");
    assert_eq!(c.git_key_refs["2amlogic"], KeyRef::File("/k/git".into()));
    assert_eq!(c.git_key_refs["rjwalters"], KeyRef::Ssm("/gp/r/git".into()));

    let alias = json!({"forge": {"gateway": {"origin": "gw.example.com",
        "keyRefs": {"acme": "file:/k/api"}, "git": {"key_refs": {"acme": "file:/k/git"}}}}});
    assert_eq!(parse(&alias).0.unwrap().git_key_refs.len(), 1);

    // The fingerprint covers the git refs: a rotated git key republishes.
    let without = parse(&cfg(&[("acme", "file:/k/api")])).0.unwrap();
    assert_ne!(c.fingerprint(), without.fingerprint());

    // A git block that names no usable owner keeps the gateway on for API
    // reads and every owner on the direct Git path.
    for (block, warnings) in [
        (
            json!({"git": {"keyRefs": {"bad owner": "file:/k"}}}),
            vec!["forge.gateway.git.keyRefs: bad owner is not an owner; dropped".to_owned(),
                 "forge.gateway.git.keyRefs names no usable owner; Git reads keep today's direct path".to_owned()],
        ),
        (
            json!({"git": {"keyRefs": {"acme": "vault:x"}}}),
            vec!["forge.gateway.git.keyRefs.acme: use file:<path> or ssm://<parameter>; dropped".to_owned(),
                 "forge.gateway.git.keyRefs names no usable owner; Git reads keep today's direct path".to_owned()],
        ),
        (
            json!({"git": "nope"}),
            vec!["forge.gateway.git must be an object, not \"nope\"; Git reads keep today's direct path".to_owned()],
        ),
        (
            json!({"git": {"keyRefs": "nope"}}),
            vec!["forge.gateway.git.keyRefs must map owner -> key ref; Git reads keep today's direct path".to_owned()],
        ),
    ] {
        let v = json!({"forge": {"gateway": {"origin": "gw.example.com",
            "keyRefs": {"acme": "file:/k/api"}}}});
        let v = {
            let mut forge = v["forge"]["gateway"].clone();
            forge["git"] = block["git"].clone();
            json!({"forge": {"gateway": forge}})
        };
        let (c, w) = parse(&v);
        let c = c.unwrap();
        assert!(c.git_key_refs.is_empty(), "the git block stays empty");
        assert_eq!(w, warnings, "{block}");
    }

    // No git block at all: nothing warns, nothing routes.
    let (c, w) = parse(&cfg(&[("acme", "file:/k/api")]));
    assert!(c.unwrap().git_key_refs.is_empty() && w.is_empty(), "{w:?}");
}

#[test]
fn an_origin_that_could_send_a_key_elsewhere_is_refused() {
    for bad in [
        "http://gw.example.com",
        "https://api.github.com",
        "github.com",
        "https://gw.example.com/path",
        "https://user@gw.example.com",
        "https://gw.example.com:8443",
        "localhost",
        "github.com.",
        "api.github.com.",
        "https://API.GitHub.com./",
    ] {
        assert!(api_host_of(bad).is_err(), "{bad}");
        let v = json!({"forge": {"gateway": {"origin": bad, "keyRefs": {"acme": "file:/k"}}}});
        let (c, w) = parse(&v);
        assert!(c.is_none() && !w.is_empty(), "{bad}");
    }
    assert_eq!(api_host_of("https://GW.example.com/").unwrap(), "gw.example.com");
    assert_eq!(api_host_of("gw.example.com.").unwrap(), "gw.example.com");
}

#[test]
fn bad_entries_are_dropped_and_no_usable_owner_is_off() {
    let (c, w) = parse(&cfg(&[
        ("bad owner", "file:/k"),
        ("acme", "vault:x"),
        ("_note", "x"),
    ]));
    assert!(c.is_none());
    assert_eq!(w.len(), 3, "{w:?}");
}

#[test]
fn key_refs_parse_and_a_key_is_one_url_safe_token() {
    assert_eq!(KeyRef::parse("file: /x ").unwrap(), KeyRef::File("/x".into()));
    assert!(KeyRef::parse("ssm://").is_err());
    assert!(KeyRef::parse("/plain/path").is_err());
    assert!(valid_key(KEY));
    for bad in [
        "short",
        "gp_has space 0123456789",
        "gp_0123456789abcdef\nx: y",
    ] {
        assert!(!valid_key(bad), "{bad:?}");
    }
}

#[test]
fn a_file_key_must_be_owner_only_and_never_appears_in_the_error() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("acme.key");
    std::fs::write(&path, format!("{KEY}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let r = KeyRef::File(path.clone());
    let err = r.read(&AwsAccess::default(), CONFIG_KEY).unwrap_err();
    assert!(!err.contains(KEY), "{err}");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(r.read(&AwsAccess::default(), CONFIG_KEY).unwrap(), KEY);
    std::fs::write(&path, "not a key at all\nsecond line").unwrap();
    let err = r.read(&AwsAccess::default(), CONFIG_KEY).unwrap_err();
    assert!(!err.contains("not a key"), "{err}");
}

#[test]
fn gh_versions_parse_and_compare() {
    let v = parse_gh_version("gh version 2.102.0 (2026-09-30)\nhttps://github.com/cli/cli\n");
    assert_eq!(v, Some(GhVersion(2, 102, 0)));
    assert_eq!(parse_gh_version("gh version 2.100.0-rc.1 (x)"), Some(GhVersion(2, 100, 0)));
    assert_eq!(parse_gh_version("gh version 2.96.0"), Some(GhVersion(2, 96, 0)));
    assert!(GhVersion(2, 96, 0) < MIN_GH_VERSION && GhVersion(2, 100, 0) >= MIN_GH_VERSION);
    assert_eq!(parse_gh_version("bash: gh: not found"), None);
}

// ---------------------------------------------------------------------------
// Profiles
// ---------------------------------------------------------------------------

#[test]
fn a_profile_carries_the_key_and_api_host_privately() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join(".loom").join(DIR_NAME).join("acme");
    publish_profile(&dir, KEY, "gw.example.com").unwrap();
    let hosts = std::fs::read_to_string(dir.join("hosts.yml")).unwrap();
    assert_eq!(
        hosts,
        format!("github.com:\n    oauth_token: {KEY}\n    api_host: gw.example.com\n")
    );
    // Never a git credential: no user, no git_protocol.
    assert!(!hosts.contains("user:") && !hosts.contains("git_protocol"), "{hosts}");
    assert_eq!(std::fs::read_to_string(dir.join("config.yml")).unwrap(), "version: 1\n");
    assert_eq!(profile_api_host(&dir).as_deref(), Some("gw.example.com"));
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&dir.join("hosts.yml")), 0o600);
    assert_eq!(mode(&dir.join("config.yml")), 0o600);
    assert!(publish_profile(&dir, "bad key", "gw.example.com").is_err());
    assert!(publish_profile(&dir, KEY, "api.github.com").is_err());
    // A gateway profile books as the gateway, never as an App bucket.
    let cred = crate::gh_invocation::accounting::cred_of_with(Some(&dir), false);
    assert_eq!((cred.kind, cred.account.as_str()), (CRED_KIND, GATEWAY_APP_ID));
    assert_eq!(cred.owner.as_deref(), Some("acme"));
    assert!(!cred.is_app());
    assert_eq!(
        crate::forge_bucket_book::classify_dir(&dir),
        crate::forge_bucket_book::DirClass::Other
    );
}

#[test]
fn a_pass_publishes_each_owner_and_rewrites_api_host_on_every_publish() {
    in_a_child_process("a_pass_publishes_each_owner_and_rewrites_api_host_on_every_publish_child");
}

/// The body of
/// [`a_pass_publishes_each_owner_and_rewrites_api_host_on_every_publish`],
/// in its own process: it publishes into the shared `DAEMON` singleton.
#[test]
#[ignore = "run in a child process by a_pass_publishes_each_owner_and_rewrites_api_host_on_every_publish"]
fn a_pass_publishes_each_owner_and_rewrites_api_host_on_every_publish_child() {
    let _serial = serial();
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path();
    let fake = Fake::new(Some(GhVersion(2, 102, 0)))
        .key("/k/a", Ok(KEY))
        .key("/k/b", Err("permission denied"));
    let mut r = Refresher::default();
    let now = Instant::now();
    let out = r.pass_with(ws, &cfg(&[("gwt-a", "file:/k/a"), ("gwt-b", "file:/k/b")]), now, &fake);
    assert_eq!(
        out,
        PassOutcome::Published {
            owners: vec!["gwt-a".into()],
            failed: vec!["gwt-b".into()],
        }
    );
    let base = base_dir(ws);
    assert!(base.join("gwt-a/hosts.yml").is_file());
    assert!(!base.join("gwt-b").exists(), "a failed owner has no profile");
    assert_eq!(profile_status("gwt-b"), ProfileStatus::Unavailable);
    assert_eq!(profile_for("GWT-A"), Some(base.join("gwt-a")));
    assert_eq!(profile_for("gwt-b"), None);
    let env = agent_env();
    assert_eq!(env[1], (DIR_ENV, Some(base.clone().into_os_string())));

    // #14775: with this synthetic gateway live, the production reader-only
    // guard sheds an unscoped claim-label read (`Unknown`) and never
    // consults the CLI — the exact interference running this body in a
    // child keeps out of every unrelated fixture of the parent process.
    assert!(any_live());
    let inert = ws.join("gh-inert");
    let ran = ws.join("inert-ran");
    std::fs::write(&inert, format!("#!/bin/sh\necho ran > '{}'\n", ran.display())).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&inert, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert_eq!(
        crate::forge_check_claim::read_claim_labels(&inert, ws, 42),
        crate::forge_check_claim::LabelLeg::Unknown,
        "a live gateway sheds an unscoped reader-only read"
    );
    assert!(!ran.exists(), "the inert CLI never ran: the read was shed, not sent");

    // Nothing due within the republish interval.
    assert_eq!(
        r.pass_with(ws, &cfg(&[("gwt-a", "file:/k/a"), ("gwt-b", "file:/k/b")]), now, &fake),
        PassOutcome::Unchanged
    );
    // A new origin is due at once, and every rewritten hosts.yml carries it.
    let moved = json!({"forge": {"gateway": {"origin": "gw2.example.com",
        "keyRefs": {"gwt-a": "file:/k/a"}}}});
    assert!(matches!(r.pass_with(ws, &moved, now, &fake), PassOutcome::Published { .. }));
    let hosts = std::fs::read_to_string(base.join("gwt-a/hosts.yml")).unwrap();
    assert!(hosts.contains("api_host: gw2.example.com\n"), "{hosts}");
    // A hand-removed profile is republished on the next pass.
    std::fs::remove_dir_all(base.join("gwt-a")).unwrap();
    assert!(matches!(r.pass_with(ws, &moved, now, &fake), PassOutcome::Published { .. }));
    assert!(base.join("gwt-a/hosts.yml").is_file());

    // Unset: everything goes, and nothing routes.
    assert_eq!(r.pass_with(ws, &json!({}), now, &fake), PassOutcome::Off);
    assert!(!base.exists());
    assert_eq!(profile_for("gwt-a"), None);
    assert_eq!(agent_env()[1], (DIR_ENV, None));
}

/// #12147: the `gh` version is re-probed on each due pass, so a `gh` replaced
/// on disk is picked up without a daemon restart.
#[test]
fn a_replaced_gh_is_reported_on_the_next_refresh() {
    in_a_child_process("a_replaced_gh_is_reported_on_the_next_refresh_child");
}

/// The body of [`a_replaced_gh_is_reported_on_the_next_refresh`], in its own
/// process: it publishes into the shared `DAEMON` singleton (#14775).
#[test]
#[ignore = "run in a child process by a_replaced_gh_is_reported_on_the_next_refresh"]
fn a_replaced_gh_is_reported_on_the_next_refresh_child() {
    let _serial = serial();
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path();
    let config = cfg(&[("gwt-a", "file:/k/a")]);
    let old = Fake::new(Some(GhVersion(2, 101, 0))).key("/k/a", Ok(KEY));
    let new = Fake::new(Some(GhVersion(2, 102, 0))).key("/k/a", Ok(KEY));
    let mut r = Refresher::default();
    let now = Instant::now();
    assert!(matches!(r.pass_with(ws, &config, now, &old), PassOutcome::Published { .. }));
    assert_eq!(r.gh_seen().unwrap().1, GhVersion(2, 101, 0));
    // Not due yet: the probe is not consulted, nothing changes.
    assert_eq!(r.pass_with(ws, &config, now, &new), PassOutcome::Unchanged);
    assert_eq!(r.gh_seen().unwrap().1, GhVersion(2, 101, 0));
    // Due again (same owners, same config): the new version is reported.
    let later = now + crate::credential_preflight::GITHUB_APP_REFRESH_INTERVAL;
    assert!(matches!(r.pass_with(ws, &config, later, &new), PassOutcome::Published { .. }));
    assert_eq!(r.gh_seen().unwrap().1, GhVersion(2, 102, 0));
    // `gh` missing mid-run: the gateway goes off, the last-seen stays harmless.
    let gone = Fake::new(None);
    let much_later = later + crate::credential_preflight::GITHUB_APP_REFRESH_INTERVAL;
    assert_eq!(r.pass_with(ws, &config, much_later, &gone), PassOutcome::GhTooOld(None));
    teardown(&base_dir(ws));
}

#[test]
fn an_old_gh_publishes_nothing_and_removes_what_was_there() {
    in_a_child_process("an_old_gh_publishes_nothing_and_removes_what_was_there_child");
}

/// The body of [`an_old_gh_publishes_nothing_and_removes_what_was_there`],
/// in its own process: it moves the shared `DAEMON` singleton (#14775).
#[test]
#[ignore = "run in a child process by an_old_gh_publishes_nothing_and_removes_what_was_there"]
fn an_old_gh_publishes_nothing_and_removes_what_was_there_child() {
    let _serial = serial();
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path();
    let stale = base_dir(ws).join("gwt-old");
    publish_profile(&stale, KEY, "gw.example.com").unwrap();
    for gh in [Some(GhVersion(2, 96, 0)), None] {
        let fake = Fake::new(gh).key("/k/a", Ok(KEY));
        let mut r = Refresher::default();
        let out = r.pass_with(ws, &cfg(&[("gwt-old", "file:/k/a")]), Instant::now(), &fake);
        assert_eq!(out, PassOutcome::GhTooOld(gh));
        assert_eq!(*fake.reads.borrow(), 0, "no key is read for a gh that would leak it");
        assert!(!stale.exists());
        assert!(!base_dir(ws).join(publish::GH_MARKER).exists());
        assert_eq!(profile_status("gwt-old"), ProfileStatus::Unavailable);
    }
}

#[test]
fn a_dropped_owner_s_profile_is_removed() {
    in_a_child_process("a_dropped_owner_s_profile_is_removed_child");
}

/// The body of [`a_dropped_owner_s_profile_is_removed`], in its own process:
/// it publishes into the shared `DAEMON` singleton (#14775).
#[test]
#[ignore = "run in a child process by a_dropped_owner_s_profile_is_removed"]
fn a_dropped_owner_s_profile_is_removed_child() {
    let _serial = serial();
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path();
    let fake = Fake::new(Some(MIN_GH_VERSION))
        .key("/k/a", Ok(KEY))
        .key("/k/c", Ok(KEY));
    let mut r = Refresher::default();
    let now = Instant::now();
    r.pass_with(ws, &cfg(&[("gwt-c", "file:/k/c"), ("gwt-d", "file:/k/a")]), now, &fake);
    assert!(base_dir(ws).join("gwt-d").exists());
    r.pass_with(ws, &cfg(&[("gwt-c", "file:/k/c")]), now, &fake);
    assert!(!base_dir(ws).join("gwt-d").exists());
    assert!(base_dir(ws).join("gwt-c").exists());
    r.pass_with(ws, &json!({}), now, &fake);
}

// ---------------------------------------------------------------------------
// Routing
// ---------------------------------------------------------------------------

#[test]
fn a_live_profile_routes_reads_as_the_gateway_reader() {
    let tmp = tempfile::tempdir().unwrap();
    let live = |o: &str| (o == "gwt-route").then(|| tmp.path().to_path_buf());
    let now = SystemTime::now();
    let req = RouteRequest::gate("GWT-Route/repo", None, Resource::Core);
    let d = decide(&req, now, &live).unwrap();
    assert_eq!(
        d,
        RouteDecision::Reader {
            dir: tmp.path().to_path_buf(),
            app_id: GATEWAY_APP_ID.into(),
            placement: Placement::Home,
        }
    );
    // Another forge host, another owner: no gateway.
    let ghe = RouteRequest::gate("gwt-route/repo", Some("ghe.example.com"), Resource::Core);
    assert!(decide(&ghe, now, &live).is_none());
    let other = RouteRequest::gate("someone/repo", None, Resource::Core);
    assert!(decide(&other, now, &live).is_none());
    // A withdrawal (after a failure through the reader chain) takes it out.
    crate::forge_identity::withdraw_reader_for_repo_until(
        GATEWAY_APP_ID,
        "gwt-route/withdrawn",
        now + Duration::from_secs(60),
    );
    let w = RouteRequest::gate("gwt-route/withdrawn", None, Resource::Core);
    assert!(decide(&w, now, &live).is_none());
}

/// Break-glass (2am#4367 P4): with `forge.gateway` unset the router is
/// exactly today's — the same answer as `forge_identity::route_read` for
/// every request — even when a previous run left profiles on disk, and no
/// agent is told about a gateway.
#[test]
fn with_the_gateway_unset_routing_is_byte_identical_to_today() {
    in_a_child_process("with_the_gateway_unset_routing_is_byte_identical_to_today_child");
}

/// The body of [`with_the_gateway_unset_routing_is_byte_identical_to_today`],
/// in its own process: it moves the shared `DAEMON` singleton (#14775).
#[test]
#[ignore = "run in a child process by with_the_gateway_unset_routing_is_byte_identical_to_today"]
fn with_the_gateway_unset_routing_is_byte_identical_to_today_child() {
    let _serial = serial();
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path();
    let leftover = base_dir(ws).join("gwt-bg");
    publish_profile(&leftover, KEY, "gw.example.com").unwrap();
    let mut r = Refresher::default();
    let fake = Fake::new(Some(GhVersion(2, 102, 0))).key("/k/a", Ok(KEY));
    let off = json!({"forge": {"githubApp": {"appId": "1"}}});
    assert_eq!(r.pass_with(ws, &off, Instant::now(), &fake), PassOutcome::Off);
    assert!(!base_dir(ws).exists(), "leftover profiles are removed");
    assert_eq!(*fake.reads.borrow(), 0);
    let now = SystemTime::now();
    for (repo, host, res) in [
        ("gwt-bg/repo", None, Resource::Core),
        ("gwt-bg/repo", Some("github.com"), Resource::Graphql),
        ("rjwalters/loom", None, Resource::Search),
    ] {
        let req = RouteRequest::gate(repo, host, res).affinity(Some("k"));
        assert_eq!(route_read(&req, now), crate::forge_identity::route_read(&req, now), "{repo}");
        assert_eq!(crate::gh_invocation::read_router(false)(&req, now), route_read(&req, now));
    }
    assert_eq!(profile_for("gwt-bg"), None);
    assert!(!any_live(), "the agent front does no gateway work at all");
    assert_eq!(agent_env()[..2], [(NO_UPDATE_NOTIFIER_ENV, Some("1".into())), (DIR_ENV, None)]);
    assert_eq!(agent_env()[2].0, crate::forge_identity::FRONT_ROOT_ENV);
}

/// #17514: a front or CLI started during a recorded outage adopts its base
/// all the same, so on a host with no reader pool behind it the gateway is
/// *withdrawn* — the read is shed — never absent, which is "no pool" and
/// reads on the writer. In its own process: it moves the shared `FRONT`.
#[test]
fn a_recorded_outage_withdraws_a_configured_gateway_instead_of_removing_it() {
    in_a_child_process(
        "a_recorded_outage_withdraws_a_configured_gateway_instead_of_removing_it_child",
    );
}

/// The body of
/// [`a_recorded_outage_withdraws_a_configured_gateway_instead_of_removing_it`].
#[test]
#[ignore = "run in a child process by a_recorded_outage_withdraws_a_configured_gateway_instead_of_removing_it"]
fn a_recorded_outage_withdraws_a_configured_gateway_instead_of_removing_it_child() {
    let _serial = serial();
    forget_inherited_credentials();
    let tmp = tempfile::tempdir().unwrap();
    let gh = tmp.path().join("gh");
    std::fs::write(&gh, "").unwrap();
    let base = published(tmp.path(), &gh);
    std::env::set_var(DIR_ENV, &base);
    enable_front(&gh);
    // No workspace and no reader root: there is no reader pool at all.
    let acme = RouteRequest::gate("acme/r", None, Resource::Core);
    let someone = RouteRequest::gate("someone/r", None, Resource::Core);
    let enterprise = RouteRequest::gate("acme/r", Some("enterprise.example"), Resource::Core);
    let gateway = |d: &RouteDecision| matches!(d, RouteDecision::Reader { ref app_id, .. } if app_id == GATEWAY_APP_ID);
    let now = SystemTime::now();
    assert!(gateway(&route_read(&acme, now)), "{:?}", route_read(&acme, now));
    assert_eq!(profile_for("Acme"), Some(base.join("acme")));
    assert_eq!(profile_status("Acme"), ProfileStatus::Published(base.join("acme")));
    assert_eq!(route_read(&someone, now), RouteDecision::NoPool);
    assert_eq!(route_read(&enterprise, now), RouteDecision::NoPool);

    outage::note_front_outage(&base);
    let now = SystemTime::now();
    assert!(adopted(), "the base is adopted through the outage");
    assert!(!any_live(), "but nothing is live in it");
    assert_eq!(profile_for("Acme"), None, "no live profile during the outage");
    assert_eq!(profile_status("Acme"), ProfileStatus::Published(base.join("acme")));
    assert_eq!(profile_status("Someone"), ProfileStatus::Unconfigured);
    let RouteDecision::Exhausted { until, cause } = route_read(&acme, now) else {
        panic!(
            "a withdrawn gateway with no pool behind it must exhaust, got {:?}",
            route_read(&acme, now)
        );
    };
    assert_eq!(cause, ExhaustCause::Withdrawn);
    assert!(
        until > now && until <= now + crate::forge_read_pool::DEFAULT_WITHDRAWAL,
        "until {until:?}"
    );
    // The window is the marker's own.
    assert_eq!(outage::front_outage_until(&base, now), Some(until));
    assert_eq!(outage::front_outage_until(&base, until), None);
    assert_eq!(route_read(&enterprise, now), RouteDecision::NoPool);
    // An owner with no gateway profile keeps today's answer: for it the
    // writer is still the only credential there is.
    assert_eq!(route_read(&someone, now), RouteDecision::NoPool);
    // Past the window the base is live again.
    assert!(gateway(&route_read(&acme, until)));
}

/// A fleet store can preserve the operator's mixed-case repository name.
/// Its production transport must detect the lowercase gateway profile even
/// when it starts during an outage. In its own process to isolate FRONT.
#[test]
fn a_mixed_case_fleet_store_owner_sheds_during_a_front_outage() {
    in_a_child_process("a_mixed_case_fleet_store_owner_sheds_during_a_front_outage_child");
}

#[test]
#[ignore = "run in a child process by a_mixed_case_fleet_store_owner_sheds_during_a_front_outage"]
fn a_mixed_case_fleet_store_owner_sheds_during_a_front_outage_child() {
    use crate::fleet_store::{fetch::Transport, gh::GhTransport};

    let _serial = serial();
    forget_inherited_credentials();
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path();
    let gh = ws.join("gh");
    let log = ws.join("calls.log");
    std::fs::write(
        &gh,
        format!(
            r#"#!/bin/sh
case "$GH_CONFIG_DIR" in
  */store-owner)
    echo gateway >> '{0}'
    printf 'HTTP/2.0 502 Bad Gateway\r\n\r\n'
    exit 1;;
esac
echo direct >> '{0}'
printf 'HTTP/2.0 200 OK\r\n\r\n{{}}'
"#,
            log.display()
        ),
    )
    .unwrap();
    set_mode(&gh, 0o755);
    let base = published(ws, &gh);
    std::fs::write(ws.join(".loom/config.json"), r#"{"forge":{"identities":{"readers":[]}}}"#)
        .unwrap();
    std::env::set_var(DIR_ENV, &base);
    std::env::set_var("LOOM_GH_BIN", &gh);
    enable_front(&gh);

    let repo = "Store-Owner/fleet-state";
    let path = "repos/Store-Owner/fleet-state/contents/fleet.json";
    let transport = GhTransport::new(ws, repo);
    let profile = base.join("store-owner");
    publish_profile(&profile, KEY, "gw.example.com").unwrap();
    let err = transport.get(path, None, None).unwrap_err();
    assert!(err.to_string().contains("was shed"), "{err:#}");
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "gateway\n");

    outage::note_front_outage(&base);
    let during_outage = GhTransport::new(ws, repo);
    let err = during_outage.get(path, None, None).unwrap_err();
    assert!(err.to_string().contains("was shed"), "{err:#}");
    assert!(during_outage.last_credential().is_none());
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "gateway\n");

    // The test-only constructor must ignore the adopted gateway altogether.
    let isolated = GhTransport::with_test_readers(
        ws,
        repo,
        false,
        Box::new(|| None),
        Box::new(|_, _, _, _| {}),
    );
    assert_eq!(isolated.get(path, None, None).unwrap().status, 200);
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "gateway\ndirect\n");

    // This legacy publication lacks a policy marker. Removing its profile
    // restores the direct route on the very same transport; new publications
    // retain their configured owner policy until it is explicitly removed.
    std::fs::remove_file(profile.join("hosts.yml")).unwrap();
    assert_eq!(during_outage.get(path, None, None).unwrap().status, 200);
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "gateway\ndirect\ndirect\n");
}

#[test]
fn a_gateway_coverage_refusal_sheds_subsequent_reads_of_only_that_repo() {
    in_a_child_process("a_gateway_coverage_refusal_sheds_subsequent_reads_of_only_that_repo_child");
}

#[test]
#[ignore = "runs in a child process with its own gateway and withdrawal table"]
fn a_gateway_coverage_refusal_sheds_subsequent_reads_of_only_that_repo_child() {
    use crate::gh_invocation::{AccessIntent, GhCompletion, GhInvocation, GhTarget, Operation};

    forget_inherited_credentials();
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("calls.log");
    let gh = tmp.path().join("gh-stub");
    std::fs::write(
        &gh,
        format!(
            r#"#!/bin/sh
echo "${{GH_CONFIG_DIR:-direct}} $*" >> '{}'
case "$GH_CONFIG_DIR $*" in
  */acme*repos/acme/blocked/*)
    echo 'gh: Resource not accessible by integration (HTTP 403)' >&2
    exit 1;;
esac
echo '{{}}'
"#,
            log.display()
        ),
    )
    .unwrap();
    set_mode(&gh, 0o755);
    let base = published(tmp.path(), &gh);
    std::env::set_var(DIR_ENV, &base);
    enable_front(&gh);
    let read = |repo: &str| {
        GhInvocation::new(
            Operation::new("issue.view"),
            AccessIntent::Read,
            GhTarget::repo(repo).unwrap(),
            Duration::from_secs(10),
        )
        .program(&gh)
        .args(["api".into(), format!("repos/{repo}/issues/1")])
        .execute()
        .unwrap()
    };
    for _ in 0..2 {
        let result = read("acme/blocked");
        assert!(matches!(result, GhCompletion::Shed { .. }), "{result:?}");
    }
    let now = SystemTime::now();
    let held_repo = RouteRequest::gate("acme/blocked", None, Resource::Core);
    let until = crate::forge_identity::repo_withdrawn_until(GATEWAY_APP_ID, "acme/blocked", now)
        .expect("the coverage refusal held this repository");
    assert_eq!(
        route_read(&held_repo, now),
        RouteDecision::Exhausted {
            until,
            cause: ExhaustCause::Withdrawn
        }
    );
    assert!(matches!(route_read(&held_repo, until), RouteDecision::Reader { .. }));
    let result = read("acme/covered");
    assert!(
        matches!(result, GhCompletion::Captured(crate::proc_exec::Completion::Exited(out)) if out.status.success())
    );
    let profile = base.join("acme");
    let profile = profile.display();
    assert_eq!(std::fs::read_to_string(log).unwrap(),
        format!("{profile} api repos/acme/blocked/issues/1\n{profile} api repos/acme/covered/issues/1\n"));
}

/// #17514, the daemon's half: `forge.gateway` set, no reader in
/// `forge.identities`. A gateway withdrawn for an outage is an exhaustion
/// until its window ends — never "no pool" — and the facade's read chain
/// sheds the read without a request. In its own process: it publishes into
/// the shared `DAEMON` singleton.
#[test]
fn a_withdrawn_gateway_with_no_reader_pool_sheds_the_read_in_the_daemon() {
    in_a_child_process(
        "a_withdrawn_gateway_with_no_reader_pool_sheds_the_read_in_the_daemon_child",
    );
}

/// The body of
/// [`a_withdrawn_gateway_with_no_reader_pool_sheds_the_read_in_the_daemon`].
#[test]
#[ignore = "run in a child process by a_withdrawn_gateway_with_no_reader_pool_sheds_the_read_in_the_daemon"]
fn a_withdrawn_gateway_with_no_reader_pool_sheds_the_read_in_the_daemon_child() {
    use crate::gh_invocation::{AccessIntent, GhCompletion, GhInvocation, GhTarget, Operation};
    let _serial = serial();
    forget_inherited_credentials();
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path();
    let config = cfg(&[("gwt-a", "file:/k/a")]);
    let fake = Fake::new(Some(GhVersion(2, 102, 0))).key("/k/a", Ok(KEY));
    let mut r = Refresher::default();
    assert!(matches!(
        r.pass_with(ws, &config, Instant::now(), &fake),
        PassOutcome::Published { .. }
    ));
    assert_eq!(profile_for("GWT-A"), Some(base_dir(ws).join("gwt-a")));
    // No workspace root in this process: there is no reader pool at all.
    let req = RouteRequest::gate("gwt-a/r", None, Resource::Core);
    let now = SystemTime::now();
    assert!(matches!(
        route_read(&req, now),
        RouteDecision::Reader { ref app_id, .. } if app_id == GATEWAY_APP_ID
    ));

    let until = now + Duration::from_secs(60);
    crate::forge_read_pool::withdraw_until(GATEWAY_APP_ID, until);
    assert_eq!(
        route_read(&req, now),
        RouteDecision::Exhausted {
            until,
            cause: ExhaustCause::Withdrawn
        },
        "a withdrawn gateway is not 'no pool'"
    );
    // A hand-rolled `gh` that logs its `GH_CONFIG_DIR`: nothing may reach it.
    let log = tmp.path().join("calls.log");
    let gh = tmp.path().join("gh-stub");
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\necho \"${{GH_CONFIG_DIR:-writer}}\" >> '{}'\necho '{{}}'\n",
            log.display()
        ),
    )
    .unwrap();
    set_mode(&gh, 0o755);
    let out = GhInvocation::new(
        Operation::new("issue.view"),
        AccessIntent::Read,
        GhTarget::repo("gwt-a/r").unwrap(),
        Duration::from_secs(10),
    )
    .program(&gh)
    .args(["api".to_string(), "repos/gwt-a/r/issues/1".to_string()])
    .execute()
    .unwrap();
    assert!(matches!(out, GhCompletion::Shed { .. }), "{out:?}");
    assert!(
        std::fs::read_to_string(&log).unwrap_or_default().is_empty(),
        "a request was sent"
    );
    teardown(&base_dir(ws));
}

/// Run the actual fleet startup pass with no reader roster. Each boot gets
/// its own daemon singletons, home, store cache and stubbed forge.
#[test]
fn fleet_startup_reads_follow_the_configured_gateway_policy() {
    for (configured, key_available, expected) in [
        (true, false, None),
        (true, true, Some("gateway")),
        (false, false, Some("writer")),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("workspace");
        std::fs::create_dir_all(ws.join(".loom")).unwrap();
        let key = tmp.path().join("fixture-key");
        if key_available {
            std::fs::write(&key, KEY).unwrap();
            set_mode(&key, 0o600);
        }
        let mut config = json!({"fleet": {"repo": "Gwt-A/store"}});
        if configured {
            config["forge"] =
                cfg(&[("gwt-a", &format!("file:{}", key.display()))])["forge"].clone();
        }
        std::fs::write(ws.join(".loom/config.json"), config.to_string()).unwrap();
        let gh = tmp.path().join("gh");
        std::fs::write(
            &gh,
            r#"#!/bin/sh
if [ "$1" = --version ]; then echo 'gh version 2.102.0'; exit 0; fi
case "$GH_CONFIG_DIR" in
  */gh-config-gateway/gwt-a) echo gateway ;;
  *) echo writer ;;
esac >> "$HOME/calls.log"
printf 'HTTP/2.0 200 OK\r\n\r\n{}'
"#,
        )
        .unwrap();
        set_mode(&gh, 0o755);
        let child = "fleet_startup_reads_child";
        let mut cmd = gateway_child(child);
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", tmp.path())
            .env("LOOM_CONFIG_DEFAULTS_FILE", tmp.path().join("defaults.json"))
            .env("LOOM_GH_BIN", gh)
            .env("LOOM_HOST_ID", "test-host")
            .current_dir(&ws);
        assert_gateway_child(child, &mut cmd);
        let calls = std::fs::read_to_string(tmp.path().join("calls.log")).unwrap_or_default();
        if let Some(route) = expected {
            assert!(!calls.is_empty() && calls.lines().all(|c| c == route), "{route}: {calls:?}");
        } else {
            assert!(calls.is_empty(), "startup used a credential: {calls:?}");
        }
    }
}

#[tokio::test]
#[ignore = "run with an isolated home by fleet_startup_reads_follow_the_configured_gateway_policy"]
async fn fleet_startup_reads_child() {
    let workspace = std::env::current_dir().unwrap();
    let publisher = DaemonPublisher::new(&workspace);
    let started = crate::fleet_sync::start(&workspace, None, publisher)
        .await
        .unwrap();
    assert_eq!(started.repo, "Gwt-A/store");
}

#[test]
fn a_failed_profile_refresh_keeps_the_owners_read_policy_off_the_writer() {
    in_a_child_process(
        "a_failed_profile_refresh_keeps_the_owners_read_policy_off_the_writer_child",
    );
}

/// The body of
/// [`a_failed_profile_refresh_keeps_the_owners_read_policy_off_the_writer`].
#[test]
#[ignore = "run in a child process by a_failed_profile_refresh_keeps_the_owners_read_policy_off_the_writer"]
fn a_failed_profile_refresh_keeps_the_owners_read_policy_off_the_writer_child() {
    let _serial = serial();
    forget_inherited_credentials();
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path();
    let gh = ws.join("gh");
    let log = ws.join("calls.log");
    std::fs::write(
        &gh,
        format!(
            r#"#!/bin/sh
case "$GH_CONFIG_DIR" in
  */gh-config-gateway/*) echo gateway >> '{0}' ;;
  *) echo direct >> '{0}' ;;
esac
printf 'HTTP/2.0 200 OK\r\n\r\n[]'
"#,
            log.display()
        ),
    )
    .unwrap();
    set_mode(&gh, 0o755);
    std::env::set_var("LOOM_GH_BIN", &gh);
    std::env::set_var("LOOM_LISTING_CACHE_DIR", ws.join("cache"));
    std::env::remove_var("GH_HOST");

    // Observe the refresh at the second lookup: the first profile has
    // already been removed when its lookup fails.
    struct Observed<'a> {
        fake: Fake,
        gh: &'a Path,
        on_second: &'a dyn Fn(),
    }

    impl Deps for Observed<'_> {
        fn gh(&self, _: &Path) -> Option<(PathBuf, GhVersion)> {
            Some((self.gh.to_path_buf(), MIN_GH_VERSION))
        }

        fn read_key(&self, r: &KeyRef, aws: &AwsAccess<'_>) -> Result<String, String> {
            if r == &KeyRef::File("/k/b".into()) {
                (self.on_second)();
            }
            self.fake.read_key(r, aws)
        }
    }

    let config = cfg(&[("gwt-a", "file:/k/a"), ("gwt-b", "file:/k/b")]);
    let ok = || Observed {
        fake: Fake::new(Some(MIN_GH_VERSION))
            .key("/k/a", Ok(KEY))
            .key("/k/b", Ok(KEY)),
        gh: &gh,
        on_second: &|| {},
    };
    let inside_refresh = || {
        assert!(!base_dir(ws).join("gwt-a/hosts.yml").exists());
        assert_refresh_read_routes(ws, None);
        // An independently launched process during the refresh also sheds.
        check_refresh_child(ws, None);
    };
    let partial = Observed {
        fake: Fake::new(Some(MIN_GH_VERSION))
            .key("/k/a", Err("throttled"))
            .key("/k/b", Ok(KEY)),
        gh: &gh,
        on_second: &inside_refresh,
    };
    let all_failed = Observed {
        fake: Fake::new(Some(MIN_GH_VERSION))
            .key("/k/a", Err("throttled"))
            .key("/k/b", Err("throttled")),
        gh: &gh,
        on_second: &inside_refresh,
    };
    let mut r = Refresher::default();
    let t0 = Instant::now();
    let republish = Duration::from_secs(24 * 3600);
    assert!(matches!(r.pass_with(ws, &config, t0, &ok()), PassOutcome::Published { .. }));
    assert_refresh_read_routes(ws, Some("gateway"));
    check_refresh_child(ws, Some("gateway"));

    let later = t0 + republish;
    assert!(matches!(
        r.pass_with(ws, &config, later, &partial),
        PassOutcome::Published { ref failed, .. } if failed == &["gwt-a".to_string()]
    ));
    assert_refresh_read_routes(ws, None);
    check_refresh_child(ws, None);
    assert!(profile_for("gwt-b").is_some());

    // Even with zero usable profiles, a child must inherit the read policy.
    let later = later + republish;
    assert!(matches!(
        r.pass_with(ws, &config, later, &all_failed),
        PassOutcome::Published { ref owners, ref failed } if owners.is_empty() && failed.len() == 2
    ));
    assert_refresh_read_routes(ws, None);
    check_refresh_child(ws, None);

    // Recovery restores gateway reads; explicitly removing the configuration
    // restores the direct route, even for a child with the former base.
    let recovered = later + republish;
    assert!(matches!(
        r.pass_with(ws, &config, recovered, &ok()),
        PassOutcome::Published { .. }
    ));
    assert_refresh_read_routes(ws, Some("gateway"));
    check_refresh_child(ws, Some("gateway"));
    // A failed version probe revokes every credential, even if the key
    // file and executable are still there. Neither the daemon nor a newly
    // spawned CLI may spend the writer while waiting for a successful probe.
    let failed_probe = Fake::new(None);
    let next = recovered + republish;
    assert_eq!(r.pass_with(ws, &config, next, &failed_probe), PassOutcome::GhTooOld(None));
    assert_eq!(*failed_probe.reads.borrow(), 0);
    assert!(!base_dir(ws).join("gwt-a/hosts.yml").exists());
    assert!(!base_dir(ws).join(publish::GH_MARKER).exists());
    // A left-over credential file alone can never authorize an unverified gh.
    publish_profile(&base_dir(ws).join("gwt-a"), KEY, "gw.example.com").unwrap();
    assert_refresh_read_routes(ws, None);
    check_refresh_child(ws, None);
    assert!(matches!(
        r.pass_with(ws, &config, next + republish, &ok()),
        PassOutcome::Published { .. }
    ));
    assert_refresh_read_routes(ws, Some("gateway"));
    check_refresh_child(ws, Some("gateway"));
    let _ = r.pass_with(ws, &json!({}), next + republish, &ok());
    assert_refresh_read_routes(ws, Some("direct"));
    check_refresh_child(ws, Some("direct"));
}

fn check_refresh_child(ws: &Path, expected: Option<&str>) {
    let exported = agent_env()[1].1.clone();
    if expected == Some("direct") {
        assert_eq!(exported, None);
    } else {
        assert_eq!(exported, Some(base_dir(ws).into_os_string()));
    }
    // An old session may still have the old base in its environment after
    // the configuration is explicitly removed.
    let child = "refresh_read_routes_in_fresh_cli_child";
    let mut cmd = gateway_child(child);
    cmd.env(DIR_ENV, exported.unwrap_or_else(|| base_dir(ws).into_os_string()))
        .env("LOOM_GATEWAY_TEST_WS", ws)
        .env("LOOM_GATEWAY_TEST_EXPECT", expected.unwrap_or("shed"));
    assert_gateway_child(child, &mut cmd);
}

#[test]
#[ignore = "run in a fresh child during a_failed_profile_refresh_keeps_the_owners_read_policy_off_the_writer"]
fn refresh_read_routes_in_fresh_cli_child() {
    let ws = PathBuf::from(std::env::var_os("LOOM_GATEWAY_TEST_WS").unwrap());
    let expected = std::env::var("LOOM_GATEWAY_TEST_EXPECT").unwrap();
    enable_cli_reads();
    assert_refresh_read_routes(&ws, (expected != "shed").then_some(expected.as_str()));
}

fn assert_refresh_read_routes(ws: &Path, expected: Option<&str>) {
    use crate::fleet_store::{fetch::Transport, gh::GhTransport};
    use crate::forge_etag_store::ReadShed;
    use crate::gh_invocation::{AccessIntent, GhCompletion, GhInvocation, GhTarget, Operation};

    let gh = ws.join("gh");
    let log = ws.join("calls.log");
    let calls = || std::fs::read_to_string(&log).unwrap_or_default();
    let before = calls();
    let repo = "GWT-A/r";
    let req = RouteRequest::gate(repo, None, Resource::Core);
    let now = SystemTime::now();
    let route = route_read(&req, now);
    let other = RouteRequest::gate("unconfigured/r", None, Resource::Core);
    assert_eq!(route_read(&other, now), RouteDecision::NoPool);
    match expected {
        Some("gateway") => assert!(matches!(route, RouteDecision::Reader { .. }), "{route:?}"),
        Some("direct") => assert_eq!(route, RouteDecision::NoPool),
        _ => assert!(matches!(route, RouteDecision::Exhausted { .. }), "{route:?}"),
    }
    let out = GhInvocation::new(
        Operation::new("issue.view"),
        AccessIntent::Read,
        GhTarget::repo(repo).unwrap(),
        Duration::from_secs(5),
    )
    .program(&gh)
    .current_dir(ws)
    .args(["api", "repos/GWT-A/r/issues/1"])
    .execute()
    .unwrap();
    let listing = crate::forge_pull_listing::list_open_pulls_cached_within(
        "test.gateway.refresh",
        &gh,
        Some(ws),
        Some(repo),
        1,
        Some(Duration::from_secs(5)),
    );
    let store = GhTransport::new(ws, repo);
    let reply = store.get("repos/GWT-A/r/contents/fleet.json", None, None);
    let after = calls();
    let new_calls: Vec<_> = after.strip_prefix(&before).unwrap().lines().collect();
    if let Some(expected) = expected {
        assert!(matches!(out, GhCompletion::Captured(_)), "{out:?}");
        assert!(listing.is_ok(), "{listing:?}");
        assert_eq!(reply.unwrap().status, 200);
        assert_eq!(new_calls, [expected; 3]);
    } else {
        assert!(matches!(out, GhCompletion::Shed { .. }), "{out:?}");
        assert!(listing.unwrap_err().downcast_ref::<ReadShed>().is_some());
        assert!(reply.unwrap_err().to_string().contains("shed"));
        assert!(new_calls.is_empty(), "{new_calls:?}");
    }
}

#[test]
fn conditional_listing_withdrawal_survives_process_exit() {
    for fault in ["timeout", "http"] {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let gh = ws.join("gh");
        let log = ws.join("calls.log");
        let failure = if fault == "timeout" {
            "sleep 10"
        } else {
            "printf 'HTTP/2.0 502 Bad Gateway\r\nx-github-proxy-version: 1\r\n\r\n'; exit 1"
        };
        std::fs::write(
            &gh,
            format!("#!/bin/sh\necho \"$GH_CONFIG_DIR\" >> '{}'\n{failure}\n", log.display()),
        )
        .unwrap();
        set_mode(&gh, 0o755);
        let base = published(ws, &gh);
        set_mode(&base, 0o500);
        // Both processes adopt the same publication. Use an exact child run
        // to isolate their escalation counters and adopted base. The worker
        // can write its cache while the credential publication is read-only.
        let run = |count: &str| {
            let mut cmd = gateway_child("conditional_listing_withdrawal_child");
            cmd.env(DIR_ENV, &base)
                .env("LOOM_GH_BIN", &gh)
                .env("LOOM_GATEWAY_TEST_WS", ws)
                .env("LOOM_GATEWAY_TEST_COUNT", count)
                .env("LOOM_LISTING_CACHE_DIR", ws.join("cache"))
                .env("XDG_CACHE_HOME", ws.join("cache"))
                .env_remove(crate::forge_identity::FRONT_ROOT_ENV)
                .env_remove("GH_HOST")
                .env_remove("GH_CONFIG_DIR");
            assert_gateway_child("conditional_listing_withdrawal_child", &mut cmd);
        };
        run("4");
        let before = std::fs::read_to_string(&log).unwrap();
        run("1");
        set_mode(&base, 0o700);
        assert!(!base.join(outage::FRONT_OUTAGE).exists(), "{fault}");
        assert_eq!(before.lines().count(), 3, "{fault}: {before}");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), before, "{fault}");
    }
}

#[test]
#[ignore = "run in two fresh children by conditional_listing_withdrawal_survives_process_exit"]
fn conditional_listing_withdrawal_child() {
    let ws = PathBuf::from(std::env::var_os("LOOM_GATEWAY_TEST_WS").unwrap());
    let count: usize = std::env::var("LOOM_GATEWAY_TEST_COUNT")
        .unwrap()
        .parse()
        .unwrap();
    enable_cli_reads();
    for _ in 0..count {
        let err = crate::forge_pull_listing::list_open_pulls_cached_within(
            "test.gateway.withdrawal",
            &ws.join("gh"),
            Some(&ws),
            Some("acme/r"),
            1,
            Some(Duration::from_millis(250)),
        )
        .unwrap_err();
        assert!(
            err.downcast_ref::<crate::forge_etag_store::ReadShed>()
                .is_some(),
            "{err:#}"
        );
    }
}

/// #17515: the state every fleet host is in once the host-held reader keys
/// are removed (2AMLogic/2am#4815) — a gateway profile live for the owner and
/// no reader pool (this process records no workspace, as the
/// `loom-daemon release resolve` CLI does not). Run through the whole of
/// `GhInvocation::execute`, every release read runs once, on the writer: the
/// gateway is never offered, so never asked and never withdrawn, while an
/// ordinary read of the same owner goes to it.
#[test]
fn release_reads_stay_off_a_live_gateway_and_read_on_the_writer() {
    in_a_child_process("release_reads_stay_off_a_live_gateway_and_read_on_the_writer_child");
}

/// The body of [`release_reads_stay_off_a_live_gateway_and_read_on_the_writer`],
/// in its own process: it moves the shared `DAEMON` singleton (#14775).
#[test]
#[ignore = "run in a child process by release_reads_stay_off_a_live_gateway_and_read_on_the_writer"]
fn release_reads_stay_off_a_live_gateway_and_read_on_the_writer_child() {
    use crate::cmd_out::CmdOutcome;
    use crate::gh_invocation::release_gateway_tests::{release_reads, REPO};
    use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation, ParentContext};
    use std::os::unix::fs::PermissionsExt;

    let _serial = serial();
    forget_inherited_credentials();
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path();
    let mut r = Refresher::default();
    let fake = Fake::new(Some(GhVersion(2, 102, 0))).key("/k/a", Ok(KEY));
    let live = json!({"forge": {"gateway": {
        "origin": "https://gw.example.com",
        "keyRefs": {"rel-gateway": "file:/k/a"}
    }}});
    let out = r.pass_with(ws, &live, Instant::now(), &fake);
    assert!(
        matches!(&out, PassOutcome::Published { ref failed, .. } if failed.is_empty()),
        "{out:?}"
    );
    let profile = profile_for("rel-gateway").expect("the owner's gateway profile is live");

    let log = ws.join("calls.log");
    let gh = ws.join("gh-stub");
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\necho \"${{GH_CONFIG_DIR:-writer}}\" >> '{}'\necho '{{}}'\nexit 0\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Per call: the gateway profile's directory, or the stub's own `writer`
    // (it ran with no `GH_CONFIG_DIR`, as the writer does here).
    let calls = || -> Vec<String> {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(|l| {
                if Path::new(l) == profile {
                    "gateway"
                } else {
                    l
                }
                .to_string()
            })
            .collect()
    };

    let reads = release_reads();
    for read in &reads {
        let out = read.invocation(&gh, ws).run();
        assert!(
            matches!(out, CmdOutcome::Ran(ref o) if o.status.success()),
            "{}: {out:?}",
            read.op
        );
    }
    assert_eq!(calls(), vec!["writer"; reads.len()], "never the gateway profile");

    // The gateway was live all along, and no release read withdrew it: an
    // ordinary read of the same owner goes to it now.
    let control = GhInvocation::new(
        Operation::new("issue.view"),
        AccessIntent::Read,
        GhTarget::None,
        Duration::from_secs(10),
    )
    .parent(ParentContext::Missing)
    .program(&gh)
    .current_dir(ws)
    .reader_repo(REPO)
    .args(["issue", "view", "7", "-R", REPO]);
    let out = control.run();
    assert!(matches!(out, CmdOutcome::Ran(ref o) if o.status.success()), "{out:?}");
    let calls = calls();
    assert_eq!(calls.last().map(String::as_str), Some("gateway"), "{calls:?}");
    assert!(
        calls[..reads.len()].iter().all(|c| c == "writer"),
        "the release reads stayed on the writer: {calls:?}"
    );
}

/// Remove the agent session's credential variables from THIS process, so a
/// fixture routes as a bare process: no inherited reader root, gateway base
/// or `GH_CONFIG_DIR`. For a child-process body only (one test per process).
fn forget_inherited_credentials() {
    for key in [
        "GH_CONFIG_DIR",
        crate::forge_identity::FRONT_ROOT_ENV,
        DIR_ENV,
    ] {
        std::env::remove_var(key);
    }
}

#[test]
fn route_labels_split_gateway_direct_reads_and_the_rest() {
    assert_eq!(route_label(CRED_KIND, true), "gateway");
    assert_eq!(route_label("writer", true), "direct_read");
    assert_eq!(route_label("reader", true), "direct_read");
    assert_eq!(route_label("writer", false), "direct");
    for r in ["gateway", "direct_read", "direct"] {
        assert!(ROUTES.contains(&r));
    }
}

fn matches_marker(base: &Path, gh: &Path) -> bool {
    publish::gh_marker_matches(base, gh, &OnceLock::new())
}

#[test]
fn a_front_routes_only_when_its_gh_is_the_checked_one() {
    let tmp = tempfile::tempdir().unwrap();
    let gh = tmp.path().join("gh");
    std::fs::write(&gh, "").unwrap();
    let other = tmp.path().join("gh-other");
    std::fs::write(&other, "").unwrap();
    std::fs::write(
        tmp.path().join("gh-ok"),
        std::fs::canonicalize(&gh)
            .unwrap()
            .to_string_lossy()
            .as_bytes(),
    )
    .unwrap();
    assert!(matches_marker(tmp.path(), &gh));
    assert!(!matches_marker(tmp.path(), &other));
    assert!(!matches_marker(&tmp.path().join("none"), &gh));
}

/// #17271: when a host's `.loom/gh-config-gateway` is bind-mounted into a
/// Linux session container from a host whose `gh` lives at a path that does
/// not exist inside the container (e.g. `/opt/homebrew/bin/gh` on macOS),
/// `gh_marker_matches` verifies the container's `gh --version >= 2.100.0`.
/// When the recorded path *does* exist, another `gh` is still rejected even
/// if it reports a recent version.
#[test]
fn gh_marker_cross_os_fallback_verifies_version_only_when_recorded_path_is_absent() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let fake_gh = |name: &str, version: &str, status: u8| {
        let p = tmp.path().join(name);
        let script = format!(
            r#"#!/bin/sh
set -eu
test "$#" = 1
test "$1" = --version
test "$GH_CONFIG_DIR" -ef "${{0%/*}}"
test "$GH_NO_UPDATE_NOTIFIER" = 1
test -z "${{GH_TOKEN+x}}${{GITHUB_TOKEN+x}}${{GH_ENTERPRISE_TOKEN+x}}${{GITHUB_ENTERPRISE_TOKEN+x}}"
echo 'gh version {version} (2026-10-01)'
exit {status}
"#
        );
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    let good_gh = fake_gh("gh-good", "2.102.0", 0);
    let old_gh = fake_gh("gh-old", "2.99.0", 0);
    let failed_gh = fake_gh("gh-failed", "2.102.0", 1);
    // Host path does not exist in this container: version probe decides.
    std::fs::write(tmp.path().join("gh-ok"), "/nonexistent-host/opt/homebrew/bin/gh").unwrap();
    assert!(matches_marker(tmp.path(), &good_gh));
    assert!(!matches_marker(tmp.path(), &old_gh));
    assert!(!matches_marker(tmp.path(), &failed_gh));
    // Host path DOES exist: a different binary is still refused even if >= 2.100.0.
    let existing = fake_gh("gh-recorded", "2.102.0", 0);
    std::fs::write(
        tmp.path().join("gh-ok"),
        std::fs::canonicalize(&existing)
            .unwrap()
            .to_string_lossy()
            .as_bytes(),
    )
    .unwrap();
    assert!(matches_marker(tmp.path(), &existing));
    assert!(!matches_marker(tmp.path(), &good_gh));
}

#[test]
fn uid_trusted_accepts_root_only_inside_container() {
    assert!(publish::uid_trusted(1000, 1000, false));
    assert!(!publish::uid_trusted(0, 1000, false));
    assert!(publish::uid_trusted(0, 1000, true));
    assert!(publish::uid_trusted(1000, 1000, true));
    assert!(!publish::uid_trusted(1001, 1000, true));
}

/// 2AMLogic/2am#4367: a CLI run by a host job routes through the daemon's
/// published profiles only on the front's terms: the variable is set, its
/// marker names the `gh` the facade will exec, and no front outage holds.
#[test]
fn a_cli_routes_only_through_a_checked_gh_and_outside_an_outage() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join(".loom").join(DIR_NAME);
    std::fs::create_dir_all(&base).unwrap();
    set_mode(&base, 0o700);
    let gh = tmp.path().join("gh");
    std::fs::write(&gh, "").unwrap();
    let other = tmp.path().join("gh-other");
    std::fs::write(&other, "").unwrap();
    std::fs::write(
        base.join("gh-ok"),
        std::fs::canonicalize(&gh)
            .unwrap()
            .to_string_lossy()
            .as_bytes(),
    )
    .unwrap();
    set_mode(&base.join("gh-ok"), 0o600);
    let env = Some(base.clone().into_os_string());
    let now = SystemTime::now();
    let gh_s = gh.to_str().unwrap();

    assert_eq!(cli_base(env.clone(), gh_s, now), Some(base.clone()));
    // Unset or empty: today's routing.
    assert_eq!(cli_base(None, gh_s, now), None);
    assert_eq!(cli_base(Some(OsString::new()), gh_s, now), None);
    // A different gh than the daemon checked: it might ignore api_host.
    assert_eq!(cli_base(env.clone(), other.to_str().unwrap(), now), None);
    // A gh that does not resolve (a bare name on no PATH entry).
    assert_eq!(cli_base(env.clone(), "loom-test-no-such-gh-binary", now), None);
    // A directory the daemon never published into.
    let empty = tmp.path().join(".loom").join("empty");
    std::fs::create_dir(&empty).unwrap();
    assert_eq!(cli_base(Some(empty.into_os_string()), gh_s, now), None);
    // A front outage the daemon or a front recorded holds for its window.
    outage::note_front_outage(&base);
    assert_eq!(cli_base(env.clone(), gh_s, now), None);
    assert_eq!(cli_base(env, gh_s, now + Duration::from_secs(3600)), Some(base));
}

/// #12389: inside an agent session the facade's `gh` is the front (a
/// `loom-daemon`), which execs the next `gh`. A CLI there checks the marker
/// against that one, not against the front, and finds nothing to check when
/// there is no next `gh`.
#[test]
fn a_cli_under_the_front_checks_the_gh_the_front_execs() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join(".loom").join(DIR_NAME);
    std::fs::create_dir_all(&base).unwrap();
    set_mode(&base, 0o700);
    let real = tmp.path().join("gh-real");
    std::fs::write(&real, "").unwrap();
    let shim = tmp.path().join("shim");
    std::fs::create_dir(&shim).unwrap();
    let front = tmp.path().join("loom-daemon");
    std::fs::write(&front, "").unwrap();
    std::os::unix::fs::symlink(&front, shim.join("gh")).unwrap();
    std::fs::write(
        base.join("gh-ok"),
        std::fs::canonicalize(&real)
            .unwrap()
            .to_string_lossy()
            .as_bytes(),
    )
    .unwrap();
    set_mode(&base.join("gh-ok"), 0o600);
    let env = Some(base.clone().into_os_string());
    let now = SystemTime::now();
    let via_front = shim.join("gh");
    let via_front = via_front.to_str().unwrap();

    let next = || Some(real.clone());
    assert_eq!(cli_base_with(env.clone(), via_front, &next).map(|f| f.base), Some(base.clone()));
    // Without the front lookup the front itself is checked, and fails.
    assert_eq!(cli_base(env.clone(), via_front, now), None);
    // A front with no `gh` behind it: nothing will answer, nothing routes.
    assert!(cli_base_with(env.clone(), via_front, &|| None).is_none());
    // The next `gh` is not the one the daemon checked.
    let other = tmp.path().join("gh-other");
    std::fs::write(&other, "").unwrap();
    assert!(cli_base_with(env, via_front, &|| Some(other.clone())).is_none());
}

fn set_mode(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A published base the way the daemon leaves it, with a `gh-ok` for `gh`.
fn published(root: &std::path::Path, gh: &std::path::Path) -> PathBuf {
    let base = root.join(".loom").join(DIR_NAME);
    let profile = base.join("acme");
    std::fs::create_dir_all(&profile).unwrap();
    set_mode(&base, 0o700);
    set_mode(&profile, 0o700);
    std::fs::write(profile.join("hosts.yml"), "github.com: {}").unwrap();
    set_mode(&profile.join("hosts.yml"), 0o600);
    std::fs::write(
        base.join("gh-ok"),
        std::fs::canonicalize(gh)
            .unwrap()
            .to_string_lossy()
            .as_bytes(),
    )
    .unwrap();
    set_mode(&base.join("gh-ok"), 0o600);
    base
}

/// A consumer's base comes from its environment, so the directory itself is
/// checked: the shape the daemon publishes, ours, closed to others, no links.
#[test]
fn a_front_or_cli_refuses_an_untrusted_base_or_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let gh = tmp.path().join("gh");
    std::fs::write(&gh, "").unwrap();
    let base = published(tmp.path(), &gh);
    let adopt =
        |b: &Path| adopted_base(Some(b.as_os_str().to_owned()), Some(gh.clone())).map(|f| f.base);
    assert_eq!(adopt(&base), Some(base.clone()));
    assert!(publish::safe_profile(&base.join("acme")));

    // A symlink to a valid published dir.
    let link_root = tmp.path().join("link");
    std::fs::create_dir_all(link_root.join(".loom")).unwrap();
    let link = link_root.join(".loom").join(DIR_NAME);
    std::os::unix::fs::symlink(&base, &link).unwrap();
    assert_eq!(adopt(&link), None);

    // Not named `.loom/gh-config-gateway`.
    let odd = tmp.path().join("elsewhere");
    let odd_gw = odd.join(".loom").join("gateway");
    std::fs::create_dir_all(&odd_gw).unwrap();
    set_mode(&odd_gw, 0o700);
    std::fs::copy(base.join("gh-ok"), odd_gw.join("gh-ok")).unwrap();
    assert_eq!(adopt(&odd_gw), None);
    let tmp_x = tmp.path().join("x").join(DIR_NAME);
    std::fs::create_dir_all(&tmp_x).unwrap();
    set_mode(&tmp_x, 0o700);
    std::fs::copy(base.join("gh-ok"), tmp_x.join("gh-ok")).unwrap();
    assert_eq!(adopt(&tmp_x), None);

    // Group- or world-writable base, profile dir or hosts.yml.
    for mode in [0o770, 0o777] {
        set_mode(&base, mode);
        assert_eq!(adopt(&base), None, "base {mode:o}");
        set_mode(&base, 0o700);
    }
    let profile = base.join("acme");
    let hosts = profile.join("hosts.yml");
    set_mode(&hosts, 0o666);
    assert!(!publish::safe_profile(&profile), "hosts.yml 666");
    set_mode(&hosts, 0o600);
    set_mode(&profile, 0o770);
    assert!(!publish::safe_profile(&profile), "profile 770");
    set_mode(&profile, 0o700);
    assert!(publish::safe_profile(&profile));

    // `hosts.yml` (or the owner dir) a symlink.
    let real = tmp.path().join("real-hosts.yml");
    std::fs::write(&real, "github.com: {}").unwrap();
    set_mode(&real, 0o600);
    std::fs::remove_file(&hosts).unwrap();
    std::os::unix::fs::symlink(&real, &hosts).unwrap();
    assert!(!publish::safe_profile(&profile));
    std::fs::remove_file(&hosts).unwrap();
    std::fs::rename(&real, &hosts).unwrap();
    let real_dir = tmp.path().join("real-acme");
    std::fs::rename(&profile, &real_dir).unwrap();
    std::os::unix::fs::symlink(&real_dir, &profile).unwrap();
    assert!(!publish::safe_profile(&profile));
}

/// The marker and the outage file are read by path: a symlink (to a copy
/// of a valid marker, or to a long-expired outage) is refused, as is a
/// writable marker, so no other file can answer for either.
#[test]
fn a_front_or_cli_refuses_a_linked_or_writable_marker_or_outage_file() {
    let tmp = tempfile::tempdir().unwrap();
    let gh = tmp.path().join("gh");
    std::fs::write(&gh, "").unwrap();
    let gh_s = gh.to_str().unwrap();
    let now = SystemTime::now();
    let adopt = |b: &std::path::Path| cli_base(Some(b.as_os_str().to_owned()), gh_s, now);

    let marked = published(&tmp.path().join("ws1"), &gh);
    assert_eq!(adopt(&marked), Some(marked.clone()));
    let copy = tmp.path().join("marker-copy");
    std::fs::copy(marked.join("gh-ok"), &copy).unwrap();
    std::fs::remove_file(marked.join("gh-ok")).unwrap();
    std::os::unix::fs::symlink(&copy, marked.join("gh-ok")).unwrap();
    assert_eq!(adopt(&marked), None, "a symlinked marker");

    let loose = published(&tmp.path().join("ws2"), &gh);
    set_mode(&loose.join("gh-ok"), 0o666);
    assert_eq!(adopt(&loose), None, "a 0666 marker");

    let outaged = published(&tmp.path().join("ws3"), &gh);
    let expired = tmp.path().join("long-ago");
    std::fs::write(&expired, "0").unwrap();
    std::os::unix::fs::symlink(&expired, outaged.join(outage::FRONT_OUTAGE)).unwrap();
    assert_eq!(adopt(&outaged), None, "a symlinked outage file");
    std::fs::remove_file(outaged.join(outage::FRONT_OUTAGE)).unwrap();
    assert_eq!(adopt(&outaged), Some(outaged.clone()));
    // An outage file the front itself writes (0600) is honoured, not refused.
    outage::note_front_outage(&outaged);
    assert_eq!(adopt(&outaged), None);
    assert_eq!(
        cli_base(Some(outaged.as_os_str().to_owned()), gh_s, now + Duration::from_secs(3600)),
        Some(outaged)
    );
}

/// #7818's leak class: a profile holds a live key, so its path must be
/// ignored by the deployed `.gitignore` block AND refused by every stager's
/// credential list, without either list naming it.
#[test]
fn a_profile_path_is_never_committable() {
    let path = format!(".loom/{DIR_NAME}/acme/hosts.yml");
    assert!(crate::init::is_credential_path(&path), "{path}");
    assert!(crate::init::is_credential_path(&format!(".loom/{DIR_NAME}/")));
    let tmp = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| crate::test_git_helpers::git_out(tmp.path(), args);
    assert!(git(&["init", "-q"]).status.success());
    crate::init::update_gitignore(tmp.path()).unwrap();
    for p in [path.as_str(), &format!(".loom/{DIR_NAME}/gh-ok")] {
        assert!(git(&["check-ignore", "-q", p]).status.success(), "{p} is not ignored");
    }
    // And no App-credential classifier mistakes it for one of its own.
    let dir = tmp.path().join(".loom").join(DIR_NAME).join("acme");
    assert_eq!(
        crate::forge_bucket_book::classify_dir(&dir),
        crate::forge_bucket_book::DirClass::Other
    );
    assert_eq!(owner_of_profile_dir(&dir).as_deref(), Some("acme"));
    assert_eq!(owner_of_profile_dir(&tmp.path().join(".loom/gh-config-by-owner/acme")), None);
}

/// `--include` stdout for `status` with `headers`.
fn included(status: u16, headers: &[&str], body: &str) -> String {
    let mut h = format!("HTTP/2.0 {status} X\r\n");
    for line in headers {
        h.push_str(line);
        h.push_str("\r\n");
    }
    format!("{h}\r\n{body}")
}

/// Only an outage the gateway itself signals withdraws it: a 5xx GitHub
/// returned through the relay, or a gh that failed before sending anything,
/// never does.
#[test]
fn only_an_outage_the_gateway_signals_withdraws_it() {
    use crate::forge_listing::parse_http_response;
    use outage::{http_status_in, is_outage};
    assert_eq!(http_status_in("gh: Bad Gateway (HTTP 502)"), Some(502));
    let check = |stdout: String, stderr: &str| {
        let r = parse_http_response(&stdout);
        is_outage(r.as_ref(), &stdout, stderr)
    };
    let version = "x-github-proxy-version: 0.4.0";
    // With headers.
    let own = included(502, &[version, "x-github-proxy-refusal: upstream_error"], "{}");
    assert!(check(own, "gh: HTTP 502"), "the gateway's own 502");
    let edge = included(502, &[], "<html>bad gateway</html>");
    assert!(check(edge, "gh: HTTP 502"), "no gateway header: the Worker was never reached");
    let relayed = included(502, &[version], r#"{"message":"Server Error"}"#);
    assert!(!check(relayed, "gh: HTTP 502"), "GitHub's 502 through the relay");
    let refused = included(403, &[version, "x-github-proxy-refusal: write_not_permitted"], "{}");
    assert!(!check(refused, "gh: HTTP 403"), "a refusal is an answer, not an outage");
    // Without headers: the body on stdout says whose 5xx it is.
    assert!(check(r#"{"error":"upstream_error","request_id":"abc"}"#.into(), "gh: HTTP 502"));
    assert!(!check(
        r#"{"message":"Server Error","documentation_url":"x"}"#.into(),
        "gh: HTTP 502"
    ));
    assert!(
        !check(String::new(), "gh: Bad Gateway (HTTP 502)"),
        "unmarked: not the gateway's"
    );
    assert!(check(String::new(), "gh: HTTP 522"), "a Cloudflare edge status");
    // No HTTP status at all: a transport error, or a gh that never sent.
    for stderr in [
        "Get \"https://gw/repos/a/b\": dial tcp: connection refused",
        "error connecting to gw.example.com: no such host",
    ] {
        assert!(check(String::new(), stderr), "{stderr}");
    }
    for stderr in [
        "unknown flag: --nope",
        "accepts at most 1 arg(s), received 2",
        "GraphQL: Could not resolve to an Issue with the number of 9.",
        "",
    ] {
        assert!(!check(String::new(), stderr), "{stderr}");
    }
    assert!(!check(included(404, &[version], "{}"), "gh: Not Found (HTTP 404)"));

    // Rerun vs withdraw: any 5xx reruns; only the gateway's own evidence
    // withdraws.
    use outage::{fault, Fault};
    let f = |stdout: String, stderr: &str| {
        let r = parse_http_response(&stdout);
        fault(r.as_ref(), &stdout, stderr)
    };
    assert_eq!(f(String::new(), "HTTP 500 (https://gw/graphql)"), Fault::Rerun);
    assert_eq!(f(included(502, &[version], "{}"), "gh: HTTP 502"), Fault::Rerun);
    assert_eq!(
        f(included(500, &[version, "x-github-proxy-refusal: misconfigured"], "{}"), ""),
        Fault::Withdraw
    );
    assert_eq!(f(String::new(), "dial tcp: connection refused"), Fault::Withdraw);
    assert_eq!(f(String::new(), "gh: Not Found (HTTP 404)"), Fault::None);
    assert_eq!(f(String::new(), "unknown flag: --nope"), Fault::None);
}

#[test]
fn a_front_outage_marker_holds_for_its_window() {
    let tmp = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    assert!(!outage::front_outage_active(tmp.path(), now));
    outage::note_front_outage(tmp.path());
    assert!(outage::front_outage_active(tmp.path(), now));
    assert!(!outage::front_outage_active(tmp.path(), now + Duration::from_secs(3600)));
    assert!(!outage::front_outage_active(&tmp.path().join("other-publication"), now));
    assert_eq!(mode(&outage::front_outage_path(tmp.path())), 0o600);
}

/// The canary's refs (fleet-gitops#276) parse, and an `ssm://` read always
/// names its region: configured first, then the AWS CLI's own env order.
#[test]
fn ssm_refs_parse_and_are_read_in_an_explicit_region() {
    let v = json!({"forge": {"gateway": {"origin": "https://github-proxy.example.com",
        "region": "us-east-1",
        "keyRefs": {
            "2AMLogic": "ssm:///github-proxy/profiles/relay-loom-worker-3-2amlogic/key",
            "rjwalters": "ssm:///github-proxy/profiles/relay-loom-worker-3-rjwalters/key"}}}});
    let (c, w) = parse(&v);
    let c = c.unwrap();
    assert!(w.is_empty(), "{w:?}");
    assert_eq!(
        c.key_refs["2amlogic"],
        KeyRef::Ssm("/github-proxy/profiles/relay-loom-worker-3-2amlogic/key".into())
    );
    assert_eq!(c.region.as_deref(), Some("us-east-1"));

    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_string())
        }
    };
    let none = env(&[]);
    let both = env(&[
        ("AWS_REGION", "eu-west-1"),
        ("AWS_DEFAULT_REGION", "us-west-2"),
    ]);
    let dflt = env(&[("AWS_DEFAULT_REGION", "us-west-2")]);
    assert_eq!(resolve_region(Some("us-east-1"), &both).as_deref(), Some("us-east-1"));
    assert_eq!(resolve_region(None, &both).as_deref(), Some("eu-west-1"));
    assert_eq!(resolve_region(None, &dflt).as_deref(), Some("us-west-2"));
    assert_eq!(resolve_region(None, &none), None);

    let args = ssm_args("/p/k", "us-east-1", None);
    let at = args.iter().position(|a| a == "--region").unwrap();
    assert_eq!(args[at + 1], "us-east-1");
    assert!(args.contains(&"--with-decryption".to_string()));

    // No region anywhere: refused before any AWS call, saying how to fix it.
    let err = KeyRef::Ssm("/p/k".into())
        .read(&AwsAccess::default(), CONFIG_KEY)
        .unwrap_err();
    assert!(err.contains("forge.gateway.region") && err.contains("AWS_REGION"), "{err}");

    let bad = json!({"forge": {"gateway": {"origin": "gw.example.com", "region": "US East",
        "keyRefs": {"acme": "ssm:///p"}}}});
    let (c, w) = parse(&bad);
    assert_eq!(c.unwrap().region, None);
    assert_eq!(w.len(), 1, "{w:?}");
}

/// An `ssm://` read runs as the host's instance role: every AWS identity
/// selector in the daemon's environment (a worker's `AWS_PROFILE=sccache`)
/// is removed from the child. `forge.gateway.awsProfile` is the one way to
/// name another profile, and it is passed as `--profile`.
#[test]
fn ssm_reads_use_the_instance_role_unless_a_profile_is_configured() {
    let cmd = ssm_command("/p/k", "us-east-1", None);
    let removed: Vec<String> = cmd
        .get_envs()
        .filter(|(_, v)| v.is_none())
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    for key in AWS_IDENTITY_ENV {
        if crate::aws_ssm::AWS_FILE_ENV.contains(key) {
            continue; // set to /dev/null, below
        }
        assert!(removed.iter().any(|r| r == key), "{key} reaches the aws child: {removed:?}");
    }
    // With no profile the shared files are /dev/null: no `default` profile
    // in ~/.aws can stand in for the instance role.
    for key in crate::aws_ssm::AWS_FILE_ENV {
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == *key && v == Some(std::ffi::OsStr::new("/dev/null"))),
            "{key}"
        );
    }
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(!args.iter().any(|a| a.starts_with("--profile")), "{args:?}");

    let named = ssm_command("/p/k", "us-east-1", Some("relay-reader"));
    let args: Vec<String> = named
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(args.contains(&"--profile=relay-reader".to_string()), "{args:?}");
    // The profile is named on the command line, so the environment can't
    // move it either.
    assert!(named
        .get_envs()
        .any(|(k, v)| k == "AWS_PROFILE" && v.is_none()));

    let v = json!({"forge": {"gateway": {"origin": "gw.example.com", "awsProfile": "relay-reader",
        "keyRefs": {"acme": "ssm:///p"}}}});
    assert_eq!(parse(&v).0.unwrap().aws_profile.name(), Some("relay-reader"));
    let bad = json!({"forge": {"gateway": {"origin": "gw.example.com", "awsProfile": "a b",
        "keyRefs": {"acme": "ssm:///p"}}}});
    let (c, w) = parse(&bad);
    assert_eq!((c.unwrap().aws_profile, w.len()), (AwsProfile::Invalid, 1));
}

#[test]
fn an_ssm_failure_names_the_exit_and_the_first_stderr_line() {
    assert_eq!(
        first_line("\n  An error occurred (AccessDeniedException) when calling the GetParameter operation: User: arn:x is not authorized\nmore"),
        "An error occurred (AccessDeniedException) when calling the GetParameter operation: User: arn:x is not authorized"
    );
    assert_eq!(first_line(""), "(no stderr)");
    assert_eq!(first_line(&"x".repeat(1000)).len(), 240);
}

/// #12207: a spawner that is not the daemon (`loom-daemon worker`) passes on
/// the gateway base it inherited, when it is still the shape the daemon
/// publishes, instead of stripping it from the agent it execs.
#[test]
fn a_non_daemon_spawner_passes_on_an_inherited_safe_base_only() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join(".loom").join(DIR_NAME);
    std::fs::create_dir_all(&base).unwrap();
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
    let marker = base.join("gh-ok");
    std::fs::write(&marker, "/usr/bin/gh").unwrap();
    std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o600)).unwrap();
    let inherited = Some(base.clone().into_os_string());
    assert_eq!(inherited_base(inherited.clone()), inherited);
    assert_eq!(inherited_base(None), None);
    assert_eq!(inherited_base(Some(OsString::new())), None);
    // Not the published shape: never passed on.
    assert_eq!(inherited_base(Some(tmp.path().as_os_str().to_os_string())), None);
    // A base another user could write to is not passed on either.
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o770)).unwrap();
    assert_eq!(inherited_base(inherited), None);
}
