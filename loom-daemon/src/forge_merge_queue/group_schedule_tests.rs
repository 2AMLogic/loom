//! The merge-group authorization schedule (#17666), driven through the real
//! pass: a registered queue-mode checkout, a fake `gh` that serves the queue,
//! the checks, the PR and the trusted comments, and a status command as the
//! bound publisher.
//!
//! Every test holds the default serial key: the write-scope gate and the
//! interval resolvers read process-global environment.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use serial_test::serial;
use tokio::time::Instant;

use super::super::authz::REQUIRED_CHECK_CONTEXT;
use super::super::gh_lifecycle::{group_tick, revoke_for_root, GhLifecycleForge};
use super::super::grants::{grant_body, revoke_body};
use super::super::group_authz::StatusState;
use super::super::group_github::GroupForge;
use super::super::group_run::lock_group_writes;
use super::super::mode::MERGE_MODE_ENV;
use super::*;
use crate::claim_reconciliation::{resolve_reconcile_interval_for, RECONCILE_INTERVAL_ENV};
use crate::env_test_support::EnvGuard;
use crate::workspace_registry::{WorkspaceRegistry, REGISTRY_PATH_ENV};
use crate::write_scope_test_support::WritableRoot;

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BASE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const GROUP: &str = "9999999999999999999999999999999999999999";
const NEVER: fn() -> bool = || false;

