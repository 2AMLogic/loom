//! A content-creation hold, end to end (#18046): the real captain over
//! HTTP, a stub `gh` standing for the forge, and the daemon's own comment
//! writers. The count is of comment requests that reach the forge.

#![allow(clippy::unwrap_used)]

use super::*;
use crate::fleet_dispatch::roster::RosterHost;
use crate::fleet_dispatch::worker::reset_for_test;
use crate::fleet_dispatch::write_permit;
use crate::gh_invocation::owed;
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

/// A hand-driven monotonic clock.
#[derive(Default)]
struct ManualClock(Mutex<Mono>);

impl ManualClock {
    fn set(&self, secs: u64) {
        *self.0.lock().unwrap() = Mono(Duration::from_secs(secs));
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Mono {
        *self.0.lock().unwrap()
    }
}

/// Whoever calls is this host, in fleet mode.
struct Caller(String);

impl Identity for Caller {
    async fn whois(
        &self,
        _peer: SocketAddr,
    ) -> Result<crate::fleet_dispatch::identity::TailnetNode, IdentityError> {
        Ok(crate::fleet_dispatch::identity::TailnetNode {
            name: format!("{}.example.ts.net.", self.0),
            addresses: vec![],
            tags: vec![],
        })
    }
}

/// A captain past its grace window, serving on its own runtime.
fn captain(clock: &Arc<ManualClock>) -> (tokio::runtime::Runtime, String) {
    let host = crate::fleet_dispatch::worker::host_id();
    let roster = Roster::new(BTreeMap::from([(
        host,
        RosterHost {
            tailnet_node: Some("node-a".to_string()),
            fleet_mode: true,
        },
    )]));
    let server = Arc::new(Server::new(
        Caller("node-a".to_string()),
        Arc::clone(clock) as Arc<dyn Clock>,
        roster,
        Policy::default(),
        "epoch-test".into(),
    ));
    clock.set(91);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let addr = runtime.block_on(async {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(run(listener, server, Options::default()));
        addr
    });
    (runtime, format!("http://{addr}"))
}

/// The stub forge: every call is one line of `calls`; while `blocked` exists
/// a REST POST is refused in REST's words and `gh pr comment` in GraphQL's.
/// A label edit creates no content and always lands.
fn forge(dir: &Path) -> PathBuf {
    let d = dir.display();
    crate::gh_invocation::test_support::stub(
        dir,
        "gh",
        &format!(
            "case \"$2\" in *per_page=*) cat '{d}/thread' 2>/dev/null || echo '[]'; exit 0;; esac\n\
             printf '%s\\n' \"$1 $2\" >> '{d}/calls'\n\
             if [ -f '{d}/blocked' ] && [ \"$2\" != edit ]; then\n\
               if [ \"$1\" = api ]; then\n\
                 echo 'gh: You have been temporarily blocked from content creation (HTTP 403)' >&2\n\
               else\n\
                 echo 'GraphQL: was submitted too quickly (addComment)' >&2\n\
               fi\n\
               exit 1\n\
             fi\n\
             echo '{{\"html_url\":\"https://x/y\"}}'"
        ),
    )
}

fn calls(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("calls"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
#[serial_test::serial]
#[serial_test::serial(owed_writes)]
fn a_hold_lets_only_the_probe_reach_the_forge_and_posts_what_it_held() {
    reset_for_test();
    owed::clear_for_test();
    write_permit::enable_for_test();
    let clock = Arc::new(ManualClock::default());
    let (_runtime, url) = captain(&clock);
    let dir = tempfile::tempdir().unwrap();
    crate::sweep_registry::test_support::write_config(
        dir.path(),
        &serde_json::json!({"fleetDispatch": {"enabled": true, "url": url}}).to_string(),
    );
    let gh = forge(dir.path());
    let blocked = dir.path().join("blocked");
    std::fs::write(&blocked, "").unwrap();
    // The ratification lane's post (and every `post_comment` caller's).
    let lane_post =
        || crate::forge_comment::post_comment(&gh, Some(dir.path()), "o/r", 42, true, "review");
    // Claim reconciliation's: labels first, then the comment.
    let reconcile = || crate::claim_reconciliation::review_conflict::clear(&gh, dir.path(), 7);
    let comments = || {
        calls(dir.path())
            .into_iter()
            .filter(|c| c == "pr comment" || c.starts_with("api repos/"))
            .count()
    };

    // The first refusal arms the hold: one request, no GraphQL second try.
    let error = lane_post().unwrap_err();
    assert!(owed::held_wait(&error).is_some(), "{error}");
    assert_eq!(calls(dir.path()).len(), 1, "{:?}", calls(dir.path()));
    // #18046: the fleet-store transport (the resync's comment, then close)
    // reports the deferral as one, not as a timeout.
    std::env::set_var("LOOM_GH_BIN", &gh);
    let transport = crate::fleet_store::gh::GhTransport::with_test_readers(
        dir.path(),
        "o/r",
        false,
        Box::new(|| None),
        Box::new(|_: &str, _: &str, _, _: &str| {}),
    );
    std::env::remove_var("LOOM_GH_BIN");
    let held = transport
        .write_raw("POST", "repos/o/r/issues/9/comments", &serde_json::json!({"body": "b"}))
        .unwrap_err();
    assert!(owed::held_wait(&format!("{held:#}")).is_some(), "{held:#}");
    // While it stands nothing else reaches the forge.
    for _ in 0..3 {
        assert!(lane_post().is_err());
    }
    assert!(reconcile().is_err(), "held, not posted");
    assert_eq!(comments(), 1, "{:?}", calls(dir.path()));
    assert_eq!(owed::pending(), 1, "the reconciliation comment is owed");

    // The hold's time passes: the owed comment is the probe, and its GraphQL
    // refusal arms the hold again.
    clock.set(91 + 61);
    let far = |secs| std::time::Instant::now() + Duration::from_secs(secs);
    assert_eq!(owed::flush_at(far(100)), 0);
    assert_eq!(comments(), 2, "the one probe: {:?}", calls(dir.path()));
    assert!(lane_post().is_err());
    assert_eq!(owed::flush_at(far(300)), 0);
    assert_eq!(comments(), 2, "held again: {:?}", calls(dir.path()));

    // The block lifts: the next probe posts the owed comment, once.
    std::fs::remove_file(&blocked).unwrap();
    clock.set(91 + 61 + 61);
    assert_eq!(owed::flush_at(far(600)), 1);
    assert_eq!(comments(), 3, "{:?}", calls(dir.path()));
    assert_eq!(owed::pending(), 0);
    assert!(lane_post().is_ok(), "the probe landing lifted the hold");
    assert_eq!(comments(), 4);
}
