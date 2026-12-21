#![allow(clippy::unwrap_used, clippy::panic)]
//! #15158: every `gh release …` read skips the forge gateway, decided from the
//! argv at the facade, so no site needs its own `.gateway_exempt()`.
//!
//! `forge_gateway` documents that releases never use it, and a refused asset
//! download classifies as `Failure::Credential`, which withdraws the gateway
//! for the whole owner (#15134). Which release reads the relay actually
//! refuses is not measured here; these tests pin the routing decision only.
//!
//! #17515: once the host-held reader keys are gone (2AMLogic/2am#4815) a host
//! has no reader for these `reader_only()` reads, and the gateway is never
//! offered, so each one takes the read chain's one exception — a host with
//! **no reader pool** reads on the target owner's writer. These tests pin
//! that route for every release read, that a reader pool still serves them,
//! and that an exhausted or unloadable roster is shed, never sent to the
//! writer. The whole of [`GhInvocation::execute`] under a live gateway is
//! exercised by
//! `forge_gateway::tests::release_reads_stay_off_a_live_gateway_and_read_on_the_writer`.

use super::*;
use crate::forge_identity::route::{self, RouteEnv, RoutingConfig};
use crate::forge_identity::{
    ExhaustCause, Failure, Identity, Placement, Roster, RouteDecision, RouteRequest, RoutingMode,
    Sidecar,
};
use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The repository every release read below names. Unique to this module: the
/// checksum retry's cooldowns and the router's withdrawal tables are
/// process-global, and `cargo test` runs every module in parallel threads.
pub(crate) const REPO: &str = "rel-gateway/loom";
const OWNER: &str = "rel-gateway";

/// One release read, as its site builds it.
#[derive(Debug, Clone)]
pub(crate) struct ReleaseRead {
    pub(crate) op: &'static str,
    args: Vec<String>,
    /// The site sets [`GhInvocation::gateway_exempt`] itself: a `gh api` argv
    /// the facade cannot recognise as a release read.
    site_exempt: bool,
}

/// Every release read the daemon makes: the five the fleet's telemetry
/// measured, then the three adjacent ones (#17515). `{repo}` is [`REPO`].
pub(crate) fn release_reads() -> Vec<ReleaseRead> {
    [
        // `release_resolve::resolve`: `gh release view --json tagName`
        (
            "release.latest",
            &["release", "view", "--json", "tagName", "-R", "{repo}"][..],
            false,
        ),
        // `release_resolve::asset_names_detailed`
        (
            "release.assets",
            &["release", "view", "v1", "--json", "assets", "-R", "{repo}"][..],
            false,
        ),
        // `release_resolve::fetch_published_at`
        (
            "release.published_at",
            &[
                "release",
                "view",
                "v1",
                "--json",
                "publishedAt",
                "-R",
                "{repo}",
            ][..],
            false,
        ),
        // `release_resolve::fetch_asset_sha256`: `gh api` by relative REST path
        ("release.checksum_lookup", &["api", "repos/{repo}/releases/tags/v1"][..], true),
        (
            "release.checksum",
            &[
                "api",
                "repos/{repo}/releases/assets/773",
                "--include",
                "-H",
                "Accept: application/octet-stream",
            ][..],
            true,
        ),
        // `release_resolve::walk_releases` (a host below the fleet floor)
        (
            "release.list",
            &[
                "release",
                "list",
                "--json",
                "tagName,isDraft,isPrerelease",
                "--limit",
                "30",
                "-R",
                "{repo}",
            ][..],
            false,
        ),
        // `daemon_update::artifact::gh_release_view`
        (
            "release.view",
            &["release", "view", "v1", "--json", "tagName", "-R", "{repo}"][..],
            false,
        ),
        // `release_fetch::download`
        (
            "release.download",
            &["release", "download", "v1", "-R", "{repo}", "-p", "x"][..],
            false,
        ),
    ]
    .into_iter()
    .map(|(op, args, site_exempt)| ReleaseRead {
        op,
        args: args.iter().map(|a| a.replace("{repo}", REPO)).collect(),
        site_exempt,
    })
    .collect()
}

impl ReleaseRead {
    /// The invocation the site builds: reader-only, running `program` in
    /// `cwd`, its route named for [`REPO`].
    pub(crate) fn invocation(&self, program: &Path, cwd: &Path) -> GhInvocation {
        let inv = GhInvocation::new(
            Operation::new(self.op),
            AccessIntent::Read,
            GhTarget::None,
            Duration::from_secs(10),
        )
        .parent(ParentContext::Missing)
        .program(program)
        .current_dir(cwd)
        .reader_repo(REPO)
        .args(self.args.iter().map(String::as_str))
        .reader_only();
        if self.site_exempt {
            inv.gateway_exempt()
        } else {
            inv
        }
    }
}