fn script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// One queued PR (#1) with a live grant, in one live group whose `ci` check
/// starts pending. Its checkout is the machine's only registered workspace.
struct Fixture {
    /// Restores the environment; tests may set any of the cleared variables.
    _env: EnvGuard,
    dir: tempfile::TempDir,
    ws: WritableRoot,
    gh: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with(WritableRoot::register)
    }

    fn with(register: impl FnOnce(&Path) -> WritableRoot) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ws = register(&dir.path().join("repo"));
        let (gh, registry) = (dir.path().join("gh"), dir.path().join("workspaces.json"));
        let env = EnvGuard::clear(&[
            GROUP_INTERVAL_ENV,
            RECONCILE_INTERVAL_ENV,
            RECONCILE_ENABLED_ENV,
            MERGE_MODE_ENV,
            "GH_HOST",
        ])
        .and_set("LOOM_GH_BIN", Some(gh.as_os_str()))
        .and_set(REGISTRY_PATH_ENV, Some(registry.as_os_str()));
        let mut workspaces = WorkspaceRegistry::default();
        workspaces.add(&dir.path().join("repo"), None).unwrap();
        workspaces.save(&registry).unwrap();
        let fx = Self {
            _env: env,
            gh,
            dir,
            ws,
        };
        fx.configure(&json!({"champion": {"mergeMode": "queue"}}));
        fx.set_ci(None);
        fx.write("statuses", "[]");
        fx.write("log", "");
        fx.write("posted", "");
        fx.set_comments(&[
            format!("Approved.\n<!-- loom:verdict-sha sha={HEAD} verdict=approved -->"),
            grant_body(1, HEAD, 1, "2026-12-23T00:00:00Z"),
        ]);
        fx.write(
            "rules",
            &json!([
                {"type": "merge_queue", "ruleset_id": 1, "parameters": {}},
                {"type": "required_status_checks", "ruleset_id": 1, "parameters":
                    {"required_status_checks": [{"context": "ci"},
                                                {"context": REQUIRED_CHECK_CONTEXT}]}}
            ])
            .to_string(),
        );
        fx.write(
            "queue",
            &json!({"data": {"repository": {"mergeQueue": {"entries": {
                "pageInfo": {"hasNextPage": false, "endCursor": null},
                "nodes": [{"position": 1, "headCommit": {"oid": GROUP},
                           "pullRequest": {"number": 1, "headRefOid": HEAD}}]}}}}})
            .to_string(),
        );
        fx.write(
            "pull",
            &json!({"number": 1, "state": "open", "merged": false,
                    "head": {"sha": HEAD, "ref": "feature/issue-1"},
                    "base": {"ref": "main", "sha": BASE}, "labels": [{"name": "loom:pr"}],
                    "changed_files": 1, "comments": 2})
            .to_string(),
        );
        fx.set_changed_file("README.md");
        // The publisher: records the state and prepends it to the statuses.
        let d = fx.dir.path().display();
        script(
            &fx.dir.path().join("writer"),
            &format!(
                "#!/bin/sh\nstate= desc=\nwhile [ $# -gt 0 ]; do case \"$1\" in\n\
                 --dry-run) exit 0;;\n--sha) sha=$2; shift;;\n--state) state=$2; shift;;\n\
                 --description) desc=$2; shift;;\nesac; shift; done\n\
                 echo \"$sha $state\" >> '{d}/posted'\n\
                 [ \"$sha\" = {GROUP} ] || exit 0\n\
                 row=$(printf '{{\"context\":\"{REQUIRED_CHECK_CONTEXT}\",\"state\":\"%s\",\
                 \"description\":\"%s\",\"creator\":{{\"id\":7,\"type\":\"Bot\",\"login\":\"writer[bot]\"}}}}' \
                 \"$state\" \"$desc\")\n\
                 old=$(sed 's/^\\[//; s/\\]$//' '{d}/statuses')\n\
                 printf '[%s%s]' \"$row\" \"${{old:+,$old}}\" > '{d}/statuses'\n"
            ),
        );
        // The write-scope probe goes to the registered fixture's own `gh`,
        // which decides `push` or `pull`; its answer also serves as the
        // repository settings once a default branch is added.
        let (repo, scope_gh) = (&fx.ws.repo, fx.ws.gh.display());
        script(
            &fx.gh,
            &format!(
                "#!/bin/sh\necho \"$*\" >> '{d}/log'\ncase \"$*\" in\n\
                 *'repo view'*) echo '{repo}';;\n\
                 *'-X POST'*) echo '{{}}';;\n\
                 *graphql*) cat '{d}/queue';;\n\
                 *repos/{repo}/rules/*) cat '{d}/rules';;\n\
                 *commits/{GROUP}/check-runs*) cat '{d}/checks';;\n\
                 *commits/{GROUP}/statuses*) cat '{d}/statuses';;\n\
                 *commits/{GROUP}/status*) echo '{{\"total_count\":0,\"statuses\":[]}}';;\n\
                 *issues/1/comments*) cat '{d}/comments';;\n\
                 *pulls/1/files*) cat '{d}/files';;\n\
                 *pulls/1*) cat '{d}/pull';;\n\
                 *apps/writer*) echo '{{\"id\":42}}';;\n\
                 *apps/other*) echo '{{\"id\":43}}';;\n\
                 *) '{scope_gh}' \"$@\" | sed 's/}}$/,\"default_branch\":\"main\"}}/';;\n\
                 esac\n"
            ),
        );
        fx
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.dir.path().join(name), text).unwrap();
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap()
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    /// Write the workspace config: `extra` plus the bound status command.
    fn configure(&self, extra: &serde_json::Value) {
        let mut config = extra.clone();
        config["forge"]["mergeQueue"]["statusCommand"] = json!([self.dir.path().join("writer")]);
        config["forge"]["mergeQueue"]["statusCommandAppId"] = json!(42);
        std::fs::write(self.root().join(".loom/config.json"), config.to_string()).unwrap();
    }

    /// Drop `statusCommandAppId`: the status command route nothing is bound to.
    fn unbind(&self) {
        let path = self.root().join(".loom/config.json");
        let mut config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config["forge"]["mergeQueue"]
            .as_object_mut()
            .unwrap()
            .remove("statusCommandAppId");
        std::fs::write(path, config.to_string()).unwrap();
    }

    /// Put a status from creator `id` on top of the group commit's statuses.
    fn prepend_status(&self, state: &str, id: u64) {
        let mut rows: Vec<serde_json::Value> =
            serde_json::from_str(&self.read("statuses")).unwrap();
        rows.insert(
            0,
            json!({"context": REQUIRED_CHECK_CONTEXT, "state": state, "description": "elsewhere",
                   "creator": {"id": id, "type": "Bot", "login": "other[bot]"}}),
        );
        self.write("statuses", &json!(rows).to_string());
    }

    /// The group's `ci` check run: running (`None`) or concluded.
    fn set_ci(&self, conclusion: Option<&str>) {
        let status = conclusion.map_or("in_progress", |_| "completed");
        self.write(
            "checks",
            &json!({"total_count": 1, "check_runs": [
                {"id": 1, "name": "ci", "status": status, "conclusion": conclusion}]})
            .to_string(),
        );
    }

    /// The one file PR #1 changes.
    fn set_changed_file(&self, path: &str) {
        self.write("files", &json!([{"filename": path, "status": "modified"}]).to_string());
    }

    fn set_comments(&self, bodies: &[String]) {
        let rows: Vec<_> = bodies
            .iter()
            .zip(1..)
            .map(|(b, id)| {
                json!({"id": id, "body": b, "author_association": "OWNER",
                       "user": {"login": "judge", "type": "User"}})
            })
            .collect();
        self.write("comments", &json!(rows).to_string());
    }

    /// Statuses the publisher wrote on the group commit, oldest first.
    fn posted(&self) -> Vec<String> {
        self.read("posted")
            .lines()
            .filter_map(|l| l.strip_prefix(GROUP).map(|s| s.trim().to_string()))
            .collect()
    }

    fn pass(&self) -> Option<String> {
        let interval = resolve_group_interval(&self.root());
        run_pass(&[self.root()], &self.gh, interval, NEVER)
    }
}