/// A reader-only read of [`REPO`], as every release site builds one.
fn read(op: &'static str, args: &[&str]) -> GhInvocation {
    GhInvocation::new(
        Operation::new(op),
        AccessIntent::Read,
        GhTarget::None,
        Duration::from_secs(1),
    )
    .reader_repo(REPO)
    .args(args)
    .reader_only()
}

/// A stub `gh` that logs the credential directory of each call and answers
/// `{}`.
struct Stub {
    tmp: tempfile::TempDir,
    log: PathBuf,
    gh: PathBuf,
}

fn stub() -> Stub {
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("calls.log");
    let gh = tmp.path().join("gh-stub");
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\necho \"${{GH_CONFIG_DIR:-}}\" >> '{}'\necho '{{}}'\nexit 0\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    Stub { tmp, log, gh }
}

impl Stub {
    /// The credential each call ran under: `reader` under `reader`, `writer`
    /// for any other directory or none.
    fn calls(&self, reader: &Path) -> Vec<&'static str> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|l| {
                if Path::new(l) == reader {
                    "reader"
                } else {
                    "writer"
                }
            })
            .collect()
    }

    fn read(&self, read: &ReleaseRead) -> GhInvocation {
        read.invocation(&self.gh, self.tmp.path())
    }

    /// Run `inv` through the real read chain against `lookup`. Returns the
    /// completion and the app ids it withdrew.
    fn run(
        &self,
        inv: GhInvocation,
        lookup: &dyn Fn(&RouteRequest<'_>) -> RouteDecision,
        now: SystemTime,
    ) -> (GhCompletion, Vec<String>) {
        let withdrawn = RefCell::new(Vec::new());
        let withdraw = |app: &str, _: &str, _: Failure, _: &str| {
            withdrawn.borrow_mut().push(app.to_string());
        };
        let done = inv.execute_routed_v2_at(&lookup, &withdraw, now).unwrap();
        (done, withdrawn.into_inner())
    }
}

fn is_shed(done: &GhCompletion) -> bool {
    matches!(done, GhCompletion::Shed { .. })
}