/// The acceptance scenario: claim reconciliation every 3,600 s, a required
/// check that turns green just after the group was evaluated. The group pass is
/// the one the daemon spawns, and the claim schedule runs on the daemon's
/// periodic loop, under a paused clock.
#[tokio::test(start_paused = true)]
#[serial]
async fn a_group_that_turns_green_after_an_evaluation_does_not_wait_for_the_claim_pass() {
    let fx = Fixture::new();
    fx.configure(&json!({
        "champion": {"mergeMode": "queue"},
        "safehouse": {"enabled": true, "claimReconcileIntervalSecs": 3600}
    }));
    let claim_interval = resolve_reconcile_interval_for(&fx.root());
    assert_eq!(claim_interval, Duration::from_secs(3600));

    let start = Instant::now();
    let claims = Arc::new(AtomicUsize::new(0));
    let claim_loop = {
        let claims = claims.clone();
        spawn_periodic("claims", start + claim_interval, claim_interval, move || {
            claims.fetch_add(1, Ordering::SeqCst);
        })
    };
    let group_loop = spawn(fx.root());

    // The clock stands still while a pass runs, so the one started at spawn is
    // over when this sleep returns.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(fx.posted(), ["pending"], "evaluated while ci runs: {}", fx.read("log"));
    fx.set_ci(Some("success"));
    let green = Instant::now();

    while fx.posted().last().map(String::as_str) != Some("success") {
        assert!(
            green.elapsed() <= Duration::from_secs(MAX_GROUP_INTERVAL_SECS),
            "no success within the bound; posted {:?}",
            fx.posted()
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(green.elapsed() <= Duration::from_secs(DEFAULT_GROUP_INTERVAL_SECS));
    assert_eq!(claims.load(Ordering::SeqCst), 0, "before the next claim pass");
    // Confirmed: read back from the commit, attributed to the bound App.
    let forge = GhLifecycleForge::new(fx.gh.to_str().unwrap(), &fx.root(), &fx.ws.repo).unwrap();
    assert_eq!(
        forge.latest_writer_status(GROUP).unwrap(),
        Some((StatusState::Success, "authorized".to_string()))
    );

    // Claim cleanup keeps its own schedule, and later group passes see the
    // confirmed status and write nothing more.
    tokio::time::sleep_until(start + claim_interval + Duration::from_secs(1)).await;
    assert_eq!(claims.load(Ordering::SeqCst), 1);
    assert_eq!(fx.posted(), ["pending", "success"]);
    claim_loop.abort();
    group_loop.abort();
}

#[test]
#[serial]
fn the_interval_has_its_own_settings_and_ignores_the_claim_interval() {
    let fx = Fixture::new();
    let secs = || resolve_group_interval(&fx.root()).as_secs();
    let configured = |v: serde_json::Value| {
        fx.configure(&json!({"forge": {"mergeQueue": {"groupIntervalSecs": v}}}));
    };
    assert_eq!(secs(), DEFAULT_GROUP_INTERVAL_SECS);
    std::env::set_var(RECONCILE_INTERVAL_ENV, "3600");
    assert_eq!(secs(), DEFAULT_GROUP_INTERVAL_SECS, "claim cleanup is a separate setting");

    configured(json!(120));
    assert_eq!(secs(), 120);
    for ignored in [json!(0), json!("soon"), json!(null)] {
        configured(ignored);
        assert_eq!(secs(), DEFAULT_GROUP_INTERVAL_SECS);
    }
    configured(json!(5));
    assert_eq!(secs(), MIN_GROUP_INTERVAL_SECS, "floored");

    std::env::set_var(GROUP_INTERVAL_ENV, "900");
    assert_eq!(secs(), 900, "env wins, and an over-limit value is honored");
    std::env::set_var(GROUP_INTERVAL_ENV, "0");
    assert_eq!(secs(), MIN_GROUP_INTERVAL_SECS, "an invalid env value falls through to config");
}

#[test]
#[serial]
fn queue_mode_warns_only_past_the_interval_limit() {
    let fx = Fixture::new();
    let warned = |secs: &str| {
        std::env::set_var(GROUP_INTERVAL_ENV, secs);
        fx.pass()
    };
    assert_eq!(warned("600"), None, "the limit itself is within the bound");
    let w = warned("601").expect("over the limit");
    assert!(
        w.contains("601s") && w.contains("600s") && w.contains(GROUP_INTERVAL_ENV),
        "{w}"
    );

    // A long claim interval alone passes: it no longer delays a group.
    std::env::remove_var(GROUP_INTERVAL_ENV);
    std::env::set_var(RECONCILE_INTERVAL_ENV, "3600");
    assert_eq!(fx.pass(), None);

    // Direct mode has no group to delay.
    fx.configure(&json!({"champion": {"mergeMode": "direct"}}));
    assert_eq!(warned("3600"), None);
}

/// Direct mode, an exhausted rate limit and the kill switch each stop the pass
/// before any forge call; a credential without `push` stops it at the
/// write-scope gate, before any queue read or status write.
#[test]
#[serial]
fn a_pass_that_may_not_run_writes_nothing() {
    let fx = Fixture::new();
    fx.set_ci(Some("success"));
    let interval = Duration::from_secs(DEFAULT_GROUP_INTERVAL_SECS);
    let roots = [fx.root()];

    run_pass(&roots, &fx.gh, interval, || true);
    std::env::set_var(RECONCILE_ENABLED_ENV, "0");
    fx.pass();
    std::env::remove_var(RECONCILE_ENABLED_ENV);
    fx.configure(&json!({"champion": {"mergeMode": "direct"}}));
    fx.pass();
    fx.configure(&json!({"champion": {"mergeMode": "Queue"}}));
    fx.pass();
    assert_eq!(fx.read("log"), "", "no forge call");
    assert!(fx.posted().is_empty());

    {
        let read_only = Fixture::with(|root| WritableRoot::read_only(root, None));
        read_only.set_ci(Some("success"));
        read_only.pass();
        assert!(!read_only.read("log").contains("graphql"), "{}", read_only.read("log"));
        assert!(read_only.posted().is_empty());
    }

    // The control: the same fixture, allowed to run, authorizes the group.
    fx.configure(&json!({"champion": {"mergeMode": "queue"}}));
    fx.pass();
    assert_eq!(fx.posted(), ["success"], "{}", fx.read("log"));
}

/// #17672: a queued PR that changes a protected file on one approval is not
/// authorized, however it got into the queue. Only the file list differs
/// between the two passes.
#[test]
#[serial]
fn a_group_with_an_unproven_protected_file_is_not_authorized() {
    let fx = Fixture::new();
    fx.set_ci(Some("success"));
    fx.set_changed_file(".loom/hooks/guard-destructive.sh");
    fx.pass();
    assert_eq!(fx.posted(), ["failure"], "{}", fx.read("log"));
    let why = fx.read("statuses");
    assert!(why.contains("it changes protected files"), "{why}");

    fx.set_changed_file("README.md");
    fx.pass();
    assert_eq!(fx.posted(), ["failure", "success"], "{}", fx.read("log"));
}

/// #17850: through the real latest-status read, a group that stays `pending`
/// costs one write on the bound and on the unbound status command route, even
/// as the text it would post changes.
#[test]
#[serial]
fn a_pending_group_is_written_once_on_either_command_route() {
    for bound in [true, false] {
        let fx = Fixture::new();
        if !bound {
            fx.unbind();
        }
        fx.pass();
        assert_eq!(fx.posted(), ["pending"], "bound={bound}: {}", fx.read("log"));
        // A different waiting-on description: `ci` is now failed, not running.
        fx.set_ci(Some("failure"));
        fx.pass();
        fx.pass();
        assert_eq!(fx.posted(), ["pending"], "bound={bound}: {}", fx.read("log"));

        fx.set_ci(Some("success"));
        fx.pass();
        assert_eq!(fx.posted(), ["pending", "success"], "bound={bound}");
        // Back to waiting: the standing success is replaced, once.
        fx.set_ci(None);
        fx.pass();
        fx.pass();
        assert_eq!(fx.posted(), ["pending", "success", "pending"], "bound={bound}");
    }
}

/// On the unbound route nothing says which creator is the publisher, so a
/// `success` still standing for any of them is replaced, and an unreadable
/// listing is written over. On the bound route another App's `pending` is not
/// this writer's.
#[test]
#[serial]
fn a_pending_is_not_assumed_from_what_cannot_vouch_for_it() {
    let fx = Fixture::new();
    fx.unbind();
    fx.pass();
    fx.prepend_status("success", 7);
    fx.prepend_status("pending", 8);
    fx.pass();
    assert_eq!(fx.posted(), ["pending", "pending"], "{}", fx.read("log"));
    fx.pass();
    assert_eq!(fx.posted().len(), 2, "our own pending now stands");

    fx.write("statuses", "not json");
    fx.write("posted", "");
    fx.pass();
    assert_eq!(fx.posted(), ["pending"]);

    let fx = Fixture::new();
    // The route is bound to App 42 (`writer`); `other` is App 43.
    fx.prepend_status("pending", 8);
    fx.pass();
    assert_eq!(fx.posted(), ["pending"], "{}", fx.read("log"));
}

/// The group pass and the claim pass's stale-verdict revocation now run on
/// different threads. Neither may write while the other is between its reads
/// and its writes, or a `success` decided on a revoked grant could land last.
#[test]
#[serial]
fn group_evaluation_and_revocation_do_not_interleave() {
    let fx = Fixture::new();
    fx.set_ci(Some("success"));
    let root = fx.root();
    // Runs `op` with the lock held, giving it time to reach its first write.
    let blocked = |op: &(dyn Fn() + Sync), meanwhile: &dyn Fn()| {
        std::thread::scope(|scope| {
            let held = lock_group_writes();
            let running = scope.spawn(op);
            std::thread::sleep(Duration::from_secs(2));
            assert!(!running.is_finished(), "waits for the lock");
            assert!(fx.posted().is_empty(), "{:?}", fx.posted());
            assert!(!fx.read("log").contains("-X POST"), "{}", fx.read("log"));
            meanwhile();
            drop(held);
        });
    };
    blocked(
        &|| {
            let line = revoke_for_root(&fx.gh, &root, 1, "stale-verdict");
            let line = line.expect("queue mode");
            assert!(line.contains("re-failed 1 merge-group commit(s)"), "{line}");
        },
        &|| {},
    );
    assert_eq!(fx.posted(), ["failure"]);

    // A grant revoked while the evaluation waited is seen by it.
    fx.write("posted", "");
    fx.write("log", "");
    fx.write("statuses", "[]");
    blocked(&|| group_tick(&fx.gh, &root), &|| {
        fx.set_comments(&[
            grant_body(1, HEAD, 1, "2026-12-23T00:00:00Z"),
            revoke_body(1, 1, "revoked-stale-verdict", "2026-12-23T00:01:00Z", "Head moved."),
        ]);
    });
    assert_eq!(fx.posted(), ["failure"], "{}", fx.read("log"));
}