/// The read router the facade hands the chain ([`read_router`]).
type Router = fn(&RouteRequest<'_>, SystemTime) -> RouteDecision;

#[test]
fn every_release_read_is_reader_only_and_skips_the_gateway() {
    let s = stub();
    let direct: Router = crate::forge_identity::route_read;
    let gateway: Router = crate::forge_gateway::route_read;
    assert!(!std::ptr::fn_addr_eq(gateway, direct), "two distinct routers");
    for read in release_reads() {
        let inv = s.read(&read);
        assert!(inv.is_reader_only(), "{}", read.op);
        // The exemption is the argv's own (`gh release …`), or the checksum
        // site's explicit flag: no other site needs one.
        assert_eq!(inv.is_gateway_exempt(), read.site_exempt, "{}", read.op);
        assert!(inv.skips_gateway(), "{}", read.op);
        // So the facade hands the chain the direct router, and a configured
        // gateway is never offered, refused or withdrawn by a release read.
        assert!(std::ptr::fn_addr_eq(read_router(inv.skips_gateway()), direct), "{}", read.op);
    }
}

#[test]
fn a_non_release_read_is_still_gateway_first() {
    let gateway: Router = crate::forge_gateway::route_read;
    for args in [
        &["issue", "view", "7", "-R", REPO][..],
        &["api", "repos/acme/loom/releases"][..],
        &["pr", "list", "--search", "release"][..],
    ] {
        let router: Router = read_router(read("issue.view", args).skips_gateway());
        assert!(std::ptr::fn_addr_eq(router, gateway), "{args:?}");
    }
}

#[test]
fn an_explicit_site_exemption_still_applies() {
    assert!(read("issue.view", &["issue", "view", "7"])
        .gateway_exempt()
        .skips_gateway());
}

/// The read chain's own arms, with the router's answer injected.
#[test]
fn with_no_reader_pool_every_release_read_runs_once_on_the_writer() {
    let s = stub();
    for read in release_reads() {
        let (done, withdrawn) = s.run(s.read(&read), &|_| RouteDecision::NoPool, SystemTime::now());
        assert!(!is_shed(&done), "{}: {done:?}", read.op);
        assert!(withdrawn.is_empty(), "{}", read.op);
    }
    assert_eq!(s.calls(Path::new("/no-reader")), vec!["writer"; release_reads().len()]);
}

#[test]
fn a_reader_pool_still_serves_every_release_read() {
    let s = stub();
    let reader = s.tmp.path().join("reader");
    let decision = RouteDecision::Reader {
        dir: reader.clone(),
        app_id: "app-1".to_string(),
        placement: Placement::Home,
    };
    for read in release_reads() {
        let (done, withdrawn) = s.run(s.read(&read), &|_| decision.clone(), SystemTime::now());
        assert!(!is_shed(&done), "{}: {done:?}", read.op);
        assert!(withdrawn.is_empty(), "{}", read.op);
    }
    assert_eq!(s.calls(&reader), vec!["reader"; release_reads().len()], "never the writer");
}

#[test]
fn an_exhausted_pool_sheds_every_release_read_never_the_writer() {
    for cause in [
        ExhaustCause::Budget,
        ExhaustCause::Withdrawn,
        ExhaustCause::Unavailable,
    ] {
        let s = stub();
        for read in release_reads() {
            let decision = RouteDecision::Exhausted {
                until: SystemTime::now() + Duration::from_secs(60),
                cause,
            };
            let (done, withdrawn) = s.run(s.read(&read), &|_| decision.clone(), SystemTime::now());
            assert!(is_shed(&done), "{cause:?}, {}: {done:?}", read.op);
            assert!(withdrawn.is_empty(), "{}", read.op);
        }
        assert!(s.calls(Path::new("/no-reader")).is_empty(), "{cause:?}: nothing was sent");
    }
}

/// A reader App `app` whose token for `owner` is published fresh under `ws`,
/// the way `spawn_reader_refresh` leaves it.
fn reader(ws: &Path, owner: &str, app: &str, owners: Option<&[&str]>) -> (Identity, PathBuf) {
    let identity = Identity {
        app_id: app.to_string(),
        slug: None,
        private_key_path: ws.join("unused.pem"),
        owners: owners.map(|o| o.iter().map(|s| (*s).to_string()).collect()),
    };
    let dir = crate::forge_identity::reader_dir(ws, owner, &identity);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("hosts.yml"), "{}\n").unwrap();
    crate::forge_identity::sidecar::write_sidecar(
        &dir,
        &Sidecar {
            app_id: app.to_string(),
            installation_id: "1".to_string(),
            owner: Some(owner.to_string()),
            expires_at: (chrono::Utc::now() + chrono::Duration::minutes(50)).to_rfc3339(),
            ..Sidecar::default()
        },
    )
    .unwrap();
    (identity, dir)
}

/// The direct router itself — [`route::route_read_in`], with the workspace,
/// the roster and the environment injected — through the real read chain. A
/// roster that loaded and is empty is the writer, the route every host has
/// once its reader keys are gone (#17515); a roster that failed to load, or
/// has no reader serving the owner, is shed exactly as for any other read;
/// a covering reader serves it as before.
#[test]
fn the_direct_router_sends_a_release_read_to_the_writer_only_for_a_loaded_empty_roster() {
    let ws = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let cfg = RoutingConfig::default();
    let env = RouteEnv {
        mode: RoutingMode::Scoped,
        cfg: &cfg,
    };
    let (covering, covering_dir) = reader(ws.path(), OWNER, "17515001", None);
    let (elsewhere, _) = reader(ws.path(), "rel-elsewhere", "17515002", Some(&["rel-elsewhere"]));
    // `(what the calls ran on, the roster)`: `None` for a roster whose reads
    // are shed, so nothing is sent.
    let rosters = [
        (Some("writer"), Roster::default()),
        (
            None,
            Roster {
                load_failed: true,
                ..Roster::default()
            },
        ),
        (
            None,
            Roster {
                readers: vec![elsewhere],
                ..Roster::default()
            },
        ),
        (
            Some("reader"),
            Roster {
                readers: vec![covering],
                ..Roster::default()
            },
        ),
    ];
    for (ran_on, roster) in rosters {
        let s = stub();
        for read in release_reads() {
            let (done, withdrawn) = s.run(
                s.read(&read),
                &|req| route::route_read_in(ws.path(), &roster, req, &env, now),
                now,
            );
            assert_eq!(
                is_shed(&done),
                ran_on.is_none(),
                "{} under a roster whose reads go to the {}: {done:?}",
                read.op,
                ran_on.unwrap_or("shed")
            );
            assert!(withdrawn.is_empty(), "{}", read.op);
        }
        let expected: Vec<&str> = ran_on
            .map(|credential| vec![credential; release_reads().len()])
            .unwrap_or_default();
        assert_eq!(s.calls(&covering_dir), expected);
    }
}
