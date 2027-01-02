#![allow(clippy::unwrap_used)]

use super::*;
use crate::discovery::chain::Tier;
use crate::discovery::snapshot::{RepoSnapshot, RepoStatus, Source};
use crate::fleet_dispatch::identity::{StaticIdentity, TailnetNode};
use crate::fleet_dispatch::key_marks::MAX_OBSERVATION_AGE_SECS;
use crate::fleet_dispatch::proto::RefusalReason;
use crate::fleet_dispatch::roster::RosterHost;
use crate::forge_listing::RestIssue;
use crate::forge_pull_listing::RestPull;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr};

const A: &str = "worker-a";
const B: &str = "worker-b";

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

struct DownIdentity;

impl Identity for DownIdentity {
    async fn whois(&self, _peer: SocketAddr) -> Result<TailnetNode, IdentityError> {
        Err(IdentityError::Unavailable("socket gone".into()))
    }
}

fn roster() -> Roster {
    let host = |node: &str, fleet_mode: bool| RosterHost {
        tailnet_node: Some(node.to_string()),
        fleet_mode,
    };
    Roster::new(BTreeMap::from([
        (A.to_string(), host("node-a", true)),
        (B.to_string(), host("node-b", true)),
    ]))
}

fn node(name: &str) -> TailnetNode {
    TailnetNode {
        name: format!("{name}.example.ts.net."),
        addresses: vec![],
        tags: vec![],
    }
}

/// Loopback callers resolve to `node_name`.
fn identity(node_name: &str) -> StaticIdentity {
    StaticIdentity(HashMap::from([(IpAddr::V4(Ipv4Addr::LOCALHOST), node(node_name))]))
}

fn server<I: Identity>(identity: I, clock: Arc<ManualClock>) -> Arc<Server<I>> {
    Arc::new(Server::new(identity, clock, roster(), Policy::default(), "epoch-test".into()))
}

/// A server past its grace window.
fn open_server(node_name: &str) -> Arc<Server<StaticIdentity>> {
    let clock = Arc::new(ManualClock::default());
    let s = server(identity(node_name), Arc::clone(&clock));
    clock.set(91);
    s
}

/// An open server whose pool registers the accounts the key-mark tests use.
fn open_key_server(node_name: &str) -> Arc<Server<StaticIdentity>> {
    let clock = Arc::new(ManualClock::default());
    let s = Arc::new(
        Server::new(
            identity(node_name),
            clock.clone() as Arc<dyn Clock>,
            roster(),
            Policy::default(),
            "epoch-test".into(),
        )
        .with_account_registry(|provider, account| {
            matches!((provider, account), ("zai", "agent-7" | "agent-8") | ("openai", "agent-7"))
        }),
    );
    clock.set(91);
    s
}

async fn listen<I: Identity>(server: Arc<Server<I>>) -> SocketAddr {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(run(listener, server, Options::default()));
    addr
}

async fn raw(addr: SocketAddr, request: String) -> (u16, Value) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(request.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    let (head, body) = out.split_once("\r\n\r\n").unwrap();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_str(body).unwrap())
}

async fn post(addr: SocketAddr, path: &str, body: &Value) -> (u16, Value) {
    let body = body.to_string();
    raw(
        addr,
        format!(
            "POST {path} HTTP/1.1\r\nHost: captain\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    )
    .await
}

fn claim_body(host: &str, item: u64, step: &str) -> Value {
    json!({"host_id": host, "repo": "acme/w", "item": item, "step": step})
}

fn hb_body(host: &str, live: Value, free: u32) -> Value {
    json!({"host_id": host, "live": live, "free_slots": free,
           "roles_ok": ["builder", "judge", "doctor", "curator", "champion"]})
}

#[tokio::test]
async fn grant_then_held_over_http_with_the_epoch_on_every_answer() {
    let s_a = open_server("node-a");
    let addr_a = listen(Arc::clone(&s_a)).await;
    let (status, hb) = post(addr_a, "/v1/heartbeat", &hb_body(A, json!([]), 4)).await;
    assert_eq!(status, 200);
    assert_eq!(hb, json!({"server_epoch": "epoch-test", "grace": false}));

    let (status, grant) = post(addr_a, "/v1/claim", &claim_body(A, 7, "builder")).await;
    assert_eq!(status, 200);
    assert_eq!(grant["granted"], json!(true));
    assert_eq!(grant["ttl_s"], json!(1200));
    assert_eq!(grant["server_epoch"], json!("epoch-test"));
    let id = grant["assignment_id"].as_str().unwrap().to_string();

    // The same host again: the same assignment.
    let (_, again) = post(addr_a, "/v1/claim", &claim_body(A, 7, "builder")).await;
    assert_eq!(again["assignment_id"], json!(id));

    // B is refused `held` by A (the table answers B as it would over HTTP).
    let (reply, call) =
        s_a.handle(B, "/v1/claim", claim_body(B, 7, "judge").to_string().as_bytes());
    let refusal: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(refusal["granted"], json!(false));
    assert_eq!(refusal["reason"], json!("held"));
    assert_eq!(refusal["held_by"], json!(A));
    assert_eq!((call.result, call.reason.as_deref()), ("refused", Some("held")));

    // Release frees it; a second release is unknown, not an error.
    let release = json!({"host_id": A, "assignment_id": id, "outcome": "verdict"});
    let (status, ack) = post(addr_a, "/v1/release", &release).await;
    assert_eq!((status, ack), (200, json!({"server_epoch": "epoch-test", "known": true})));
    let (_, ack) = post(addr_a, "/v1/release", &release).await;
    assert_eq!(ack["known"], json!(false));
}

#[tokio::test]
async fn a_node_not_in_the_roster_is_refused_403() {
    // A tailnet peer whose node no dispatcher entry names, including one
    // whose node name happens to equal a host id.
    for name in ["laptop", A] {
        let addr = listen(open_server(name)).await;
        let (status, body) = post(addr, "/v1/claim", &claim_body(A, 1, "builder")).await;
        assert_eq!(status, 403, "{name}");
        assert_eq!(body["server_epoch"], json!("epoch-test"));
    }
    // Not a tailnet peer at all.
    let clock = Arc::new(ManualClock::default());
    let addr = listen(server(StaticIdentity::default(), clock)).await;
    let (status, _) = post(addr, "/v1/heartbeat", &hb_body(A, json!([]), 1)).await;
    assert_eq!(status, 403);
}

#[tokio::test]
async fn a_body_naming_another_host_is_refused_403() {
    let s = open_server("node-a");
    let addr = listen(Arc::clone(&s)).await;
    for (path, body) in [
        ("/v1/heartbeat", hb_body(B, json!([]), 4)),
        ("/v1/claim", claim_body(B, 1, "builder")),
        (
            "/v1/refuse",
            json!({"host_id": B, "assignment_id": "a-1", "reason": "claim_lost"}),
        ),
        ("/v1/release", json!({"host_id": B, "assignment_id": "a-1", "outcome": "noop"})),
    ] {
        let (status, reply) = post(addr, path, &body).await;
        assert_eq!(status, 403, "{path}");
        assert_eq!(reply["server_epoch"], json!("epoch-test"));
    }
    // Nothing a spoofed heartbeat said reached the table.
    assert!(s.table.lock().unwrap().host(B).is_none());
}

#[tokio::test]
async fn an_unavailable_identity_backend_is_503() {
    let addr = listen(server(DownIdentity, Arc::new(ManualClock::default()))).await;
    let (status, body) = post(addr, "/v1/claim", &claim_body(A, 1, "builder")).await;
    assert_eq!(status, 503);
    assert_eq!(body["server_epoch"], json!("epoch-test"));
}

#[tokio::test]
async fn malformed_requests_get_their_status_and_never_end_the_listener() {
    let addr = listen(open_server("node-a")).await;
    let cases = [
        ("GET /v1/claim HTTP/1.1\r\n\r\n".to_string(), 405),
        ("POST /v1/nope HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}".to_string(), 404),
        ("POST /v1/claim HTTP/1.1\r\n\r\n".to_string(), 411),
        (
            format!("POST /v1/claim HTTP/1.1\r\nContent-Length: {}\r\n\r\n", MAX_BODY_BYTES + 1),
            413,
        ),
        ("POST /v1/claim HTTP/1.1\r\nContent-Length: 8\r\n\r\nnot json".to_string(), 400),
        ("POST /v1/claim HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}".to_string(), 400),
        ("garbage\r\n\r\n".to_string(), 400),
        ("POST /v1/claim HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n".to_string(), 400),
    ];
    for (request, want) in cases {
        let (status, body) = raw(addr, request.clone()).await;
        assert_eq!(status, want, "{request:?}");
        assert_eq!(body["server_epoch"], json!("epoch-test"));
    }
    // Still serving.
    let (status, _) = post(addr, "/v1/heartbeat", &hb_body(A, json!([]), 1)).await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn a_restart_takes_a_new_epoch_refuses_with_grace_and_rebuilds_from_heartbeats() {
    // The first process grants A an item.
    let first = open_server("node-a");
    let (reply, _) =
        first.handle(A, "/v1/claim", claim_body(A, 7, "builder").to_string().as_bytes());
    let grant: Value = serde_json::from_str(&reply.body).unwrap();
    let id = grant["assignment_id"].as_str().unwrap().to_string();

    // The restarted process.
    let clock = Arc::new(ManualClock::default());
    let s = Arc::new(Server::new(
        identity("node-a"),
        Arc::clone(&clock) as Arc<dyn Clock>,
        roster(),
        Policy::default(),
        crate::fleet_dispatch::new_epoch(),
    ));
    assert_ne!(s.epoch(), first.epoch());
    clock.set(5);
    let (reply, call) =
        s.handle(B, "/v1/claim", claim_body(B, 7, "builder").to_string().as_bytes());
    let refusal: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(refusal["reason"], json!(RefusalReason::Grace.as_str()));
    assert_eq!(refusal["retry_after_s"], json!(85));
    assert_eq!(refusal["server_epoch"], json!(s.epoch()));
    assert_eq!(call.reason.as_deref(), Some("grace"));

    // A reports its live set, with the old grant's id; the heartbeat says grace.
    let live = json!([{"repo": "acme/w", "item": 7, "step": "builder", "assignment_id": id}]);
    let (reply, _) = s.handle(A, "/v1/heartbeat", hb_body(A, live, 3).to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["grace"], json!(true));
    // B reports too: every fleet-mode host has, so the window closes early.
    let (reply, _) = s.handle(B, "/v1/heartbeat", hb_body(B, json!([]), 2).to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["grace"], json!(false));

    // The rebuilt row refuses B, and A's old id still releases it.
    let (reply, _) = s.handle(B, "/v1/claim", claim_body(B, 7, "builder").to_string().as_bytes());
    let refusal: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(
        (refusal["reason"].clone(), refusal["held_by"].clone()),
        (json!("held"), json!(A))
    );
    let release = json!({"host_id": A, "assignment_id": id, "outcome": "verdict"});
    let (reply, _) = s.handle(A, "/v1/release", release.to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(true));
}

#[tokio::test]
async fn the_captain_never_refuses_cap() {
    // B reports 1 free slot; the captain still grants every claim it makes,
    // because the worker bounds its own claims (#12864).
    let s = open_server("node-b");
    s.handle(B, "/v1/heartbeat", hb_body(B, json!([]), 1).to_string().as_bytes());
    for item in 1..=5 {
        let (reply, call) =
            s.handle(B, "/v1/claim", claim_body(B, item, "builder").to_string().as_bytes());
        let body = serde_json::from_str::<Value>(&reply.body).unwrap();
        assert_eq!(body["granted"], json!(true), "item {item}: {body}");
        assert_ne!(call.reason.as_deref(), Some("cap"));
    }
}

#[tokio::test]
async fn claim_lost_holds_the_item_and_is_counted_once_flushed() {
    let s = open_server("node-a");
    let (reply, _) = s.handle(A, "/v1/claim", claim_body(A, 9, "judge").to_string().as_bytes());
    let id = serde_json::from_str::<Value>(&reply.body).unwrap()["assignment_id"]
        .as_str()
        .unwrap()
        .to_string();
    let refuse = json!({"host_id": A, "assignment_id": id, "reason": "claim_lost"});
    let (reply, call) = s.handle(A, "/v1/refuse", refuse.to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(true));
    assert_eq!(call.item, Some(("acme/w".to_string(), 9, "judge".to_string())));
    let (reply, _) = s.handle(B, "/v1/claim", claim_body(B, 9, "judge").to_string().as_bytes());
    let refusal: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(refusal["reason"], json!("held"));
    assert!(refusal.get("held_by").is_none(), "the owner is outside fleet mode");
    let c = s.counters.lock().unwrap().clone();
    assert_eq!(c.claim_lost_after_grant, 1);
    assert_eq!(c.refusals.get(&("refuse", "claim_lost".to_string())), Some(&1));
    assert_eq!(c.refusals.get(&("claim", "held".to_string())), Some(&1));
}

#[tokio::test]
async fn a_reload_replaces_the_roster() {
    let s = open_server("node-c");
    let addr = listen(Arc::clone(&s)).await;
    assert_eq!(
        post(addr, "/v1/heartbeat", &hb_body("worker-c", json!([]), 1))
            .await
            .0,
        403
    );
    let mut hosts = BTreeMap::new();
    hosts.insert(
        "worker-c".to_string(),
        RosterHost {
            tailnet_node: Some("node-c".into()),
            fleet_mode: false,
        },
    );
    s.set_roster(Roster::new(hosts));
    assert_eq!(
        post(addr, "/v1/heartbeat", &hb_body("worker-c", json!([]), 1))
            .await
            .0,
        200
    );
}

/// #12541: a release that did not move the item holds its `(repo, item,
/// step)` fleet-wide; the next host's claim is refused `held`, counted and
/// span-reasoned as the no-progress cooldown, until the hold ends.
#[tokio::test]
async fn a_no_progress_release_refuses_every_hosts_next_claim_until_the_cooldown_ends() {
    let clock = Arc::new(ManualClock::default());
    let s = server(identity("node-a"), Arc::clone(&clock));
    clock.set(100);
    let (reply, _) =
        s.handle(A, "/v1/claim", claim_body(A, 9, "champion_merge").to_string().as_bytes());
    let id = serde_json::from_str::<Value>(&reply.body).unwrap()["assignment_id"]
        .as_str()
        .unwrap()
        .to_string();
    let release = json!({"host_id": A, "assignment_id": id, "outcome": "noop"});
    let (reply, call) = s.handle(A, "/v1/release", release.to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(true));
    assert_eq!(call.item, Some(("acme/w".to_string(), 9, "champion_merge".to_string())));

    for host in [B, A] {
        let (reply, call) = s.handle(
            host,
            "/v1/claim",
            claim_body(host, 9, "champion_merge").to_string().as_bytes(),
        );
        let refusal: Value = serde_json::from_str(&reply.body).unwrap();
        assert_eq!(refusal["granted"], json!(false), "{host}");
        assert_eq!(refusal["reason"], json!("cooldown"), "a hold is not a live claim (`held`)");
        assert_eq!(refusal["retry_after_s"], json!(1800));
        assert_eq!(call.reason.as_deref(), Some(NO_PROGRESS_REASON));
        assert_eq!(call.retry_after_s, Some(1800));
        let hold = call.hold.expect("a hold refusal names its hold");
        assert_eq!((hold.rung, hold.set_by_outcome.as_str()), (1, "noop"));
        assert!(!hold.set_by_assignment_id.is_empty());
    }
    let c = s.counters.lock().unwrap().clone();
    assert_eq!(c.refusals.get(&("claim", NO_PROGRESS_REASON.to_string())), Some(&2));
    assert_eq!(c.refusals.get(&("claim", "held".to_string())), None, "counted once");

    clock.set(100 + 1800);
    let (reply, _) =
        s.handle(B, "/v1/claim", claim_body(B, 9, "champion_merge").to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["granted"], json!(true));
}

/// The version of the daemon under test, with one older and one newer than
/// it, so the test holds after every version bump.
fn versions_around_this_build() -> (Version, Version, Version) {
    let same = Version::parse(crate::fleet_dispatch::worker::DAEMON_VERSION).unwrap();
    let newer = same.next_patch();
    let older = if same.patch > 0 {
        Version {
            patch: same.patch - 1,
            ..same
        }
    } else {
        Version {
            minor: same.minor.saturating_sub(1),
            patch: 0,
            ..same
        }
    };
    (older, same, newer)
}

/// #17966: a Champion merge that stopped on the worker (`skipped`, gate
/// `facts_unread`) is read from the step's own log section and released as
/// the worker releases it, the gate and the daemon version beside the
/// outcome word. The captain holds the triple against that daemon and
/// against an older one, and admits a newer one at once. A version that does
/// not parse decides by time alone, and the fields stay optional: a release
/// without them holds as before.
#[test]
fn a_hold_a_worker_caused_from_the_step_log_ends_for_a_newer_daemons_claim() {
    use crate::fleet_dispatch::worker::{release_body, release_inputs};
    use crate::sweep_registry::step_spawn::capture::{section_outcome, section_release_class};

    let (older, same, newer) = versions_around_this_build();
    let clock = Arc::new(ManualClock::default());
    let s = server(identity("node-a"), Arc::clone(&clock));
    clock.set(100);
    let (reply, _) =
        s.handle(A, "/v1/claim", claim_body(A, 9, "champion_merge").to_string().as_bytes());
    let id = serde_json::from_str::<Value>(&reply.body).unwrap()["assignment_id"]
        .as_str()
        .unwrap()
        .to_string();

    // The step's log: what the worker reads at the step's end (#16720).
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("step.log");
    std::fs::write(
        &log,
        "==== loom-daemon dispatch: t sweep_id=s-1 item=9 step=champion_merge ====\n\
         CHAMPION-STEP mode=pr item=9 outcome=skipped reason=facts_unread\n",
    )
    .unwrap();
    let section = section_outcome(&log, "s-1", StepRole::ChampionMerge, 9).unwrap();
    let class = section_release_class(Some(&section));
    let reason = section.reason.as_str();
    let gate = section.champion_gate.as_deref();
    assert_eq!((class, reason, gate), ("noop", "skipped", Some("facts_unread")));
    // The release sends no inputs at this gate, so the hold is time-only.
    let inputs = release_inputs(None, class, Some(reason), gate);
    assert!(inputs.is_none());
    let mut body = release_body(&id, class, gate, inputs, None);
    body.host_id = A.to_string();
    let wire = serde_json::to_value(&body).unwrap();
    assert_eq!(wire["outcome"], json!("noop"), "the outcome word, as before");
    assert_eq!(wire["gate"], json!("facts_unread"));
    assert_eq!(wire["daemon_version"], json!(same.to_string()));
    let (reply, call) = s.handle(A, "/v1/release", wire.to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(true));
    assert_eq!(call.reason.as_deref(), Some("noop"));

    // The same daemon, whoever asks, is held for the rest of the first rung.
    let claim_with = |host: &str, version: Option<&Version>| {
        let mut body = claim_body(host, 9, "champion_merge");
        if let Some(v) = version {
            body["daemon_version"] = json!(v.to_string());
        }
        let (reply, call) = s.handle(host, "/v1/claim", body.to_string().as_bytes());
        (serde_json::from_str::<Value>(&reply.body).unwrap(), call)
    };
    for host in [B, A] {
        let (refusal, call) = claim_with(host, Some(&same));
        assert_eq!(refusal["granted"], json!(false), "{host}");
        assert_eq!(refusal["reason"], json!("cooldown"), "{host}");
        assert_eq!(refusal["retry_after_s"], json!(1800), "{host}");
        assert_eq!(refusal["hold_daemon_version"], json!(same.to_string()), "{host}");
        assert_eq!(call.reason.as_deref(), Some(NO_PROGRESS_REASON), "{host}");
        let hold = call.hold.expect("a hold refusal names its hold");
        assert_eq!(
            (hold.rung, hold.set_by_outcome.as_str()),
            (0, "noop"),
            "no streak of the item's"
        );
    }
    // An older daemon, one that names none, and a version that does not
    // parse: held, by time alone.
    for version in [Some(older.to_string()), None, Some("0.20-dev".to_string())] {
        let mut body = claim_body(B, 9, "champion_merge");
        if let Some(v) = &version {
            body["daemon_version"] = json!(v);
        }
        let (reply, _) = s.handle(B, "/v1/claim", body.to_string().as_bytes());
        let refusal: Value = serde_json::from_str(&reply.body).unwrap();
        assert_eq!(refusal["granted"], json!(false), "{version:?}");
        assert_eq!(refusal["reason"], json!("cooldown"), "{version:?}");
    }
    // A newer daemon is admitted at once.
    let (grant, _) = claim_with(B, Some(&newer));
    assert_eq!(grant["granted"], json!(true));
    // `host_lost` ends the row and touches no hold, so what follows is the
    // lift's doing alone.
    let held = grant["assignment_id"].as_str().unwrap().to_string();
    s.handle(
        B,
        "/v1/release",
        json!({"host_id": B, "assignment_id": held, "outcome": "host_lost"})
            .to_string()
            .as_bytes(),
    );
    // The hold is gone for the fleet: the older daemon is admitted too.
    let (grant, _) = claim_with(A, Some(&older));
    assert_eq!(grant["granted"], json!(true), "ended for everyone");
    let held = grant["assignment_id"].as_str().unwrap().to_string();
    s.handle(
        A,
        "/v1/release",
        json!({"host_id": A, "assignment_id": held, "outcome": "host_lost"})
            .to_string()
            .as_bytes(),
    );

    // A release without the new fields holds as before: by time alone, for
    // every version.
    let (reply, _) =
        s.handle(A, "/v1/claim", claim_body(A, 8, "champion_merge").to_string().as_bytes());
    let id = serde_json::from_str::<Value>(&reply.body).unwrap()["assignment_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (reply, _) = s.handle(
        A,
        "/v1/release",
        json!({"host_id": A, "assignment_id": id, "outcome": "noop"})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(true));
    let mut body = claim_body(B, 8, "champion_merge");
    body["daemon_version"] = json!(newer.to_string());
    let (reply, call) = s.handle(B, "/v1/claim", body.to_string().as_bytes());
    let refusal: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(refusal["reason"], json!("cooldown"), "an ordinary hold lifts for no version");
    let hold = call.hold.expect("a hold refusal names its hold");
    assert_eq!((hold.rung, hold.set_by_outcome.as_str()), (1, "noop"));
}

#[test]
fn requeued_pin_missing_keeps_the_short_wait_and_lets_newer_daemons_claim() {
    use crate::fleet_dispatch::worker::release_body;
    use crate::sweep_registry::step_spawn::capture::{section_outcome, section_release_class};

    let (_, same, newer) = versions_around_this_build();
    for (gate, newer_granted) in [("pin_missing", true), ("ci_pending", false)] {
        let clock = Arc::new(ManualClock::default());
        let s = server(identity("node-a"), Arc::clone(&clock));
        clock.set(100);
        let (reply, _) =
            s.handle(A, "/v1/claim", claim_body(A, 9, "champion_merge").to_string().as_bytes());
        let answer = serde_json::from_str::<Value>(&reply.body).unwrap();
        let id = answer["assignment_id"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("step.log");
        std::fs::write(
            &log,
            format!("==== loom-daemon dispatch: t sweep_id=s-1 item=9 step=champion_merge ====\n                     CHAMPION-STEP mode=pr item=9 outcome=requeued reason={gate}\n"),
        ).unwrap();
        let section = section_outcome(&log, "s-1", StepRole::ChampionMerge, 9).unwrap();
        let class = section_release_class(Some(&section));
        assert_eq!(class, "ci_wait");
        let mut release = release_body(id, class, section.champion_gate.as_deref(), None, None);
        release.host_id = A.to_string();
        let (reply, _) = s.handle(A, "/v1/release", &serde_json::to_vec(&release).unwrap());
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(true));

        clock.set(101);
        let claim = |version: Version| {
            let mut body = claim_body(B, 9, "champion_merge");
            body["daemon_version"] = json!(version.to_string());
            let (reply, _) = s.handle(B, "/v1/claim", body.to_string().as_bytes());
            serde_json::from_str::<Value>(&reply.body).unwrap()
        };
        let refusal = claim(same);
        assert_eq!(refusal["retry_after_s"], json!(299), "{gate}");
        assert_eq!(refusal.get("hold_daemon_version").is_some(), newer_granted, "{gate}");
        let answer = claim(newer);
        assert_eq!(answer["granted"], json!(newer_granted), "{gate}: {answer}");
    }
}

/// #17966: an offer through `next` is granted as a claim would be, so a
/// host on a newer daemon is offered the item a worker-caused hold covers,
/// and a host on the releasing daemon is not.
#[test]
fn next_offers_a_worker_caused_hold_to_a_newer_daemon_only() {
    let (older, same, newer) = versions_around_this_build();
    let s = open_server("node-a");
    s.queue().refresh_repos([&merge_snapshot("acme/w", &[9])]);
    let queued: Vec<_> = s
        .queue()
        .repo_entries("acme/w")
        .iter()
        .map(|e| (e.item, e.step))
        .collect();
    assert_eq!(queued, [(9, StepRole::ChampionMerge)], "the fixture is a merge candidate");
    let ask = |host: &str, version: &Version| {
        let mut body = next_body(host, 5, &["champion"]);
        body["daemon_version"] = json!(version.to_string());
        let (reply, _) = s.handle(host, "/v1/next", body.to_string().as_bytes());
        assert_eq!(reply.status, 200, "{}", reply.body);
        serde_json::from_str(&reply.body).unwrap()
    };
    // The stale daemon draws the item and stops on a read it could not do.
    let (reply, _) =
        s.handle(A, "/v1/claim", claim_body(A, 9, "champion_merge").to_string().as_bytes());
    let id = serde_json::from_str::<Value>(&reply.body).unwrap()["assignment_id"]
        .as_str()
        .unwrap()
        .to_string();
    let rel = json!({"host_id": A, "assignment_id": id, "outcome": "noop",
            "gate": "facts_unread", "daemon_version": same.to_string()});
    s.handle(A, "/v1/release", rel.to_string().as_bytes());
    assert!(offered(&ask(B, &same)).is_empty(), "the releasing daemon's version is held");
    assert!(offered(&ask(B, &older)).is_empty(), "an older daemon is held");

    // Both a direct claim and an offer use the merge-slot policy. Neither
    // may consume the upgrade's bypass when a different PR occupies it.
    let claim = |host: &str, pr: u64, version: Version| {
        let mut body = claim_body(host, pr, "champion_merge");
        body["daemon_version"] = json!(version.to_string());
        let (reply, _) = s.handle(host, "/v1/claim", body.to_string().as_bytes());
        serde_json::from_str::<Value>(&reply.body).unwrap()
    };
    let slot = claim(A, 10, same);
    let slot_id = slot["assignment_id"].as_str().unwrap();
    let denied = claim(B, 9, newer);
    assert_eq!(denied["reason"], json!("held"));
    assert!(offered(&ask(B, &newer)).is_empty());
    let rel = json!({"host_id": A, "assignment_id": slot_id, "outcome": "host_lost"});
    s.handle(A, "/v1/release", rel.to_string().as_bytes());
    assert_eq!(claim(A, 9, same)["reason"], json!("cooldown"));
    assert!(offered(&ask(A, &same)).is_empty());

    assert_eq!(offered(&ask(B, &newer)), [("acme/w".into(), 9)], "a newer daemon is offered it");
}

/// #16722: a no-progress release that carries its kind and inputs stores
/// them on the hold; a claim with equal inputs is refused `unchanged`
/// (span reason `unchanged_inputs`, the hold's rung and kind on the span)
/// and climbs the ladder once the hold has ended; changed inputs are granted.
#[tokio::test]
async fn equal_inputs_are_refused_unchanged_and_changed_ones_granted() {
    let clock = Arc::new(ManualClock::default());
    let s = server(identity("node-a"), Arc::clone(&clock));
    clock.set(100);
    let fp = json!({"head": "h1", "base": "b1", "labels": "l1:x", "checks": "p0:y",
                    "trusted": "v2/t1:z/r0:x/auth"});
    let with_inputs = |host: &str, fp: &Value| {
        let mut body = claim_body(host, 9, "champion_merge");
        body["kind"] = json!("champion_hold_reevaluate");
        body["fingerprint"] = fp.clone();
        body.to_string()
    };
    let (reply, _) = s.handle(A, "/v1/claim", with_inputs(A, &fp).as_bytes());
    let id = serde_json::from_str::<Value>(&reply.body).unwrap()["assignment_id"]
        .as_str()
        .unwrap()
        .to_string();
    let release = json!({"host_id": A, "assignment_id": id, "outcome": "noop",
                         "kind": "champion_hold_reevaluate", "fingerprint": fp});
    let (reply, _) = s.handle(A, "/v1/release", release.to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(true));

    // The hold has ended: equal inputs climb it to the second rung.
    clock.set(100 + 1800);
    let (reply, call) = s.handle(B, "/v1/claim", with_inputs(B, &fp).as_bytes());
    let refusal: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(refusal["granted"], json!(false));
    assert_eq!(refusal["reason"], json!("unchanged"));
    assert_eq!(refusal["retry_after_s"], json!(7200));
    assert_eq!(call.reason.as_deref(), Some(UNCHANGED_REASON));
    let hold = call.hold.expect("an unchanged refusal names its hold");
    assert_eq!(hold.rung, 2);
    assert_eq!(hold.kind.as_deref(), Some("champion_hold_reevaluate"));
    // #17408: the refused worker is told the same kind.
    assert_eq!(refusal["hold_kind"], json!("champion_hold_reevaluate"));
    let c = s.counters.lock().unwrap().clone();
    assert_eq!(c.refusals.get(&("claim", UNCHANGED_REASON.to_string())), Some(&1));

    // An older worker's claim (no inputs) gets today's time-only refusal.
    let (reply, _) =
        s.handle(B, "/v1/claim", claim_body(B, 9, "champion_merge").to_string().as_bytes());
    let refusal: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(refusal["reason"], json!("cooldown"));
    assert_eq!(refusal["hold_kind"], json!("champion_hold_reevaluate"));

    // A legacy worker observed only comments. Its fingerprint cannot
    // establish equality, so the time-only refusal stands.
    let mut partial = fp.clone();
    partial["trusted"] = json!("t1:z");
    let (reply, _) = s.handle(B, "/v1/claim", with_inputs(B, &partial).as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["reason"], json!("cooldown"));

    // A new trusted review at the same head: granted inside the hold.
    let mut changed = fp.clone();
    changed["trusted"] = json!("v2/t2:w/r1:x/auth");
    let (reply, _) = s.handle(B, "/v1/claim", with_inputs(B, &changed).as_bytes());
    let reply: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(reply["granted"], json!(true));

    // So is a formal review dismissed: the next run stores its inputs again,
    // an equal claim on them is refused, and the dismissed review is a change.
    let release = json!({"host_id": B, "assignment_id": reply["assignment_id"],
                         "outcome": "noop", "kind": "champion_hold_reevaluate",
                         "fingerprint": changed});
    let (reply, _) = s.handle(B, "/v1/release", release.to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(true));
    clock.set(100 + 1800 + 1800);
    let (reply, _) = s.handle(B, "/v1/claim", with_inputs(B, &changed).as_bytes());
    assert_eq!(
        serde_json::from_str::<Value>(&reply.body).unwrap()["reason"],
        json!("unchanged")
    );
    let mut dismissed = changed.clone();
    dismissed["trusted"] = json!("v2/t2:w/r1:y/auth");
    let (reply, _) = s.handle(B, "/v1/claim", with_inputs(B, &dismissed).as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["granted"], json!(true));
}

/// #16722: `kind` is a worker-supplied token. One outside the scoped set is
/// dropped at the wire, so the hold stores no inputs and no refusal span
/// carries it as `hold_kind`; the hold stays time-only.
#[tokio::test]
async fn an_unscoped_kind_is_never_stored_or_emitted_as_hold_kind() {
    let clock = Arc::new(ManualClock::default());
    let s = server(identity("node-a"), Arc::clone(&clock));
    clock.set(100);
    let fp = json!({"head": "h1", "base": "b1", "labels": "l1:x", "checks": "p0:y",
                    "trusted": "t1:z"});
    let with_inputs = |host: &str| {
        let mut body = claim_body(host, 9, "champion_merge");
        body["kind"] = json!("not-a-kind\u{1b}[31m");
        body["fingerprint"] = fp.clone();
        body.to_string()
    };
    let (reply, _) = s.handle(A, "/v1/claim", with_inputs(A).as_bytes());
    let id = serde_json::from_str::<Value>(&reply.body).unwrap()["assignment_id"]
        .as_str()
        .unwrap()
        .to_string();
    let release = json!({"host_id": A, "assignment_id": id, "outcome": "noop",
                         "kind": "not-a-kind\u{1b}[31m", "fingerprint": fp});
    let (reply, _) = s.handle(A, "/v1/release", release.to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(true));

    // Inside the hold: the time-only refusal, naming no kind.
    clock.set(200);
    let (reply, call) = s.handle(B, "/v1/claim", with_inputs(B).as_bytes());
    let refusal: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(refusal["reason"], json!("cooldown"));
    assert!(refusal.get("hold_kind").is_none(), "{refusal}");
    let hold = call.hold.expect("a cooldown refusal names its hold");
    assert_eq!(hold.kind, None);
    // After it: granted, not re-armed as unchanged.
    clock.set(100 + 1800);
    let (reply, _) = s.handle(B, "/v1/claim", with_inputs(B).as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["granted"], json!(true));
}

// Queue candidates are discovery fixtures only; every refusal still goes through
// the server's authenticated-host/body check and the real assignment table.
fn refusal_queue_snapshot(updated_at: &str) -> RepoSnapshot {
    RepoSnapshot {
        slug: "acme/w".to_string(),
        source: Source::Worklist,
        tier: Tier::Mirror,
        status: RepoStatus::Ok,
        rows: vec![RestIssue {
            number: 7,
            title: None,
            labels: vec!["loom:issue".to_string()],
            created_at: Some("2026-10-19T10:00:00Z".to_string()),
            updated_at: Some(updated_at.to_string()),
            closed_at: None,
            state: "open".to_string(),
            body: None,
            author: None,
            author_association: None,
            is_pull_request: false,
            comments: Some(0),
            open_sub_issues: None,
            labels_at: None,
            draft: false,
        }],
        pulls: None,
        extras: BTreeMap::new(),
        watermark: None,
    }
}

fn queue_assignment(s: &Server<StaticIdentity>) -> String {
    let (reply, _) = s.handle(A, "/v1/claim", claim_body(A, 7, "builder").to_string().as_bytes());
    let grant: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(grant["granted"], json!(true));
    grant["assignment_id"].as_str().unwrap().to_string()
}

fn refuse_assignment(s: &Server<StaticIdentity>, host: &str, id: &str, reason: &str) -> bool {
    let request = json!({"host_id": host, "assignment_id": id, "reason": reason});
    let (reply, _) = s.handle(host, "/v1/refuse", request.to_string().as_bytes());
    assert_eq!(reply.status, 200);
    serde_json::from_str::<Value>(&reply.body).unwrap()["known"]
        .as_bool()
        .unwrap()
}

#[test]
fn unknown_refusal_preserves_queue_and_same_revision_refresh() {
    for foreign in [true, false] {
        for reason in ["stale", "claim_lost"] {
            let s = open_server("node-a");
            let snapshot = refusal_queue_snapshot("2026-10-19T10:00:00Z");
            s.queue().refresh_repos([&snapshot]);
            let id = queue_assignment(&s);
            let before = s.queue().repo_entries("acme/w").to_vec();
            assert_eq!(before.len(), 1);
            let refused_id = if foreign {
                id.as_str()
            } else {
                "nonexistent-assignment"
            };
            assert!(!refuse_assignment(&s, B, refused_id, reason));
            assert_eq!(s.queue().repo_entries("acme/w"), before);
            assert_eq!(s.queue().tombstones(), 0);
            s.queue().refresh_repos([&snapshot]);
            assert_eq!(s.queue().repo_entries("acme/w"), before);
            assert_eq!(s.queue().tombstones(), 0);
            // A still owns the exact assignment; B's refusal changed neither half.
            assert_eq!(queue_assignment(&s), id);
        }
    }
}

#[test]
fn already_held_refusal_preserves_refreshed_queue_candidate() {
    for host in [A, B] {
        for reason in ["stale", "claim_lost"] {
            let s = open_server("node-a");
            let old = refusal_queue_snapshot("2026-10-19T10:00:00Z");
            s.queue().refresh_repos([&old]);
            let id = queue_assignment(&s);
            assert!(refuse_assignment(&s, A, &id, "claim_lost"));
            assert_eq!((s.queue_len(), s.queue().tombstones()), (0, 1));
            let newer = refusal_queue_snapshot("2026-10-19T11:00:00Z");
            s.queue().refresh_repos([&newer]);
            let before = s.queue().repo_entries("acme/w").to_vec();
            assert_eq!(before.len(), 1);
            assert_eq!(s.queue().tombstones(), 0);
            assert!(!refuse_assignment(&s, host, &id, reason));
            assert_eq!(s.queue().repo_entries("acme/w"), before);
            assert_eq!(s.queue().tombstones(), 0);
            s.queue().refresh_repos([&newer]);
            assert_eq!(s.queue().repo_entries("acme/w"), before);
            assert_eq!(s.queue().tombstones(), 0);
        }
    }
}

#[test]
fn accepted_owner_refusal_tombstones_only_the_current_revision() {
    for reason in ["stale", "claim_lost"] {
        let s = open_server("node-a");
        let old = refusal_queue_snapshot("2026-10-19T10:00:00Z");
        s.queue().refresh_repos([&old]);
        let id = queue_assignment(&s);
        assert!(refuse_assignment(&s, A, &id, reason));
        assert_eq!((s.queue_len(), s.queue().tombstones()), (0, 1));
        s.queue().refresh_repos([&old]);
        assert_eq!((s.queue_len(), s.queue().tombstones()), (0, 1));
        let newer = refusal_queue_snapshot("2026-10-19T11:00:00Z");
        s.queue().refresh_repos([&newer]);
        assert_eq!((s.queue_len(), s.queue().tombstones()), (1, 0));
    }
}

/// #12873: a sweep's points carry the table's gauges beside the counter
/// deltas, from a heartbeat with a step start; a roster host that never
/// heartbeated has no point at all.
#[tokio::test]
async fn a_sweep_emits_the_tables_gauges_with_the_counters() {
    use crate::telemetry::ops::{MetricName, MetricValue};
    let s = open_server("node-a");
    let live = json!([{"repo": "acme/w", "item": 3, "step": "judge",
                       "started_at": "2026-10-20T11:00:00Z"}]);
    s.handle(A, "/v1/heartbeat", hb_body(A, live, 2).to_string().as_bytes());
    let now: chrono::DateTime<chrono::Utc> = "2026-10-20T12:00:00Z".parse().unwrap();
    let points = s.sweep_points(now);
    let find = |name: MetricName, host: Option<&str>, state: Option<&str>| {
        points
            .iter()
            .find(|p| {
                p.name == name
                    && p.labels.get("host").map(String::as_str) == host
                    && p.labels.get("state").map(String::as_str) == state
            })
            .map(|p| match p.value {
                MetricValue::Int(v) => v,
                MetricValue::Double(_) => panic!("int gauges"),
            })
    };
    assert_eq!(find(MetricName::FleetDispatchRows, Some(A), Some("live")), Some(1));
    assert_eq!(find(MetricName::FleetDispatchRows, Some(A), Some("granted")), Some(0));
    assert_eq!(find(MetricName::FleetDispatchRows, None, Some("held")), Some(0));
    assert_eq!(find(MetricName::FleetDispatchFreeSlotsReported, Some(A), None), Some(2));
    assert_eq!(find(MetricName::FleetDispatchLiveReported, Some(A), None), Some(1));
    assert_eq!(find(MetricName::FleetDispatchOldestLiveAgeSec, Some(A), None), Some(3600));
    assert!(
        !points
            .iter()
            .any(|p| p.labels.get("host").map(String::as_str) == Some(B)),
        "a host never heard from has no point, never 0"
    );
}

// ---------------------------------------------------------------- the queue feed's startup path

#[test]
fn the_queue_refresh_setting_is_positive_whole_seconds_or_the_default() {
    let secs = |v: Value| queue_refresh_in(&v);
    let default = Duration::from_secs(DEFAULT_REFRESH_SECS);
    assert_eq!(secs(json!({})), (default, None));
    assert_eq!(
        secs(json!({"fleetDispatch": {"queueRefreshSecs": 120}})).0,
        Duration::from_secs(120)
    );
    for bad in [json!(0), json!("soon"), json!(1.5), json!(-3), json!(null)] {
        let (got, warning) = secs(json!({"fleetDispatch": {"queueRefreshSecs": bad}}));
        assert_eq!(got, default, "{bad}");
        if !bad.is_null() {
            assert!(warning.is_some_and(|w| w.contains(QUEUE_REFRESH_KEY)), "{bad}");
        }
    }
}

fn mirror_config() -> Value {
    json!({"forge": {"mirror": {"origin": "mirror.example.com", "keyRef": "file:/k"}}})
}

#[tokio::test]
async fn startup_applies_the_refresh_period_and_stays_off_without_a_usable_mirror() {
    let key_ok = |_: &crate::key_ref::KeyRef, _: &crate::aws_ssm::AwsAccess<'_>| {
        Ok("2ge_test_key_0123456789abcdef".to_string())
    };
    let key_bad = |_: &crate::key_ref::KeyRef, _: &crate::aws_ssm::AwsAccess<'_>| {
        Err("no such key".to_string())
    };
    let due_after = |s: &Server<StaticIdentity>, clock: &ManualClock, at: u64| {
        s.queue().not_modified(Mono(Duration::from_secs(0)));
        clock.set(at);
        s.queue_refresh_due()
    };
    let cases: [(Value, bool, &crate::forge_mirror::KeyReader<'_>); 3] = [
        (json!({"fleetDispatch": {"queueRefreshSecs": 120}}), false, &key_ok),
        (merge(mirror_config(), 120), false, &key_bad),
        (merge(mirror_config(), 120), true, &key_ok),
    ];
    let workspace = tempfile::tempdir().unwrap();
    for (effective, feed_runs, read_key) in cases {
        let clock = Arc::new(ManualClock::default());
        let s = server(identity(A), Arc::clone(&clock));
        let handle = start_queue_feed(&s, &effective, workspace.path(), read_key);
        assert_eq!(handle.is_some(), feed_runs);
        if let Some(h) = handle {
            h.abort();
        }
        assert!(!due_after(&s, &clock, 119), "not due before the configured period");
        assert!(due_after(&s, &clock, 120), "due at the configured period");
        assert_eq!(s.queue_len(), 0, "the queue starts empty");
    }
}

fn merge(mut base: Value, refresh: u64) -> Value {
    base["fleetDispatch"] = json!({"queueRefreshSecs": refresh});
    base
}

/// A loopback mirror serving a worklist (ETag-conditional) and a change stream.
#[derive(Default)]
struct MirrorState {
    version: u32,
    worklist: Value,
    changes: Value,
    /// `(path, status)` per request.
    log: Vec<(String, u16)>,
}

type Mirror = Arc<std::sync::Mutex<MirrorState>>;

fn fake_mirror(state: Mirror) -> SocketAddr {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = Vec::new();
            let mut b = [0u8; 1];
            while buf.len() < 16_384 && !buf.ends_with(b"\r\n\r\n") {
                match stream.read(&mut b) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => buf.push(b[0]),
                }
            }
            let head = String::from_utf8_lossy(&buf).into_owned();
            let path = head
                .lines()
                .next()
                .and_then(|l| l.split(' ').nth(1))
                .unwrap_or_default()
                .split('?')
                .next()
                .unwrap_or_default()
                .to_string();
            let none_match = head
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("if-none-match:"))
                .map(|l| l[14..].trim().to_string());
            let mut st = state.lock().unwrap();
            let etag = format!("\"v{}\"", st.version);
            let (status, body) = if path == "/v1/mirror/worklist" {
                if none_match.as_deref() == Some(etag.as_str()) {
                    (304, String::new())
                } else {
                    (200, st.worklist.to_string())
                }
            } else if path == "/v1/changes" {
                (200, st.changes.to_string())
            } else {
                (404, "{}".to_string())
            };
            st.log.push((path, status));
            drop(st);
            let reply = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nETag: {etag}\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    addr
}

fn wl_repo(slug: &str, numbers: &[u64]) -> Value {
    let items: Vec<Value> = numbers
        .iter()
        .map(|n| {
            json!({"number": n, "type": "issue", "state": "open", "labels": ["loom:issue"],
                   "created_at": "2026-10-19T10:00:00Z", "updated_at": "2026-10-19T10:00:00Z"})
        })
        .collect();
    json!({"watermark": {"known": true, "repo": slug, "latest_seq": 10,
                         "last_reconciled_at": "2026-10-20T00:00:00Z"}, "items": items})
}

fn worklist(w: &[u64], x: &[u64]) -> Value {
    json!({"repos": {"acme/w": wl_repo("acme/w", w), "acme/x": wl_repo("acme/x", x)}})
}

fn stream_page(changes: Value, w: (u64, bool)) -> Value {
    let rc = |slug: &str, latest: u64, truncated: bool| {
        json!({"next_after": latest, "more": false, "truncated": truncated,
               "watermark": {"repo": slug, "known": true, "latest_seq": latest}})
    };
    json!({"changes": changes, "cursor": "", "more": false,
           "repos": {"acme/w": rc("acme/w", w.0, w.1), "acme/x": rc("acme/x", 10, false)}})
}

async fn until(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..200 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_feed_follows_changes_refreshes_in_full_on_period_and_recovers_a_lossy_stream() {
    let state: Mirror = Arc::new(std::sync::Mutex::new(MirrorState {
        version: 1,
        worklist: worklist(&[7], &[8]),
        changes: stream_page(json!([]), (10, false)),
        log: Vec::new(),
    }));
    let addr = fake_mirror(Arc::clone(&state));
    let clock = Arc::new(ManualClock::default());
    let s = server(identity(A), Arc::clone(&clock));
    s.set_queue_refresh(Duration::from_secs(120));
    let active = crate::forge_mirror::Active::with_key(
        format!("http://{addr}"),
        "2ge_captain_key_0123456789abcdef".to_string(),
        Duration::from_secs(600),
        Duration::from_secs(1),
    );
    let workspace = tempfile::tempdir().unwrap();
    let feed = spawn_queue_feed(
        Arc::clone(&s),
        active,
        crate::forge_mirror::client::build_http().unwrap(),
        format!("http://{addr}"),
        workspace.path().to_path_buf(),
    );
    let worklist_calls = |status: Option<u16>| {
        let st = state.lock().unwrap();
        st.log
            .iter()
            .filter(|(p, c)| p == "/v1/mirror/worklist" && status.is_none_or(|s| s == *c))
            .count()
    };

    // Restart: the first pass is the full refresh.
    until("the first full refresh", || s.queue_len() == 2).await;

    // A change names only acme/w: only acme/w is re-read, though the worklist
    // also grew acme/x. The change-driven read must not eat the full read's 200.
    {
        let mut st = state.lock().unwrap();
        st.version = 2;
        st.worklist = worklist(&[7, 9], &[8, 10]);
        st.changes = stream_page(
            json!([{"seq": 11, "repo": "acme/w", "kind": "issue", "number": 9,
                    "at": "2026-10-20T00:00:00Z"}]),
            (11, false),
        );
    }
    until("the change-driven refresh", || s.queue_len() == 3).await;
    state.lock().unwrap().changes = stream_page(json!([]), (11, false));
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(s.queue_len(), 3, "a quiet stream re-reads nothing");

    // The period elapses: the full refresh picks up what the stream never named.
    clock.set(200);
    until("the full-refresh backstop", || s.queue_len() == 4).await;

    // The next period finds the worklist unchanged: a 304 only advances the age.
    let prior_not_modified = worklist_calls(Some(304));
    clock.set(400);
    until("the conditional full read", || worklist_calls(Some(304)) > prior_not_modified).await;
    // The mirror logs the response before the client receives it.
    until("the client to advance the full-refresh age", || !s.queue_refresh_due()).await;
    assert_eq!(s.queue_len(), 4);

    // A truncated cursor means changes were missed: the next full refresh
    // recovers them with no period elapsing.
    {
        let mut st = state.lock().unwrap();
        st.version = 3;
        st.worklist = worklist(&[7], &[8, 10]);
        st.changes = stream_page(json!([]), (5, true));
    }
    until("the lossy-stream recovery", || s.queue_len() == 3).await;
    feed.abort();
}

/// #17660, end to end on the captain: the feed classifies under its
/// workspace's trust rules, so the unlabeled hold digest a fleet App wrote is
/// never queued, while an outsider's copy of it is queued for Curator.
#[tokio::test(flavor = "multi_thread")]
async fn the_feed_never_queues_the_fleets_hold_digest() {
    use crate::stale_blocked::digest::{DIGEST_MARKER, DIGEST_TITLE};
    let body = format!("{DIGEST_MARKER}\n| PR | Hold reason |\n");
    let item = |number: u64, author: &str| {
        json!({"number": number, "type": "issue", "state": "open", "labels": [],
               "title": DIGEST_TITLE, "body": body, "author": author,
               "author_association": "CONTRIBUTOR",
               "created_at": "2026-10-19T10:00:00Z", "updated_at": "2026-10-19T10:00:00Z"})
    };
    let mut listed = worklist(&[], &[]);
    listed["repos"]["acme/w"]["items"] = json!([
        item(6877, "loom-fleet-dispatch[bot]"),
        item(6878, "mallory")
    ]);
    let state: Mirror = Arc::new(std::sync::Mutex::new(MirrorState {
        version: 1,
        worklist: listed,
        changes: stream_page(json!([]), (10, false)),
        log: Vec::new(),
    }));
    let addr = fake_mirror(Arc::clone(&state));
    let s = server(identity(A), Arc::new(ManualClock::default()));
    let active = crate::forge_mirror::Active::with_key(
        format!("http://{addr}"),
        "2ge_captain_key_0123456789abcdef".to_string(),
        Duration::from_secs(600),
        Duration::from_secs(1),
    );
    let workspace = tempfile::tempdir().unwrap();
    let feed = spawn_queue_feed(
        Arc::clone(&s),
        active,
        crate::forge_mirror::client::build_http().unwrap(),
        format!("http://{addr}"),
        workspace.path().to_path_buf(),
    );
    until("the first full refresh", || !s.queue_refresh_due()).await;
    let queued: Vec<(u32, StepRole)> = s.queue().entries().map(|e| (e.item, e.step)).collect();
    assert_eq!(queued, vec![(6878, StepRole::Curator)]);
    feed.abort();
}

// ---------------------------------------------------------------------------
// `next` (#12817)
// ---------------------------------------------------------------------------

/// `slug`'s open `loom:issue` items `numbers` (each a Builder candidate).
fn next_snapshot(slug: &str, numbers: &[u32]) -> RepoSnapshot {
    let mut snap = refusal_queue_snapshot("2026-10-19T10:00:00Z");
    snap.slug = slug.to_string();
    let template = snap.rows[0].clone();
    snap.rows = numbers
        .iter()
        .map(|n| RestIssue {
            number: *n,
            ..template.clone()
        })
        .collect();
    snap
}

/// `slug`'s approved PRs `numbers` (each a Champion merge candidate), on
/// the default branch and from the same repo, so nothing parks them.
fn merge_snapshot(slug: &str, numbers: &[u32]) -> RepoSnapshot {
    let mut snap = refusal_queue_snapshot("2026-10-19T10:00:00Z");
    snap.slug = slug.to_string();
    let template = snap.rows[0].clone();
    let labels = || vec!["loom:pr".to_string()];
    snap.rows = numbers
        .iter()
        .map(|n| RestIssue {
            number: *n,
            is_pull_request: true,
            labels: labels(),
            ..template.clone()
        })
        .collect();
    snap.pulls = Some(
        numbers
            .iter()
            .map(|n| RestPull {
                number: *n,
                state: "open".into(),
                labels: labels(),
                base_ref: Some("main".into()),
                head_ref: Some(format!("feature/pr-{n}")),
                head_repo: Some(slug.to_string()),
                ..RestPull::default()
            })
            .collect(),
    );
    snap
}

fn next_body(host: &str, free: u32, roles: &[&str]) -> Value {
    json!({"host_id": host, "free_slots": free, "roles_ok": roles})
}

/// Ask `next` as `host`; the parsed answer.
fn ask_next(s: &Server<StaticIdentity>, host: &str, free: u32, roles: &[&str]) -> Value {
    let (reply, call) =
        s.handle(host, "/v1/next", next_body(host, free, roles).to_string().as_bytes());
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(call.endpoint, "/v1/next");
    serde_json::from_str(&reply.body).unwrap()
}

fn offered(answer: &Value) -> Vec<(String, u64)> {
    answer["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| (a["repo"].as_str().unwrap().to_string(), a["item"].as_u64().unwrap()))
        .collect()
}

#[test]
fn next_skips_the_known_hold_before_reserving_the_only_merge_slot() {
    // #18145: the captain lacks the trusted thread needed to offer rechecks.
    let s = open_server("node-a");
    let mut snapshot = merge_snapshot("acme/w", &[6, 7, 8]);
    snapshot.rows[0].labels.push("loom:blocked".into());
    snapshot.pulls.as_mut().unwrap()[0]
        .labels
        .push("loom:blocked".into());
    s.queue().refresh_repos([&snapshot]);
    let first = ask_next(&s, A, 2, &["champion"]);
    assert_eq!(offered(&first), [("acme/w".into(), 7)]);
    assert!(offered(&ask_next(&s, B, 1, &["champion"])).is_empty());
}

#[test]
fn a_marked_builder_remains_offerable_to_a_peer_after_a_local_pool_refusal() {
    for reason in [
        "pool_exhausted",
        "no_token_pool",
        "token_selection_failed",
        crate::step_dispatch::glm_escalation::WAIT_REASON,
    ] {
        let s = open_server("node-a");
        let mut snapshot = next_snapshot("acme/w", &[7]);
        let row = &mut snapshot.rows[0];
        row.author = Some("alice".into());
        row.author_association = Some("MEMBER".into());
        row.body = Some("<!-- loom:capability=cloud-profile:fixture -->".into());
        s.queue().refresh_repos([&snapshot]);
        let first = ask_next(&s, A, 1, &["builder"]);
        assert_eq!(offered(&first), [("acme/w".into(), 7)]);
        let id = first["assignments"][0]["assignment_id"].as_str().unwrap();
        assert!(refuse_assignment(&s, A, id, reason));
        s.queue().refresh_repos([&snapshot]);
        assert_eq!((s.queue_len(), s.queue().tombstones()), (1, 0), "{reason}");
        assert!(offered(&ask_next(&s, A, 1, &["builder"])).is_empty());
        assert_eq!(offered(&ask_next(&s, B, 1, &["builder"])), [("acme/w".into(), 7)]);
    }
}

#[test]
fn a_local_seat_refusal_leaves_the_same_pull_request_offerable_to_a_peer() {
    use crate::session_exec::refusal::{REFUSAL_EXIT_CODE, SEAT_BUSY_REASON};
    use crate::step_role::StepRole;
    use crate::sweep_registry::step_spawn::capture::{
        parse_outcome_line, seat_busy_exit_reason, StepEnd,
    };

    let mut snapshot = refusal_queue_snapshot("2026-10-19T10:00:00Z");
    snapshot.rows[0].is_pull_request = true;
    snapshot.rows[0].labels = vec!["loom:review-requested".into()];
    for early in [true, false] {
        let s = open_server("node-a");
        s.queue().refresh_repos([&snapshot]);
        let first = ask_next(&s, A, 1, &["judge"]);
        assert_eq!(offered(&first), [("acme/w".into(), 7)]);
        let first_id = first["assignments"][0]["assignment_id"].as_str().unwrap();
        assert!(offered(&ask_next(&s, B, 1, &["judge"])).is_empty());
        if early {
            assert!(refuse_assignment(&s, A, first_id, SEAT_BUSY_REASON));
            // Counted by name, not folded into `other` (#14512).
            let c = s.counters.lock().unwrap().clone();
            assert_eq!(c.refusals.get(&("refuse", "seat_busy".to_string())), Some(&1));
            assert_eq!(c.refusals.get(&("refuse", "other".to_string())), None);
        } else {
            let line = parse_outcome_line(
                "LOOM_STEP_OUTCOME role=judge target=7 class=refused reason=seat_busy",
            );
            let outcome = seat_busy_exit_reason(
                StepRole::Judge,
                7,
                StepEnd::Exited(Some(REFUSAL_EXIT_CODE)),
                line.as_ref(),
            )
            .unwrap();
            let release = json!({"host_id": A, "assignment_id": first_id, "outcome": outcome});
            let (reply, _) = s.handle(A, "/v1/release", release.to_string().as_bytes());
            assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], true);
        }
        assert_eq!((s.queue_len(), s.queue().tombstones()), (1, 0));
        s.queue().refresh_repos([&snapshot]);
        let second = ask_next(&s, B, 1, &["judge"]);
        assert_eq!(offered(&second), [("acme/w".into(), 7)]);
        assert_ne!(second["assignments"][0]["assignment_id"], first_id);
    }
}

#[test]
fn next_grants_up_to_free_slots_in_rounds_of_one_item_per_repo() {
    let s = open_server("node-a");
    let (w, x) = (next_snapshot("acme/w", &[1, 2, 3]), next_snapshot("acme/x", &[10, 11]));
    s.queue().refresh_repos([&w, &x]);
    let answer = ask_next(&s, A, 3, &["builder"]);
    assert_eq!(answer["server_epoch"], "epoch-test");
    // Round one takes one per repo, round two the next of the first.
    assert_eq!(
        offered(&answer),
        [
            ("acme/w".into(), 1),
            ("acme/x".into(), 10),
            ("acme/w".into(), 2)
        ]
    );
    for a in answer["assignments"].as_array().unwrap() {
        assert_eq!(a["step"], "builder");
        assert!(a["ttl_s"].as_u64().unwrap() > 0);
        assert!(!a["assignment_id"].as_str().unwrap().is_empty());
    }
    // The grants are rows: another host's claim is held, and A's own claim
    // returns the same assignment id.
    let (reply, _) = s.handle(
        B,
        "/v1/claim",
        json!({"host_id": B, "repo": "acme/w",
        "item": 1, "step": "builder"})
        .to_string()
        .as_bytes(),
    );
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["reason"], "held");
    // Nothing offered twice: the rest of the queue comes next.
    let more = ask_next(&s, A, 10, &["builder"]);
    assert_eq!(offered(&more), [("acme/w".into(), 3), ("acme/x".into(), 11)]);
    assert!(offered(&ask_next(&s, A, 10, &["builder"])).is_empty());
}

#[test]
fn next_answers_empty_without_an_error_when_nothing_fits() {
    let s = open_server("node-a");
    // An empty queue.
    let empty = ask_next(&s, A, 4, &["builder"]);
    assert!(offered(&empty).is_empty());
    assert_eq!(empty["server_epoch"], "epoch-test");
    // Queue present, but no slots, or the role is not runnable.
    s.queue().refresh_repos([&next_snapshot("acme/w", &[1])]);
    assert!(offered(&ask_next(&s, A, 0, &["builder"])).is_empty());
    assert!(offered(&ask_next(&s, A, 4, &["judge"])).is_empty());
    assert!(offered(&ask_next(&s, A, 4, &[])).is_empty());
    assert_eq!(s.queue_len(), 1, "an empty answer drops nothing");
    assert_eq!(offered(&ask_next(&s, A, 1, &["builder"])), [("acme/w".into(), 1)]);
}

#[test]
fn next_skips_items_another_host_holds_or_a_hold_covers() {
    let s = open_server("node-a");
    s.queue()
        .refresh_repos([&next_snapshot("acme/w", &[1, 2, 3])]);
    let (reply, _) = s.handle(
        B,
        "/v1/claim",
        json!({"host_id": B, "repo": "acme/w",
        "item": 1, "step": "builder"})
        .to_string()
        .as_bytes(),
    );
    let id = serde_json::from_str::<Value>(&reply.body).unwrap()["assignment_id"]
        .as_str()
        .unwrap()
        .to_string();
    // B's item 1 is skipped; a no-progress release holds item 2 fleet-wide.
    let (reply, _) = s.handle(A, "/v1/claim", claim_body(A, 2, "builder").to_string().as_bytes());
    let id2 = serde_json::from_str::<Value>(&reply.body).unwrap()["assignment_id"]
        .as_str()
        .unwrap()
        .to_string();
    let rel = json!({"host_id": A, "assignment_id": id2, "outcome": "failed"});
    s.handle(A, "/v1/release", rel.to_string().as_bytes());
    assert_eq!(offered(&ask_next(&s, A, 5, &["builder"])), [("acme/w".into(), 3)]);
    // B's own `next` does not re-offer its running item either.
    let _ = id;
    assert!(offered(&ask_next(&s, B, 5, &["builder"])).is_empty());
}

#[test]
fn next_is_empty_during_grace_and_a_restart_forgets_the_queue() {
    let clock = Arc::new(ManualClock::default());
    let s = server(identity("node-a"), Arc::clone(&clock));
    s.queue().refresh_repos([&next_snapshot("acme/w", &[1])]);
    clock.set(10);
    assert!(offered(&ask_next(&s, A, 3, &["builder"])).is_empty(), "grace: nothing granted");
    clock.set(91);
    assert_eq!(offered(&ask_next(&s, A, 3, &["builder"])).len(), 1);
    // A restarted captain: a new epoch on the answer, soft state gone.
    let restarted = Arc::new(Server::new(
        identity("node-a"),
        Arc::new(ManualClock::default()),
        roster(),
        Policy::default(),
        "epoch-after".into(),
    ));
    let answer = ask_next(&restarted, A, 3, &["builder"]);
    assert_eq!(answer["server_epoch"], "epoch-after");
    assert!(offered(&answer).is_empty());
    assert!(answer.get("queue_age_s").is_none(), "no full read yet");
}

#[test]
fn next_reports_the_queue_age_once_a_full_read_answered() {
    let clock = Arc::new(ManualClock::default());
    let s = server(identity("node-a"), Arc::clone(&clock));
    clock.set(100);
    s.queue().not_modified(clock.now());
    clock.set(145);
    assert_eq!(ask_next(&s, A, 1, &["builder"])["queue_age_s"], 45);
}

#[tokio::test]
async fn next_over_http_rejects_a_body_naming_another_host() {
    let s = open_server("node-a");
    s.queue().refresh_repos([&next_snapshot("acme/w", &[5])]);
    let addr = listen(Arc::clone(&s)).await;
    let (status, body) = post(addr, "/v1/next", &next_body(B, 1, &["builder"])).await;
    assert_eq!((status, body["server_epoch"].as_str()), (403, Some("epoch-test")));
    let (status, body) = post(addr, "/v1/next", &next_body(A, 1, &["builder"])).await;
    assert_eq!(status, 200);
    assert_eq!(offered(&body), [("acme/w".into(), 5)]);
    let (status, _) = post(addr, "/v1/next", &json!({"host_id": A})).await;
    assert_eq!(status, 400);
}

/// Claim `item` for `host` at `clock`, release it with `outcome`; the answer.
fn claim_release(
    s: &Server<StaticIdentity>,
    clock: &ManualClock,
    at: u64,
    host: &str,
    outcome: &str,
) -> Value {
    clock.set(at);
    let hb = hb_body(host, json!([]), 4);
    s.handle(host, "/v1/heartbeat", hb.to_string().as_bytes());
    let (reply, _) =
        s.handle(host, "/v1/claim", claim_body(host, 11, "builder").to_string().as_bytes());
    let id = serde_json::from_str::<Value>(&reply.body).unwrap()["assignment_id"]
        .as_str()
        .unwrap()
        .to_string();
    let rel = json!({"host_id": host, "assignment_id": id, "outcome": outcome});
    let (reply, _) = s.handle(host, "/v1/release", rel.to_string().as_bytes());
    serde_json::from_str(&reply.body).unwrap()
}

#[tokio::test]
async fn the_third_fast_fail_release_answers_park_once_over_the_wire() {
    // The #11930 sequence: one item fast-failing across hosts, each draw past
    // the previous no-progress hold.
    let clock = Arc::new(ManualClock::default());
    let s = server(identity("node-a"), Arc::clone(&clock));
    let first = claim_release(&s, &clock, 100, A, "fast_fail");
    assert!(first.get("park").is_none(), "no order on the first: {first}");
    let second = claim_release(&s, &clock, 2_000, B, "fast_fail");
    assert!(second.get("park").is_none());
    let third = claim_release(&s, &clock, 9_300, A, "fast_fail");
    assert_eq!(third["park"], json!(true));
    assert_eq!(third["known"], json!(true));
    // Refused afterwards, whoever asks.
    clock.set(9_400);
    let (reply, _) = s.handle(B, "/v1/claim", claim_body(B, 11, "builder").to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["reason"], json!("held"));
    // The park ended on a worker (TTL expiry or an operator's clear, from any
    // host): the hold ends with it. Asked as `judge`, since the Builder
    // step keeps its own no-progress hold.
    let judge = claim_body(B, 11, "judge").to_string();
    let (reply, _) = s.handle(B, "/v1/claim", judge.as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["reason"], json!("held"));
    // No `cause` means a TTL expiry: it ends the order, never the hold.
    let ended = json!({"host_id": B, "repo": "acme/w", "item": 11}).to_string();
    let (reply, call) = s.handle(B, "/v1/park_ended", ended.as_bytes());
    assert_eq!(reply.status, 200);
    assert_eq!(call.endpoint, "/v1/park_ended");
    let ack: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(ack["known"], json!(true));
    assert!(ack.get("park").is_none());
    let (reply, _) = s.handle(B, "/v1/claim", judge.as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["granted"], json!(true));
    // A second notice finds nothing; another host's id in the body is refused.
    let (reply, _) = s.handle(B, "/v1/park_ended", ended.as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(false));
    let (reply, _) = s.handle(A, "/v1/park_ended", ended.as_bytes());
    assert_eq!(reply.status, 403);
}

// ---------------------------------------------------------------- the filing lock (#13918)

fn filing_body(host: &str, holder: &str) -> Value {
    json!({"host_id": host, "holder": holder, "label": "architect"})
}

fn filing_lock(s: &Server<StaticIdentity>, host: &str, holder: &str) -> Value {
    let (reply, call) =
        s.handle(host, "/v1/filing-lock", filing_body(host, holder).to_string().as_bytes());
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(call.endpoint, "/v1/filing-lock");
    serde_json::from_str(&reply.body).unwrap()
}

fn filing_unlock(s: &Server<StaticIdentity>, host: &str, holder: &str) -> bool {
    let body = json!({"host_id": host, "holder": holder}).to_string();
    let (reply, _) = s.handle(host, "/v1/filing-unlock", body.as_bytes());
    assert_eq!(reply.status, 200, "{}", reply.body);
    let v: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(v["server_epoch"], "epoch-test");
    v["known"].as_bool().unwrap()
}

/// Two hosts at once: exactly one is granted, the other is held with a retry
/// hint, and after the first unlocks the second is granted.
#[test]
fn two_hosts_filing_at_once_serialise_through_the_captain() {
    let s = open_server("node-a");
    let a = filing_lock(&s, A, "a-1");
    assert_eq!(a["granted"], true);
    assert_eq!(a["ttl_s"], 60);
    let b = filing_lock(&s, B, "b-1");
    assert_eq!(b["granted"], false);
    assert_eq!(b["held_by"], A);
    assert!(b["retry_after_s"].as_u64().unwrap() >= 1);
    assert!(b.get("ttl_s").is_none());

    assert!(filing_unlock(&s, A, "a-1"));
    assert_eq!(filing_lock(&s, B, "b-1")["granted"], true);
}

#[test]
fn an_unlock_from_a_non_holder_does_not_free_the_slot() {
    let s = open_server("node-a");
    filing_lock(&s, A, "a-1");
    assert!(!filing_unlock(&s, B, "a-1"), "another host naming the holder id");
    assert!(!filing_unlock(&s, A, "stale"), "a stale holder id");
    assert_eq!(filing_lock(&s, B, "b-1")["granted"], false, "still held");
    assert!(filing_unlock(&s, A, "a-1"));
    assert!(!filing_unlock(&s, A, "a-1"), "a second unlock is a no-op");
}

/// A holder that never unlocks loses the slot at its TTL, and a refresh under
/// the same holder id extends it.
#[test]
fn a_holder_that_never_unlocks_expires_and_a_refresh_extends_the_ttl() {
    let clock = Arc::new(ManualClock::default());
    let s = server(identity("node-a"), Arc::clone(&clock));
    clock.set(100);
    assert_eq!(filing_lock(&s, A, "a-1")["granted"], true);
    clock.set(150);
    let refreshed = filing_lock(&s, A, "a-1");
    assert_eq!(refreshed["granted"], true, "the same holder is re-granted");
    clock.set(200);
    assert_eq!(filing_lock(&s, B, "b-1")["granted"], false, "refreshed to 210");
    clock.set(210);
    assert_eq!(filing_lock(&s, B, "b-1")["granted"], true, "A never unlocked: expired");
    assert!(!filing_unlock(&s, A, "a-1"), "A's late unlock must not free B's hold");
    assert_eq!(filing_lock(&s, A, "a-2")["granted"], false);
}

/// The sweep expires an abandoned hold without a request arriving.
#[test]
fn the_sweep_expires_an_abandoned_filing_hold() {
    let clock = Arc::new(ManualClock::default());
    let s = server(identity("node-a"), Arc::clone(&clock));
    clock.set(100);
    filing_lock(&s, A, "a-1");
    clock.set(161);
    s.sweep_points(chrono::Utc::now());
    s.expire_filing();
    assert_eq!(filing_lock(&s, B, "b-1")["granted"], true);
}

/// A restart empties the slot (soft state): the holder's next refresh is
/// granted again, it does not wedge.
#[test]
fn a_restarted_captain_grants_a_holders_refresh_again() {
    let first = open_server("node-a");
    filing_lock(&first, A, "a-1");
    let second = open_server("node-a");
    assert_eq!(filing_lock(&second, A, "a-1")["granted"], true);
}

// ---- the fleet-wide write hold (#17575) -------------------------------------

/// Ask `claim` as `host`; the parsed answer.
fn ask_claim(s: &Server<StaticIdentity>, host: &str, item: u64, step: &str) -> Value {
    let (reply, _) =
        s.handle(host, "/v1/claim", claim_body(host, item, step).to_string().as_bytes());
    assert_eq!(reply.status, 200, "{}", reply.body);
    serde_json::from_str(&reply.body).unwrap()
}

fn granted_id(answer: &Value) -> String {
    assert_eq!(answer["granted"], json!(true), "{answer}");
    answer["assignment_id"].as_str().unwrap().to_string()
}

fn blocked_refusal(host: &str, id: &str, retry_after_s: Option<u64>) -> Value {
    let mut request =
        json!({"host_id": host, "assignment_id": id, "reason": "content_creation_blocked"});
    if let Some(secs) = retry_after_s {
        request["retry_after_s"] = json!(secs);
    }
    request
}

fn refused_write_held(s: &Server<StaticIdentity>, host: &str, item: u64, retry_after_s: u64) {
    let (reply, call) =
        s.handle(host, "/v1/claim", claim_body(host, item, "builder").to_string().as_bytes());
    let refused: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(refused["granted"], json!(false), "{refused}");
    assert_eq!(refused["reason"], json!("write_held"), "{refused}");
    assert_eq!(refused["retry_after_s"], json!(retry_after_s), "{refused}");
    assert_eq!(
        (call.result, call.reason.as_deref(), call.retry_after_s),
        ("refused", Some("write_held"), Some(retry_after_s))
    );
}

/// The 2026-12-21 incident in miniature (#17575): two hosts were granted
/// before the block bit; the first one's refused lease comment holds every
/// other host's claim (and `next`) for the hold, the second's report behind
/// it re-arms the hold from its own `Retry-After`, the refused items are no
/// tombstones, and once the hold passes one claim goes through as the probe
/// — every other host waiting behind it — whose release lifts the hold for
/// everyone. The report goes over the wire with its `retry_after_s`.
#[tokio::test]
async fn one_hosts_content_block_holds_the_fleet_until_the_probe_lands() {
    let clock = Arc::new(ManualClock::default());
    let s = server(identity("node-a"), Arc::clone(&clock));
    clock.set(100);
    s.queue()
        .refresh_repos([&next_snapshot("acme/w", &[7, 8, 9])]);
    let addr = listen(Arc::clone(&s)).await;

    let a = granted_id(&ask_claim(&s, A, 7, "builder"));
    let b = granted_id(&ask_claim(&s, B, 8, "builder"));
    // A's lease comment is refused: GitHub blocked content creation.
    let (status, ack) = post(addr, "/v1/refuse", &blocked_refusal(A, &a, None)).await;
    assert_eq!((status, ack["known"].clone()), (200, json!(true)), "{ack}");
    refused_write_held(&s, A, 9, 60);
    // B was granted before the hold; its own refusal re-arms the hold from
    // now, for the refusal's `Retry-After`.
    let (reply, _) =
        s.handle(B, "/v1/refuse", blocked_refusal(B, &b, Some(120)).to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(true));
    refused_write_held(&s, A, 9, 120);
    // `next` offers nothing while the block stands.
    assert!(offered(&ask_next(&s, B, 2, &["builder"])).is_empty());
    // A blocked item did not fail: no tombstone, and the refusals are counted
    // by name.
    assert_eq!(s.queue().tombstones(), 0);
    let c = s.counters.lock().unwrap().clone();
    assert_eq!(
        c.refusals
            .get(&("refuse", "content_creation_blocked".to_string())),
        Some(&2)
    );
    assert_eq!(c.refusals.get(&("claim", "write_held".to_string())), Some(&2));
    // A minute short of the end, still held.
    clock.set(219);
    refused_write_held(&s, A, 9, 1);
    // The hold ends: the next granted claim is the probe, and only one.
    clock.set(220);
    let probe = granted_id(&ask_claim(&s, A, 9, "builder"));
    refused_write_held(&s, B, 7, write_hold::PROBE_WAIT_S);
    assert!(offered(&ask_next(&s, B, 2, &["builder"])).is_empty());
    // The probe's step ran, so its lease comment landed: the hold lifts.
    let release = json!({"host_id": A, "assignment_id": probe, "outcome": "verdict"});
    let (reply, _) = s.handle(A, "/v1/release", release.to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(true));
    granted_id(&ask_claim(&s, B, 7, "builder"));
    assert_eq!(offered(&ask_next(&s, B, 1, &["builder"])), [("acme/w".into(), 8)]);
}

/// A probe whose own write is refused re-arms the hold from its refusal; one
/// that lands but loses the claim for another reason still lifts it; and one
/// whose host never answers lapses, so a dead probe host cannot wedge the
/// fleet. A host's re-claim of its own live grant renews it, hold or not.
#[test]
fn a_refused_probe_rearms_a_landed_one_clears_and_a_lost_one_lapses() {
    let clock = Arc::new(ManualClock::default());
    let s = server(identity("node-a"), Arc::clone(&clock));
    clock.set(1_000);
    let a = granted_id(&ask_claim(&s, A, 7, "builder"));
    let b = granted_id(&ask_claim(&s, B, 8, "builder"));
    let _ = s.handle(A, "/v1/refuse", blocked_refusal(A, &a, None).to_string().as_bytes());
    refused_write_held(&s, B, 9, 60);
    // B's live grant renews through the hold: no lease comment is written.
    assert_eq!(ask_claim(&s, B, 8, "builder")["assignment_id"], json!(b));
    refused_write_held(&s, B, 9, 60);
    clock.set(1_060);
    let probe = granted_id(&ask_claim(&s, B, 9, "builder"));
    refused_write_held(&s, A, 9, write_hold::PROBE_WAIT_S);
    // The probe's lease comment is refused too: a new, shorter hold.
    let _ = s.handle(B, "/v1/refuse", blocked_refusal(B, &probe, Some(30)).to_string().as_bytes());
    refused_write_held(&s, A, 9, 30);
    // Next probe: its write landed, but a peer won the claim order.
    clock.set(1_090);
    let probe = granted_id(&ask_claim(&s, A, 9, "builder"));
    let lost = json!({"host_id": A, "assignment_id": probe, "reason": "claim_lost"});
    let _ = s.handle(A, "/v1/refuse", lost.to_string().as_bytes());
    granted_id(&ask_claim(&s, B, 10, "builder"));
    // A probe that never answers lapses after its deadline.
    let c = granted_id(&ask_claim(&s, A, 7, "builder"));
    let _ = s.handle(A, "/v1/refuse", blocked_refusal(A, &c, None).to_string().as_bytes());
    clock.set(1_150);
    let _probe = granted_id(&ask_claim(&s, A, 7, "builder"));
    clock.set(1_150 + write_hold::PROBE_DEADLINE.as_secs() - 1);
    refused_write_held(&s, B, 11, write_hold::PROBE_WAIT_S);
    clock.set(1_150 + write_hold::PROBE_DEADLINE.as_secs());
    granted_id(&ask_claim(&s, B, 11, "builder"));
}

/// The configured default applies when the refusal named no `Retry-After`,
/// and a report is believed whatever became of its row (a captain that
/// restarted mid-incident has no hold to extend, so the report arms one).
#[test]
fn the_hold_takes_the_configured_default_and_believes_a_report_without_a_row() {
    let clock = Arc::new(ManualClock::default());
    let s = Arc::new(
        Server::new(identity("node-a"), clock.clone(), roster(), Policy::default(), "e".into())
            .with_write_hold(Duration::from_secs(300)),
    );
    clock.set(100);
    let (reply, _) =
        s.handle(A, "/v1/refuse", blocked_refusal(A, "a-lost", None).to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(false));
    refused_write_held(&s, B, 7, 300);
}

// ---- a deferred lease comment (#17576) -------------------------------------

/// `body`, as a worker that can start the step without its lease comment
/// sends it.
fn deferring(mut body: Value) -> Value {
    body["defer_lease"] = json!(true);
    body
}

/// Ask `claim` with `body`; the parsed answer and the captain's span facts.
fn ask_claim_body(s: &Server<StaticIdentity>, host: &str, body: &Value) -> (Value, Call) {
    let (reply, call) = s.handle(host, "/v1/claim", body.to_string().as_bytes());
    assert_eq!(reply.status, 200, "{}", reply.body);
    (serde_json::from_str(&reply.body).unwrap(), call)
}

/// The writer identity's permits in hand.
fn budget_level(s: &Server<StaticIdentity>, clock: &Arc<ManualClock>) -> Option<u64> {
    s.write_gate
        .lock()
        .unwrap()
        .level(clock.now(), super::super::write_budget::DEFAULT_WRITER)
}

/// The operator's `defer-write` ruling of 2026-12-22 (#17576): while the
/// hold stands, a merge, a review or a fix that asks to start without its
/// lease comment is granted with `lease_deferred`, spending no permit and
/// never named the probe. A Builder's claim is refused `write_held` whatever
/// it asks (its label flip is idempotent: the comment is its only mutex),
/// and so is any claim from a worker that cannot start without the comment.
/// A deferred grant refused for its own reasons does not touch the hold.
#[test]
fn a_deferred_claim_is_granted_through_the_hold_and_spends_nothing() {
    let clock = Arc::new(ManualClock::default());
    let s = server(identity("node-a"), Arc::clone(&clock));
    clock.set(1_000);
    let _ = s
        .handle(
            A,
            "/v1/refuse",
            blocked_refusal(A, "a-lost", Some(60))
                .to_string()
                .as_bytes(),
        )
        .0;
    let before = budget_level(&s, &clock);

    refused_write_held(&s, A, 7, 60);
    let (held, call) = ask_claim_body(&s, B, &claim_body(B, 7, "judge"));
    assert_eq!(held["reason"], json!("write_held"), "{held}");
    assert_eq!(call.reason.as_deref(), Some("write_held"));

    // One that can: each of the three steps, through the hold.
    let mut review = None;
    for (host, item, step) in [(A, 7, "judge"), (B, 8, "doctor"), (A, 9, "champion_merge")] {
        let (answer, call) = ask_claim_body(&s, host, &deferring(claim_body(host, item, step)));
        let id = granted_id(&answer);
        assert_eq!(answer["lease_deferred"], json!(true), "{answer}");
        assert_eq!((call.result, call.reason.as_deref()), ("granted", Some(LEASE_DEFERRED_REASON)));
        if step == "judge" {
            review = Some(id);
        }
    }
    assert_eq!(budget_level(&s, &clock), before, "a deferred grant spends no permit");

    // A Builder's claim is never deferred, whatever its worker asks.
    let (answer, call) = ask_claim_body(&s, A, &deferring(claim_body(A, 10, "builder")));
    assert_eq!(answer["granted"], json!(false), "{answer}");
    assert_eq!(answer["reason"], json!("write_held"));
    assert_eq!(call.reason.as_deref(), Some("write_held"));

    // A peer won the deferred review's claim order: not the probe's answer.
    let lost = json!({"host_id": A, "assignment_id": review.unwrap(), "reason": "claim_lost"});
    let _ = s.handle(A, "/v1/refuse", lost.to_string().as_bytes()).0;
    refused_write_held(&s, B, 10, 60);

    // The hold's time passed: the next claim is the probe and writes its own
    // comment — a deferring worker's too, so the gate's answer is learned.
    clock.set(1_060);
    let (probe, _) = ask_claim_body(&s, B, &deferring(claim_body(B, 10, "judge")));
    let probe = granted_id(&probe);
    refused_write_held(&s, A, 11, write_hold::PROBE_WAIT_S);
    // A claim that writes nothing does not wait for the probe.
    let (answer, _) = ask_claim_body(&s, A, &deferring(claim_body(A, 11, "doctor")));
    granted_id(&answer);
    assert_eq!(answer["lease_deferred"], json!(true), "{answer}");
    let release = json!({"host_id": B, "assignment_id": probe, "outcome": "verdict"});
    let _ = s.handle(B, "/v1/release", release.to_string().as_bytes()).0;
    granted_id(&ask_claim(&s, A, 12, "builder"));
    let c = s.counters.lock().unwrap().clone();
    assert_eq!(c.refusals.get(&("claim", "write_held".to_string())), Some(&5));
}

/// The budget's queue defers the same claims it would refuse (#17576): with
/// the writer identity out of permits, a review that can start without its
/// comment is granted deferred, and the refill is left for the next write.
#[test]
fn an_empty_budget_defers_the_claims_it_would_queue() {
    let clock = Arc::new(ManualClock::default());
    let s = budgeted_server("node-a", &clock);
    for item in 1..=12u64 {
        granted_id(&ask_claim(&s, A, item, "builder"));
    }
    let (queued, _) = ask_claim_body(&s, A, &claim_body(A, 13, "judge"));
    assert_eq!(queued["reason"], json!("write_queued"), "{queued}");
    let (deferred, call) = ask_claim_body(&s, A, &deferring(claim_body(A, 14, "judge")));
    granted_id(&deferred);
    assert_eq!(deferred["lease_deferred"], json!(true));
    assert_eq!(call.reason.as_deref(), Some(LEASE_DEFERRED_REASON));
    assert_eq!(budget_level(&s, &clock), Some(0), "nothing was spent");
    // The gate open again: granted as any claim, comment and all.
    clock.set(175);
    let answer = ask_claim(&s, A, 13, "judge");
    granted_id(&answer);
    assert!(answer.get("lease_deferred").is_none(), "{answer}");
}

/// While the gate stands, `next` answers a worker that can start a step
/// without its lease comment with only the steps that can, each deferred and
/// spending nothing; a worker that cannot is answered empty, as before, and
/// so is a step that must hold its comment before it starts.
#[test]
fn next_offers_only_deferrable_steps_while_the_gate_stands() {
    let clock = Arc::new(ManualClock::default());
    let s = server(identity("node-a"), Arc::clone(&clock));
    clock.set(1_000);
    let mut judge = next_snapshot("acme/j", &[5]);
    judge.rows[0].is_pull_request = true;
    judge.rows[0].labels = vec!["loom:review-requested".into()];
    s.queue()
        .refresh_repos([&next_snapshot("acme/w", &[7, 8]), &judge]);
    let _ = s
        .handle(
            A,
            "/v1/refuse",
            blocked_refusal(A, "a-lost", Some(60))
                .to_string()
                .as_bytes(),
        )
        .0;
    let roles = ["judge", "builder", "doctor"];

    let (reply, call) = s.handle(B, "/v1/next", next_body(B, 2, &roles).to_string().as_bytes());
    let next: Value = serde_json::from_str(&reply.body).unwrap();
    assert!(offered(&next).is_empty(), "{next}");
    assert_eq!(call.reason.as_deref(), Some("write_held"));

    let mut body = next_body(A, 4, &roles);
    body["defer_lease"] = json!(true);
    let (reply, call) = s.handle(A, "/v1/next", body.to_string().as_bytes());
    let next: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(offered(&next), [("acme/j".into(), 5)], "{next}");
    assert_eq!(next["assignments"][0]["step"], json!("judge"));
    assert_eq!(next["assignments"][0]["lease_deferred"], json!(true));
    assert_eq!((call.result, call.reason.as_deref()), ("granted", Some(LEASE_DEFERRED_REASON)));
    // The offered review has its row; the Builder items are not offered.
    let (reply, call) = s.handle(A, "/v1/next", body.to_string().as_bytes());
    let again: Value = serde_json::from_str(&reply.body).unwrap();
    assert!(offered(&again).is_empty(), "{again}");
    assert_eq!((call.result, call.reason.as_deref()), ("ok", Some("empty")));

    // The hold's time passed: nothing was spent, so the next claim is the
    // one probe, offered to an ordinary request as before.
    clock.set(1_060);
    let next = ask_next(&s, B, 4, &roles);
    assert_eq!(offered(&next), [("acme/w".into(), 7)], "{next}");
    assert!(next["assignments"][0].get("lease_deferred").is_none(), "{next}");
}

// ---- the content-creation budget (#17578) -------------------------------

/// A server past its grace window whose writer identity may spend 48 writes
/// an hour, 12 at a time (a proposal leaves the lower 6).
fn budgeted_server(node_name: &str, clock: &Arc<ManualClock>) -> Arc<Server<StaticIdentity>> {
    let s = Arc::new(
        Server::new(identity(node_name), clock.clone(), roster(), Policy::default(), "e".into())
            .with_write_budget(super::super::write_budget::Rate::new(48)),
    );
    clock.set(100);
    s
}

fn permit_body(host: &str, writer: &str, class: &str) -> Value {
    json!({"host_id": host, "writer": writer, "class": class})
}

/// Ask `/v1/write-permit`; the parsed answer and the captain's span facts.
fn ask_permit(s: &Server<StaticIdentity>, host: &str, writer: &str, class: &str) -> (Value, Call) {
    let (reply, call) = s.handle(
        host,
        "/v1/write-permit",
        permit_body(host, writer, class).to_string().as_bytes(),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(call.endpoint, "/v1/write-permit");
    (serde_json::from_str(&reply.body).unwrap(), call)
}

/// A claim spends one of its writer identity's permits on its lease comment:
/// the burst granted, the next claim is refused `write_queued` with the wait
/// for a permit, and `next` stops offering the same way. The refusal is a
/// free pass (counted, no forge call) and the refill serves the next claim.
#[test]
fn claims_spend_the_budget_and_queue_when_it_is_out() {
    let clock = Arc::new(ManualClock::default());
    let s = budgeted_server("node-a", &clock);
    s.queue()
        .refresh_repos([&next_snapshot("acme/w", &(1..=40).collect::<Vec<_>>())]);
    for item in 1..=12u64 {
        granted_id(&ask_claim(&s, if item % 2 == 0 { A } else { B }, item, "builder"));
    }
    let (reply, call) =
        s.handle(A, "/v1/claim", claim_body(A, 13, "builder").to_string().as_bytes());
    let refused: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(refused["granted"], json!(false), "{refused}");
    assert_eq!(refused["reason"], json!("write_queued"));
    assert_eq!(refused["retry_after_s"], json!(75), "one write's refill at 48 an hour");
    assert_eq!(
        (call.result, call.reason.as_deref(), call.retry_after_s),
        ("refused", Some("write_queued"), Some(75))
    );
    // `next` offers nothing while the identity is out, and says why.
    let (reply, call) =
        s.handle(B, "/v1/next", next_body(B, 4, &["builder"]).to_string().as_bytes());
    let next: Value = serde_json::from_str(&reply.body).unwrap();
    assert!(offered(&next).is_empty(), "{next}");
    assert_eq!(
        (call.result, call.reason.as_deref(), call.retry_after_s),
        ("ok", Some("write_queued"), Some(75))
    );
    let c = s.counters.lock().unwrap().clone();
    assert_eq!(c.refusals.get(&("claim", "write_queued".to_string())), Some(&1));
    // The hold stands open: it is the budget that refused, not GitHub.
    assert_eq!(
        s.write_gate
            .lock()
            .unwrap()
            .level(clock.now(), "fleet-writer"),
        Some(0)
    );
    // One permit refilled: granted, and `next` offers that one and stops.
    clock.set(175);
    granted_id(&ask_claim(&s, A, 13, "builder"));
    clock.set(250);
    let (reply, call) =
        s.handle(B, "/v1/next", next_body(B, 4, &["builder"]).to_string().as_bytes());
    let next: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(offered(&next).len(), 1, "{next}");
    assert_eq!(call.result, "granted");
    clock.set(250 + 150);
    let (reply, call) =
        s.handle(B, "/v1/next", next_body(B, 4, &["builder"]).to_string().as_bytes());
    let next: Value = serde_json::from_str(&reply.body).unwrap();
    // Two permits in hand: two offers, then the budget stops the round.
    assert_eq!(offered(&next).len(), 2, "{next}");
    assert_eq!((call.result, call.reason.as_deref()), ("granted", Some("write_queued")));
}

/// `/v1/write-permit` is one gate with the claim's lease comment: the hold
/// comes first and answers `write_held`, then the budget answers
/// `write_queued`, and a grant past the hold's time is the one probe,
/// answered by `/v1/release` with its `permit_id`.
#[tokio::test]
async fn a_permit_passes_the_hold_then_the_budget_and_may_be_the_probe() {
    use super::super::write_budget::DEFAULT_WRITER;
    let clock = Arc::new(ManualClock::default());
    let s = budgeted_server("node-a", &clock);
    // The claims of the fleet spent the identity's burst: a direct verdict
    // queues behind them, with the wait.
    for item in 1..=12u64 {
        granted_id(&ask_claim(&s, A, item, "builder"));
    }
    let (queued, call) = ask_permit(&s, B, DEFAULT_WRITER, "verdict");
    assert_eq!(
        queued,
        json!({"server_epoch": "e", "granted": false, "reason": "write_queued",
                              "retry_after_s": 75})
    );
    assert_eq!((call.result, call.retry_after_s), ("refused", Some(75)));
    // Naming the App another way opens no fresh bucket.
    let (queued, _) = ask_permit(&s, B, "app-2", "verdict");
    assert_eq!(queued["reason"], json!("write_queued"), "{queued}");
    // A claim's grant is refused: GitHub blocked its lease comment, so the
    // hold stands, and the gate answers `write_held` before any budget.
    let a = granted_id(&ask_claim(&s, A, 1, "builder"));
    let _ = s.handle(A, "/v1/refuse", blocked_refusal(A, &a, Some(60)).to_string().as_bytes());
    let (held, call) = ask_permit(&s, B, "app-2", "verdict");
    assert_eq!(held["reason"], json!("write_held"));
    assert_eq!(held["retry_after_s"], json!(60));
    assert_eq!((call.result, call.reason.as_deref()), ("refused", Some("write_held")));
    let c = s.counters.lock().unwrap().clone();
    assert_eq!(c.refusals.get(&("permit", "write_queued".to_string())), Some(&2));
    assert_eq!(c.refusals.get(&("permit", "write_held".to_string())), Some(&1));
    // The hold's time passed and a permit refilled: the next write, a direct
    // one, is the probe.
    clock.set(175);
    let (probe, call) = ask_permit(&s, B, "app-2", "verdict");
    assert_eq!(probe["granted"], json!(true));
    let permit_id = probe["permit_id"].as_str().unwrap().to_string();
    assert!(permit_id.starts_with("write-"), "{probe}");
    assert_eq!(call.assignment_id.as_deref(), Some(permit_id.as_str()));
    refused_write_held(&s, A, 13, write_hold::PROBE_WAIT_S);
    let (held, _) = ask_permit(&s, A, "app-2", "verdict");
    assert_eq!(held["reason"], json!("write_held"));
    // The probe's write landed: its caller says so by the permit id, and
    // the hold lifts for everyone.
    let release = json!({"host_id": B, "assignment_id": permit_id, "outcome": "success"});
    let (reply, _) = s.handle(B, "/v1/release", release.to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(false));
    // One permit refilled for the fleet's writer: the claim goes through.
    clock.set(250);
    granted_id(&ask_claim(&s, A, 13, "builder"));
    clock.set(325);
    // Identity is the roster's (loopback is node-a), and the writer is a
    // bounded token.
    let addr = listen(Arc::clone(&s)).await;
    let (status, body) = post(addr, "/v1/write-permit", &permit_body(A, "app-2", "verdict")).await;
    assert_eq!((status, &body["granted"]), (200, &json!(true)), "{body}");
    let (status, body) = post(addr, "/v1/write-permit", &permit_body(B, "app-2", "verdict")).await;
    assert_eq!(status, 403, "host_id is not the caller's: {body}");
    let (status, _) = post(addr, "/v1/write-permit", &permit_body(A, "", "verdict")).await;
    assert_eq!(status, 400);
    let (status, _) = post(addr, "/v1/write-permit", &permit_body(A, "app 2", "verdict")).await;
    assert_eq!(status, 400);
    let (status, _) = post(addr, "/v1/write-permit", &permit_body(A, "app-2", "letter")).await;
    assert_eq!(status, 400);
}

/// The last permit pays for one offer, even with more repos to offer from in
/// the same round.
#[test]
fn next_offers_no_row_the_budget_did_not_pay_for() {
    let clock = Arc::new(ManualClock::default());
    let s = budgeted_server("node-a", &clock);
    for _ in 0..11 {
        ask_permit(&s, A, "app-1", "verdict");
    }
    let (w, x) = (next_snapshot("acme/w", &[1]), next_snapshot("acme/x", &[10]));
    s.queue().refresh_repos([&w, &x]);
    let (reply, call) =
        s.handle(B, "/v1/next", next_body(B, 2, &["builder"]).to_string().as_bytes());
    let next: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(offered(&next), [("acme/w".into(), 1)]);
    assert_eq!(call.reason.as_deref(), Some("write_queued"));
    // The unpaid item has no row: it is offered once a permit refills.
    clock.set(175);
    assert_eq!(offered(&ask_next(&s, A, 2, &["builder"])), [("acme/x".into(), 10)]);
}

/// An ordinary (non-probe) grant GitHub blocked arms the fleet-wide hold for
/// every host.
#[test]
fn a_blocked_ordinary_permit_arms_the_hold() {
    let clock = Arc::new(ManualClock::default());
    let s = budgeted_server("node-a", &clock);
    let (granted, _) = ask_permit(&s, A, "app-1", "verdict");
    let id = granted["permit_id"].as_str().unwrap();
    let _ = s.handle(A, "/v1/refuse", blocked_refusal(A, id, Some(60)).to_string().as_bytes());
    let (held, _) = ask_permit(&s, B, "fleet-writer", "verdict");
    assert_eq!(held["reason"], json!("write_held"), "{held}");
}

/// Under contention a proposal queues while a verdict on the same identity
/// is granted: the proposal may spend only the upper half of the burst.
#[test]
fn a_proposal_permits_waits_while_a_verdict_is_granted() {
    let clock = Arc::new(ManualClock::default());
    let s = budgeted_server("node-a", &clock);
    for _ in 0..6 {
        let (granted, _) = ask_permit(&s, A, "app-1", "verdict");
        assert_eq!(granted["granted"], json!(true));
    }
    let (proposal, call) = ask_permit(&s, A, "app-1", "proposal");
    assert_eq!(proposal["reason"], json!("write_queued"), "{proposal}");
    assert_eq!(call.retry_after_s, Some(75));
    let (verdict, _) = ask_permit(&s, A, "app-1", "verdict");
    assert_eq!(verdict["granted"], json!(true), "{verdict}");
}

/// A reload of the fleet store applies its pacing from now: the captain's
/// buckets refill at it, keeping what they hold.
#[test]
fn a_roster_reload_sets_the_budget_rate() {
    let clock = Arc::new(ManualClock::default());
    let s = budgeted_server("node-a", &clock);
    let host = |node: &str, fleet_mode: bool| RosterHost {
        tailnet_node: Some(node.to_string()),
        fleet_mode,
    };
    let slower = Roster::with_write_budget(
        BTreeMap::from([
            (A.to_string(), host("node-a", true)),
            (B.to_string(), host("node-b", true)),
        ]),
        super::super::write_budget::Rate::new(24),
    );
    s.set_roster(slower);
    let mut gate = s.write_gate.lock().unwrap();
    assert_eq!(
        gate.level(clock.now(), "fleet-writer"),
        Some(12),
        "a bucket of 12 at 24 an hour"
    );
    gate.set_pacing(clock.now(), super::super::write_budget::Rate::new(400));
    assert_eq!(gate.level(clock.now(), "fleet-writer"), Some(12));
    drop(gate);
    for item in 1..=12u64 {
        granted_id(&ask_claim(&s, A, item, "builder"));
    }
    let (reply, _) = s.handle(A, "/v1/claim", claim_body(A, 13, "builder").to_string().as_bytes());
    let refused: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(
        (refused["reason"].clone(), refused["retry_after_s"].clone()),
        (json!("write_queued"), json!(9))
    );
}

/// A two-host roster at `budget`, for a reload.
fn reloaded(budget: impl Into<super::super::write_budget::Pacing>) -> Roster {
    let host = |node: &str| RosterHost {
        tailnet_node: Some(node.to_string()),
        fleet_mode: true,
    };
    Roster::with_write_budget(
        BTreeMap::from([
            (A.to_string(), host("node-a")),
            (B.to_string(), host("node-b")),
        ]),
        budget,
    )
}

/// Ask `claim` as `host`; `(granted, reason, retry_after_s)`.
fn claim_answer(s: &Server<StaticIdentity>, host: &str, item: u64) -> (bool, Value, Value) {
    let (reply, _) =
        s.handle(host, "/v1/claim", claim_body(host, item, "builder").to_string().as_bytes());
    let answer: Value = serde_json::from_str(&reply.body).unwrap();
    (
        answer["granted"] == json!(true),
        answer["reason"].clone(),
        answer["retry_after_s"].clone(),
    )
}

/// #17602, criterion 3: a roster reload carries the store's pacing to every
/// host. A rate past the old 400 cap is honoured; the bucket stays the one
/// fleet bucket, so one host's spending is the other's; `off` grants without
/// a budget; a finite rate again resumes full, and keeps verdict priority.
#[test]
fn a_reload_applies_a_higher_rate_then_off_then_a_finite_rate_across_hosts() {
    use super::super::write_budget::{Pacing, Rate};
    let clock = Arc::new(ManualClock::default());
    let s = budgeted_server("node-a", &clock);
    // 1,200 an hour: past the old cap. The burst is 60, one bucket for both
    // hosts, and the 61st claim from either is queued for the 3 s a permit
    // takes at that rate.
    s.set_roster(reloaded(Rate::new(1_200)));
    assert_eq!(s.write_gate.lock().unwrap().pacing(), Rate::new(1_200).into());
    for item in 1..=60u64 {
        assert!(claim_answer(&s, if item % 2 == 0 { A } else { B }, item).0, "{item}");
    }
    assert_eq!(
        claim_answer(&s, A, 61),
        (false, json!("write_queued"), json!(3)),
        "one bucket: B's thirty claims were A's too"
    );
    assert_eq!(claim_answer(&s, B, 62), (false, json!("write_queued"), json!(3)));
    // Off: nothing is budget-queued, from either host, and the captain still
    // names every grant.
    s.set_roster(reloaded(Pacing::Off));
    assert_eq!(
        s.write_gate
            .lock()
            .unwrap()
            .level(clock.now(), "fleet-writer"),
        None
    );
    for item in 61..=200u64 {
        let (granted, reason, _) = claim_answer(&s, if item % 2 == 0 { A } else { B }, item);
        assert_eq!((granted, reason), (true, Value::Null), "{item}");
    }
    let (permit, _) = ask_permit(&s, A, "app-1", "proposal");
    assert_eq!(permit["granted"], json!(true), "{permit}");
    assert!(permit["permit_id"].as_str().unwrap().starts_with("write-"), "{permit}");
    // Finite again: the bucket resumes full at the new rate, one bucket for
    // both hosts, and a proposal waits at the floor while a verdict is
    // granted.
    s.set_roster(reloaded(Rate::new(48)));
    assert_eq!(
        s.write_gate
            .lock()
            .unwrap()
            .level(clock.now(), "fleet-writer"),
        Some(12)
    );
    for item in 201..=206u64 {
        assert!(claim_answer(&s, if item % 2 == 0 { A } else { B }, item).0, "{item}");
    }
    let (proposal, call) = ask_permit(&s, A, "app-1", "proposal");
    assert_eq!(proposal["reason"], json!("write_queued"), "{proposal}");
    assert_eq!(call.retry_after_s, Some(75));
    let (verdict, _) = ask_permit(&s, B, "app-1", "verdict");
    assert_eq!(verdict["granted"], json!(true), "{verdict}");
    for _ in 0..5 {
        let (verdict, _) = ask_permit(&s, A, "app-1", "verdict");
        assert_eq!(verdict["granted"], json!(true), "{verdict}");
    }
    assert_eq!(claim_answer(&s, B, 207), (false, json!("write_queued"), json!(75)));
    let c = s.counters.lock().unwrap().clone();
    assert_eq!(c.refusals.get(&("claim", "write_queued".to_string())), Some(&3));
    assert_eq!(c.refusals.get(&("permit", "write_queued".to_string())), Some(&1));
}

/// #17602, criterion 4: with pacing off, claims, offers and direct permits
/// are never budget-queued, and the captain still names every grant so a
/// refusal can be reported. One host's content-creation block holds the
/// other's claims, offers and direct writes, through a pacing reload, until
/// the hold's time passes and one write goes as the probe; the probe's
/// landing lifts the hold, and a blocked probe re-arms it.
#[test]
fn with_pacing_off_the_hold_still_holds_claims_offers_and_permits() {
    use super::super::write_budget::{Pacing, Rate, DEFAULT_WRITER};
    let clock = Arc::new(ManualClock::default());
    let s = Arc::new(
        Server::new(identity("node-a"), clock.clone(), roster(), Policy::default(), "e".into())
            .with_write_budget(Pacing::Off),
    );
    clock.set(100);
    let numbers: Vec<u32> = (1..=400).collect();
    s.queue()
        .refresh_repos([&next_snapshot("acme/w", &numbers)]);
    // Far past any burst: every claim granted, from both hosts, each with
    // its assignment id.
    for item in 1..=200u64 {
        let id = granted_id(&ask_claim(&s, if item % 2 == 0 { A } else { B }, item, "builder"));
        assert!(!id.is_empty(), "{item}");
    }
    assert_eq!(offered(&ask_next(&s, A, 4, &["builder"])).len(), 4);
    assert_eq!(offered(&ask_next(&s, B, 4, &["builder"])).len(), 4);
    for _ in 0..50 {
        for host in [A, B] {
            for class in ["verdict", "proposal"] {
                let (permit, _) = ask_permit(&s, host, DEFAULT_WRITER, class);
                assert_eq!(permit["granted"], json!(true), "{permit}");
                assert!(permit["permit_id"].as_str().unwrap().starts_with("write-"), "{permit}");
            }
        }
    }
    assert_eq!(
        s.write_gate
            .lock()
            .unwrap()
            .level(clock.now(), DEFAULT_WRITER),
        None,
        "nothing was counted"
    );
    assert!(
        s.counters
            .lock()
            .unwrap()
            .refusals
            .keys()
            .all(|(_, reason)| reason != "write_queued"),
        "nothing was budget-queued"
    );
    // One host's granted claim is blocked: the other host's claim, offers
    // and direct writes all wait for the hold.
    let blocked = granted_id(&ask_claim(&s, A, 201, "builder"));
    let (reply, _) = s.handle(
        A,
        "/v1/refuse",
        blocked_refusal(A, &blocked, Some(60))
            .to_string()
            .as_bytes(),
    );
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(true));
    refused_write_held(&s, B, 250, 60);
    let (reply, call) =
        s.handle(B, "/v1/next", next_body(B, 4, &["builder"]).to_string().as_bytes());
    assert!(offered(&serde_json::from_str(&reply.body).unwrap()).is_empty());
    assert_eq!(
        (call.result, call.reason.as_deref(), call.retry_after_s),
        ("ok", Some("write_held"), Some(60))
    );
    let (held, call) = ask_permit(&s, B, DEFAULT_WRITER, "verdict");
    assert_eq!(
        (held["granted"].clone(), held["reason"].clone(), held["permit_id"].clone()),
        (json!(false), json!("write_held"), Value::Null),
        "{held}"
    );
    assert_eq!((call.result, call.retry_after_s), ("refused", Some(60)));
    // The hold survives a pacing reload, to finite and back to off.
    clock.set(101);
    s.set_roster(reloaded(Rate::new(1_200)));
    refused_write_held(&s, B, 250, 59);
    s.set_roster(reloaded(Pacing::Off));
    refused_write_held(&s, B, 250, 59);
    // Its time passed: one claim is the probe, and the rest wait for it.
    clock.set(160);
    let probe = granted_id(&ask_claim(&s, A, 260, "builder"));
    refused_write_held(&s, B, 261, write_hold::PROBE_WAIT_S);
    let (held, _) = ask_permit(&s, B, DEFAULT_WRITER, "verdict");
    assert_eq!(held["reason"], json!("write_held"), "{held}");
    // The probe's lease comment landed: the hold lifts for everyone, and
    // with pacing off nothing queues behind the 200 claims already live.
    let release = json!({"host_id": A, "assignment_id": probe, "outcome": "verdict"});
    let (reply, _) = s.handle(A, "/v1/release", release.to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(true));
    granted_id(&ask_claim(&s, B, 261, "builder"));
    let (permit, _) = ask_permit(&s, B, DEFAULT_WRITER, "verdict");
    assert_eq!(permit["granted"], json!(true), "{permit}");
    // Blocked again, and this time a direct write is the probe: its refusal
    // re-arms the hold from its own `Retry-After`.
    let again = granted_id(&ask_claim(&s, A, 262, "builder"));
    let _ = s.handle(A, "/v1/refuse", blocked_refusal(A, &again, Some(60)).to_string().as_bytes());
    refused_write_held(&s, B, 263, 60);
    clock.set(220);
    let (probe, _) = ask_permit(&s, B, DEFAULT_WRITER, "verdict");
    assert_eq!(probe["granted"], json!(true), "{probe}");
    let probe_id = probe["permit_id"].as_str().unwrap().to_string();
    refused_write_held(&s, A, 263, write_hold::PROBE_WAIT_S);
    let (reply, _) = s.handle(
        B,
        "/v1/refuse",
        blocked_refusal(B, &probe_id, Some(30))
            .to_string()
            .as_bytes(),
    );
    assert_eq!(
        serde_json::from_str::<Value>(&reply.body).unwrap()["known"],
        json!(false),
        "a permit is no table row"
    );
    refused_write_held(&s, A, 263, 30);
    // The re-armed hold's time passed: the next claim is the new probe.
    clock.set(250);
    granted_id(&ask_claim(&s, A, 263, "builder"));
    let c = s.counters.lock().unwrap().clone();
    assert_eq!(c.refusals.get(&("claim", "write_held".to_string())), Some(&7));
    assert_eq!(c.refusals.get(&("permit", "write_held".to_string())), Some(&2));
}

/// Identity is the same `whois` as for claims, and the holder id is bounded.
#[tokio::test]
async fn filing_calls_need_a_roster_host_and_a_bounded_holder() {
    let clock = Arc::new(ManualClock::default());
    let addr = listen(server(StaticIdentity::default(), Arc::clone(&clock))).await;
    let (status, body) = post(addr, "/v1/filing-lock", &filing_body(A, "a-1")).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["server_epoch"], "epoch-test");

    let addr = listen(open_server("node-a")).await;
    let (status, body) = post(addr, "/v1/filing-lock", &filing_body(B, "b-1")).await;
    assert_eq!(status, 403, "host_id is not the caller's: {body}");
    let (status, _) = post(addr, "/v1/filing-lock", &filing_body(A, "")).await;
    assert_eq!(status, 400);
    let long = "x".repeat(129);
    let (status, _) = post(addr, "/v1/filing-unlock", &json!({"host_id": A, "holder": long})).await;
    assert_eq!(status, 400);
    let (status, body) = post(addr, "/v1/filing-lock", &filing_body(A, "a-1")).await;
    assert_eq!((status, &body["granted"]), (200, &json!(true)));
}

/// #14047, end to end: the Builder step's no-progress hold survives a TTL
/// expiry (`cause: expired`) and ends on an operator's clear (`cause:
/// cleared`).
#[tokio::test]
async fn an_operator_clear_lifts_the_no_progress_hold_but_a_ttl_expiry_does_not() {
    let clock = Arc::new(ManualClock::default());
    let s = server(identity("node-a"), Arc::clone(&clock));
    claim_release(&s, &clock, 100, A, "fast_fail");
    claim_release(&s, &clock, 2_000, B, "fast_fail");
    claim_release(&s, &clock, 9_300, A, "fast_fail");
    // Past the park order's hold, inside the 6 h no-progress hold.
    clock.set(9_300 + 3_600 + 600);
    let builder = claim_body(B, 11, "builder").to_string();
    let reason = |s: &Server<StaticIdentity>| {
        let (reply, _) = s.handle(B, "/v1/claim", builder.as_bytes());
        serde_json::from_str::<Value>(&reply.body).unwrap()
    };
    assert_eq!(reason(&s)["reason"], json!("cooldown"), "refused before any park-ended call");

    let expired = json!({"host_id": B, "repo": "acme/w", "item": 11, "cause": "expired"});
    let (reply, _) = s.handle(B, "/v1/park_ended", expired.to_string().as_bytes());
    assert_eq!(reply.status, 200);
    assert_eq!(reason(&s)["reason"], json!("cooldown"), "a TTL expiry leaves the hold");

    let cleared = json!({"host_id": B, "repo": "acme/w", "item": 11, "cause": "cleared"});
    let (reply, _) = s.handle(B, "/v1/park_ended", cleared.to_string().as_bytes());
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(true));
    assert_eq!(reason(&s)["granted"], json!(true), "granted right after the clear");

    // A clear on an item with nothing to forget: acknowledged, `known` false.
    let (reply, _) = s.handle(B, "/v1/park_ended", cleared.to_string().as_bytes());
    assert_eq!(reply.status, 200);
    assert_eq!(serde_json::from_str::<Value>(&reply.body).unwrap()["known"], json!(false));
}

// -----------------------------------------------------------------
// #13942: the heartbeat answer publishes the captain's token probe.
// -----------------------------------------------------------------

/// A server with a token-probe pool dir holding one ranking row, written at
/// a pinned mtime — the probe instant a cycle is identified by.
fn probing_server(
    node_name: &str,
    ranking: &str,
) -> (Arc<Server<StaticIdentity>>, tempfile::TempDir) {
    let pool = tempfile::tempdir().unwrap();
    write_ranking_at(pool.path(), ranking, UNIX_EPOCH);
    let clock = Arc::new(ManualClock::default());
    let s = Arc::new(
        Server::new(
            identity(node_name),
            clock.clone(),
            roster(),
            Policy::default(),
            "epoch-test".into(),
        )
        .with_token_probe(pool.path().to_path_buf()),
    );
    clock.set(91);
    (s, pool)
}

#[test]
fn the_heartbeat_answer_carries_the_captains_snapshot() {
    let (s, _pool) = probing_server(
        "node-a",
        "agent-1|available|0.42\nagent-2|exhausted||2026-11-20T03:00:00Z\n",
    );
    let (reply, _) = s.handle(A, "/v1/heartbeat", hb_body(A, json!([]), 1).to_string().as_bytes());
    let body: Value = serde_json::from_str(&reply.body).unwrap();
    let probe = &body["token_probe"];
    assert!(probe.is_object(), "the snapshot rides the answer: {body}");
    assert_eq!(probe["accounts"].as_array().unwrap().len(), 2);
    assert_eq!(probe["accounts"][0]["name"], "agent-1");
    assert_eq!(probe["accounts"][0]["util_5h"], 0.42);
    assert_eq!(probe["accounts"][1]["limit_reset"], "2026-11-20T03:00:00Z");
    // The probe instant is recorded, not sampled: the worker's freshness
    // comparison needs the captain's probe time, not this answer's.
    assert!(probe["probed_at"].is_string());
}

/// A server built without a pool dir omits the field entirely — the exact
/// body an old captain sent.
#[test]
fn a_server_without_a_pool_dir_omits_the_field() {
    let s = open_server("node-a");
    let (reply, _) = s.handle(A, "/v1/heartbeat", hb_body(A, json!([]), 1).to_string().as_bytes());
    let body: Value = serde_json::from_str(&reply.body).unwrap();
    assert!(body.get("token_probe").is_none(), "absent, not null: {body}");
}

/// The captain-side per-account record is one per distinct probe cycle, not
/// one per heartbeat: a second heartbeat over the same `.ranking` emits
/// nothing, a rewritten `.ranking` emits the new cycle. Both writes pin their
/// `.ranking` mtime — the cycle's identity — since a rewrite landing inside
/// the filesystem clock's granularity is the same cycle (#16023).
#[test]
fn the_per_account_cycle_record_fires_once_per_cycle() {
    let (s, pool) = probing_server("node-a", "agent-1|available|0.42\n");
    let beat = hb_body(A, json!([]), 1).to_string();
    let (_, first) = crate::observability::ops::capture::capture(|| {
        let _ = s.handle(A, "/v1/heartbeat", beat.as_bytes());
    });
    let cycle = |captured: &crate::observability::ops::capture::Captured| {
        captured
            .metrics
            .iter()
            .filter(|p| p.name == crate::telemetry::ops::MetricName::TokensFleetProbeAccounts)
            .count()
    };
    assert_eq!(cycle(&first), 1, "one point per account of the new cycle");

    let (_, again) = crate::observability::ops::capture::capture(|| {
        let _ = s.handle(A, "/v1/heartbeat", beat.as_bytes());
    });
    assert_eq!(cycle(&again), 0, "the same cycle is not re-emitted");

    write_ranking_at(
        pool.path(),
        "agent-1|available|0.10\nagent-2|error\n",
        UNIX_EPOCH + Duration::from_secs(2),
    );
    let (_, next) = crate::observability::ops::capture::capture(|| {
        let _ = s.handle(A, "/v1/heartbeat", beat.as_bytes());
    });
    assert_eq!(cycle(&next), 2, "a new probe cycle records every account");
}

// -----------------------------------------------------------------
// #15091: the heartbeat relays the fleet's Codex account holds.
// -----------------------------------------------------------------

/// A deadline `secs` past the wall now — hold deadlines live in wall-clock
/// epoch seconds, not the server's uptime clock.
fn ahead(secs: i64) -> u64 {
    u64::try_from(chrono::Utc::now().timestamp() + secs).unwrap()
}

/// A deadline `secs` past `base`, a wall instant a test samples **once**: a
/// test that re-reads the clock for its expected value races the second
/// boundary (flaked at invocation 239 of a loop).
fn at(base: u64, secs: i64) -> u64 {
    u64::try_from(i64::try_from(base).unwrap() + secs).unwrap()
}

fn hb_with_holds(host: &str, holds: Value) -> Value {
    let mut body = hb_body(host, json!([]), 1);
    body["codex_holds"] = holds;
    body
}

fn beat(s: &Arc<Server<StaticIdentity>>, host: &str, body: &Value) -> Value {
    let (reply, _) = s.handle(host, "/v1/heartbeat", body.to_string().as_bytes());
    assert_eq!(reply.status, 200, "{}", reply.body);
    serde_json::from_str(&reply.body).unwrap()
}

/// A worker's reported holds reach the next worker's answer within one
/// heartbeat (#15091 AC1) — the captain relays without any wiring of its own.
#[test]
fn worker_reported_codex_holds_ride_the_next_answer() {
    let base = ahead(0); // sampled once: every deadline derives from it
    let s = open_server("node-a");
    let answer = beat(
        &s,
        A,
        &hb_with_holds(
            A,
            json!([{"name": "agent-7", "reason": "plan_exhausted", "cooldown_until": at(base, 3600)}]),
        ),
    );
    let holds = answer["codex_holds"]
        .as_array()
        .expect("the report rides at once");
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0]["name"], "agent-7");
    let answer = beat(&s, B, &hb_body(B, json!([]), 1));
    let holds = answer["codex_holds"].as_array().expect("the holds ride");
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0]["name"], "agent-7");
    assert_eq!(holds[0]["reason"], "plan_exhausted");
    assert_eq!(holds[0]["cooldown_until"], json!(at(base, 3600)));
}

/// The aggregate keeps the later deadline: an earlier report never shortens
/// what a later one established (#15091 AC2, upward side).
#[test]
fn an_earlier_report_never_shortens_the_aggregate() {
    let base = ahead(0); // sampled once: every deadline derives from it
    let s = open_server("node-a");
    beat(
        &s,
        A,
        &hb_with_holds(
            A,
            json!([{"name": "agent-7", "reason": "plan_exhausted", "cooldown_until": at(base, 7200)}]),
        ),
    );
    beat(
        &s,
        A,
        &hb_with_holds(
            A,
            json!([{"name": "agent-7", "reason": "transient_failure", "cooldown_until": at(base, 60)}]),
        ),
    );
    let answer = beat(&s, B, &hb_body(B, json!([]), 1));
    let holds = answer["codex_holds"].as_array().unwrap();
    assert_eq!(holds[0]["cooldown_until"], json!(at(base, 7200)));
    assert_eq!(holds[0]["reason"], "plan_exhausted", "the later record wins wholesale");

    // A later report still extends.
    beat(
        &s,
        A,
        &hb_with_holds(
            A,
            json!([{"name": "agent-7", "reason": "plan_exhausted", "cooldown_until": at(base, 9000)}]),
        ),
    );
    let answer = beat(&s, B, &hb_body(B, json!([]), 1));
    assert_eq!(answer["codex_holds"][0]["cooldown_until"], json!(at(base, 9000)));
}

/// Expired and invalid holds do not ride, and a quiet fleet's answer omits
/// the field — the exact body an old captain sent (#15091 AC2/AC3).
#[test]
fn expired_and_invalid_holds_do_not_ride() {
    let base = ahead(0); // sampled once: every deadline derives from it
    let s = open_server("node-a");
    let answer = beat(
        &s,
        A,
        &hb_with_holds(
            A,
            json!([
                {"name": "gone", "reason": "plan_exhausted", "cooldown_until": at(base, -10)},
                {"name": "far", "reason": "plan_exhausted",
                 "cooldown_until": at(base, 35 * 24 * 3600 + 60)},
                {"name": "odd", "reason": "quota_nuked", "cooldown_until": at(base, 60)},
                {"name": "", "reason": "plan_exhausted", "cooldown_until": at(base, 60)}
            ]),
        ),
    );
    assert!(answer.get("codex_holds").is_none(), "nothing carriable was known: {answer}");
    let answer = beat(&s, B, &hb_body(B, json!([]), 1));
    assert!(answer.get("codex_holds").is_none(), "and nothing is republished");
}

/// Reports sharing a deadline keep the freshest `learned_at` in the aggregate
/// whichever arrives first, so a downstream reading between the two learn
/// times cannot release the hold (#15091 review).
#[test]
fn equal_deadline_reports_keep_the_freshest_learned_at() {
    let base = ahead(0);
    let until = at(base, 3600);
    for order in [[100_u64, 300], [300, 100]] {
        let s = open_server("node-a");
        for learned in order {
            beat(
                &s,
                A,
                &hb_with_holds(
                    A,
                    json!([{"name": "agent-7", "reason": "plan_exhausted",
                            "cooldown_until": until, "learned_at": learned}]),
                ),
            );
        }
        let answer = beat(&s, B, &hb_body(B, json!([]), 1));
        assert_eq!(answer["codex_holds"][0]["cooldown_until"], json!(until));
        assert_eq!(answer["codex_holds"][0]["learned_at"], json!(300));
    }
}

/// The captain's own locally learned holds publish beside the aggregate
/// (#15091): `with_codex_health` names the workspace whose health file the
/// captain reads fresh on every heartbeat, like `with_token_probe`.
#[test]
#[serial_test::serial]
fn the_captains_own_holds_publish_beside_the_aggregate() {
    let base = ahead(0); // sampled once: every deadline derives from it
    let workspace = tempfile::tempdir().unwrap();
    let _registry = super::super::test_server::RegistryEnv::empty(workspace.path());
    crate::tokens_pool::health::record_terminal_for_class_with_reset_at(
        workspace.path(),
        &crate::tokens_pool::account_registry::AccountId {
            provider: crate::tokens_pool::AccountProvider::Codex,
            name: "captain-seat".to_string(),
        },
        crate::tokens_pool::health::TerminalClassification::TokenExhausted,
        None,
        Some(at(base, 5400)),
        "adapter_v1",
        at(base, -60),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::default());
    let s = Arc::new(
        Server::new(
            identity("node-a"),
            clock.clone(),
            roster(),
            Policy::default(),
            "epoch-test".into(),
        )
        .with_codex_health(workspace.path().to_path_buf()),
    );
    clock.set(91);
    let answer = beat(&s, B, &hb_body(B, json!([]), 1));
    let holds = answer["codex_holds"]
        .as_array()
        .expect("the captain's own hold rides");
    assert_eq!(holds[0]["name"], "captain-seat");
    assert_eq!(holds[0]["cooldown_until"], json!(at(base, 5400)));

    // A worker's later report for the same account wins over the captain's
    // own earlier one — one never-narrows rule, both sources.
    beat(
        &s,
        A,
        &hb_with_holds(
            A,
            json!([{"name": "captain-seat", "reason": "plan_exhausted", "cooldown_until": at(base, 9000)}]),
        ),
    );
    let answer = beat(&s, B, &hb_body(B, json!([]), 1));
    assert_eq!(answer["codex_holds"][0]["cooldown_until"], json!(at(base, 9000)));
}

// -----------------------------------------------------------------
// #16472: the heartbeat relays plan-headroom (release) evidence.
// -----------------------------------------------------------------

fn hb_with(host: &str, holds: Option<Value>, releases: Option<Value>) -> Value {
    let mut body = hb_body(host, json!([]), 1);
    if let Some(holds) = holds {
        body["codex_holds"] = holds;
    }
    if let Some(releases) = releases {
        body["codex_releases"] = releases;
    }
    body
}

fn plan_hold(name: &str, until: u64, learned: u64) -> Value {
    json!({"name": name, "reason": "plan_exhausted", "cooldown_until": until, "learned_at": learned})
}

fn codex_agent(name: &str) -> crate::tokens_pool::account_registry::AccountId {
    crate::tokens_pool::account_registry::AccountId {
        provider: crate::tokens_pool::AccountProvider::Codex,
        name: name.to_string(),
    }
}

/// A release learned on one worker reaches a second worker through ordinary
/// heartbeats with its original observation time; an old hold replayed after
/// it is not republished, a genuinely newer one is; duplicates are
/// idempotent; and a legacy worker that sends no evidence is unaffected
/// (#16472 AC2/AC3/AC4).
#[test]
fn a_release_rides_the_heartbeats_and_supersedes_only_older_holds() {
    let base = ahead(0);
    let s = open_server("node-a");
    let hold = plan_hold("agent-7", at(base, 90_000), at(base, -600));
    beat(&s, A, &hb_with(A, Some(json!([hold.clone()])), None));
    let release = json!([{"name": "agent-7", "observed_at": at(base, -60)}]);
    let answer = beat(&s, A, &hb_with(A, None, Some(release.clone())));
    assert_eq!(answer["codex_releases"], release, "the original observation time rides");
    assert!(answer.get("codex_holds").is_none(), "the superseded hold is not republished");

    // The peer sees the evidence and no hold; a replay of the old hold is dropped.
    beat(&s, B, &hb_with(B, Some(json!([hold.clone()])), None));
    let answer = beat(&s, B, &hb_body(B, json!([]), 1));
    assert_eq!(answer["codex_releases"], release);
    assert!(answer.get("codex_holds").is_none(), "replay cannot re-arm: {answer}");

    // Duplicate delivery changes nothing.
    let again = beat(&s, A, &hb_with(A, None, Some(release.clone())));
    assert_eq!(again["codex_releases"], release);

    // A genuinely newer exhaustion is a hold again; the evidence stays.
    let newer = plan_hold("agent-7", at(base, 90_000), at(base, -10));
    beat(&s, B, &hb_with(B, Some(json!([newer])), None));
    let answer = beat(&s, A, &hb_body(A, json!([]), 1));
    assert_eq!(answer["codex_holds"][0]["learned_at"], json!(at(base, -10)));
    assert_eq!(answer["codex_releases"], release);

    // An unrelated hold, equal-time evidence, and an expired observation never
    // supersede anything, and a report that omits the hold clears nothing.
    let other = plan_hold("agent-8", at(base, 90_000), at(base, -60));
    let equal = json!([{"name": "agent-8", "observed_at": at(base, -60)}]);
    let stale = json!([{"name": "agent-8", "observed_at": at(base, -200_000)}]);
    beat(&s, A, &hb_with(A, Some(json!([other])), Some(equal)));
    let answer = beat(&s, A, &hb_with(A, None, Some(stale)));
    let names: Vec<_> = answer["codex_holds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["agent-7", "agent-8"]);
    let observed: Vec<_> = answer["codex_releases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["observed_at"].as_u64().unwrap())
        .collect();
    assert_eq!(observed, [at(base, -60), at(base, -60)], "the expired report is never ingested");
}

/// A release learned on a worker is applied to the captain's own registered
/// workspaces, and the captain's own release (a manual ranking run or its
/// watch) is published to workers (#16472 AC2).
#[test]
#[serial_test::serial]
fn the_captain_applies_and_publishes_releases_in_its_own_workspaces() {
    let base = ahead(0);
    let workspace = tempfile::tempdir().unwrap();
    let _registry = super::super::test_server::RegistryEnv::empty(workspace.path());
    let hold = |name: &str| {
        crate::tokens_pool::health::record_terminal_for_class_with_reset_at(
            workspace.path(),
            &codex_agent(name),
            crate::tokens_pool::health::TerminalClassification::TokenExhausted,
            None,
            Some(at(base, 90_000)),
            "adapter_v1",
            at(base, -600),
        )
        .unwrap();
    };
    hold("from-worker");
    hold("own");
    let clock = Arc::new(ManualClock::default());
    let s = Arc::new(
        Server::new(
            identity("node-a"),
            clock.clone(),
            roster(),
            Policy::default(),
            "epoch-test".into(),
        )
        .with_codex_health(workspace.path().to_path_buf()),
    );
    clock.set(91);
    let before = beat(&s, B, &hb_body(B, json!([]), 1));
    assert_eq!(before["codex_holds"].as_array().unwrap().len(), 2);

    // A worker's release lifts the captain's own record, and is not republished as a hold.
    beat(
        &s,
        A,
        &hb_with(A, None, Some(json!([{"name": "from-worker", "observed_at": at(base, -60)}]))),
    );
    s.reconcile_codex_releases();
    let health =
        crate::tokens_pool::health::account_health(workspace.path(), &codex_agent("from-worker"))
            .unwrap()
            .unwrap();
    assert!(health.is_eligible_at(base));
    assert_eq!(health.signal_provenance, crate::tokens_pool::health::FLEET_HOLD_PROVENANCE);

    // The captain's own release (here a manual measurement) is published.
    crate::tokens_pool::health::record_availability_at(
        workspace.path(),
        &codex_agent("own"),
        crate::tokens_pool::health::AvailabilityOutcome::Available {
            observed_at: at(base, -30),
        },
        "quota",
        at(base, -20),
    )
    .unwrap();
    let answer = beat(&s, B, &hb_body(B, json!([]), 1));
    assert!(answer.get("codex_holds").is_none(), "{answer}");
    let names: Vec<_> = answer["codex_releases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["name"].as_str().unwrap().to_string(), r["observed_at"].as_u64().unwrap()))
        .collect();
    assert_eq!(
        names,
        [
            ("from-worker".to_string(), at(base, -60)),
            ("own".to_string(), at(base, -30))
        ]
    );
}

/// A manual release in one captain root supersedes a worker's long deadline.
/// A later exhaustion starts a new hold, including on the receiving worker.
#[test]
#[serial_test::serial]
fn a_shorter_hold_after_a_captain_release_expires_at_its_own_deadline() {
    use crate::tokens_pool::health::{
        account_health, apply_codex_releases, merge_codex_holds, record_availability_at,
        AvailabilityOutcome,
    };
    let base = ahead(0);
    let seat = codex_agent("deadline-order");
    let old = plan_hold("deadline-order", at(base, 86_400), at(base, -300));
    let shorter = plan_hold("deadline-order", at(base, 60), at(base, -100));
    for delayed_release in [false, true] {
        let captain = tempfile::tempdir().unwrap();
        let peer = tempfile::tempdir().unwrap();
        let _registry = super::super::test_server::RegistryEnv::empty(captain.path());
        let s = Arc::new(
            Server::new(
                identity("node-a"),
                Arc::new(ManualClock::default()),
                roster(),
                Policy::default(),
                "e".into(),
            )
            .with_codex_health(captain.path().to_owned()),
        );
        let deliver = |body: Value| {
            let response: HeartbeatResponse = serde_json::from_value(beat(&s, A, &body)).unwrap();
            apply_codex_releases(
                peer.path(),
                &response.codex_releases.unwrap_or_default(),
                "fleet-heartbeat",
                base,
            );
            let holds = response.codex_holds.unwrap_or_default();
            merge_codex_holds(peer.path(), &holds, base);
            serde_json::to_value(holds).unwrap()
        };
        deliver(hb_with(A, Some(json!([old])), None));
        if delayed_release {
            deliver(hb_with(A, Some(json!([shorter])), None));
            assert_eq!(
                account_health(peer.path(), &seat)
                    .unwrap()
                    .unwrap()
                    .cooldown_until,
                Some(at(base, 86_400))
            );
        }
        record_availability_at(
            captain.path(),
            &seat,
            AvailabilityOutcome::Available {
                observed_at: at(base, -200),
            },
            "quota",
            base,
        )
        .unwrap();
        if !delayed_release {
            assert_eq!(deliver(hb_body(A, json!([]), 1)), json!([]));
            deliver(hb_with(A, Some(json!([shorter])), None));
        }
        assert_eq!(deliver(hb_body(A, json!([]), 1)), json!([shorter]));
        let health = account_health(peer.path(), &seat).unwrap().unwrap();
        assert_eq!(health.cooldown_until, Some(at(base, 60)));
        assert!(!health.is_eligible_at(at(base, 59)));
        assert!(health.is_eligible_at(at(base, 61)));
    }
}

/// After the release drops off the wire, a returning worker may still replay
/// a live hold. A newly started captain must filter it for a fresh peer.
#[test]
#[serial_test::serial]
fn a_returning_workers_hold_cannot_outlive_the_captains_release_evidence() {
    use crate::tokens_pool::health::{
        account_health, apply_codex_releases, merge_codex_holds, CodexQuotaRelease,
        RELEASE_EVIDENCE_TTL_SECS,
    };
    let now = ahead(0);
    let observed_at = now - RELEASE_EVIDENCE_TTL_SECS - 1;
    let captain = tempfile::tempdir().unwrap();
    let peer = tempfile::tempdir().unwrap();
    let sibling = tempfile::tempdir().unwrap();
    let registry_path = captain.path().join("workspaces.json");
    let mut registry = crate::workspace_registry::WorkspaceRegistry::default();
    registry.add(captain.path(), None).unwrap();
    registry.add(sibling.path(), None).unwrap();
    registry.save(&registry_path).unwrap();
    let _registry = super::super::test_server::RegistryEnv::set(&registry_path);
    let old = plan_hold("returning-worker", now + 3600, observed_at - 60);
    // The sibling saved the release while the captain's own row was still held.
    assert_eq!(
        merge_codex_holds(
            captain.path(),
            &[serde_json::from_value(old.clone()).unwrap()],
            observed_at - 60
        ),
        1
    );
    apply_codex_releases(
        sibling.path(),
        &[CodexQuotaRelease {
            name: "returning-worker".into(),
            observed_at,
        }],
        "watch",
        observed_at,
    );
    let s = Arc::new(
        Server::new(
            identity("node-a"),
            Arc::new(ManualClock::default()),
            roster(),
            Policy::default(),
            "e".into(),
        )
        .with_codex_health(captain.path().to_owned()),
    );
    beat(&s, A, &hb_with(A, Some(json!([old])), None));
    let response: HeartbeatResponse =
        serde_json::from_value(beat(&s, B, &hb_body(B, json!([]), 1))).unwrap();
    assert!(response.codex_releases.is_none());
    let holds = response.codex_holds.unwrap_or_default();
    s.reconcile_codex_releases();
    assert!(account_health(captain.path(), &codex_agent("returning-worker"))
        .unwrap()
        .unwrap()
        .is_eligible_at(now));
    let newer = plan_hold("returning-worker", now + 60, observed_at + 1);
    assert_eq!(
        beat(&s, A, &hb_with(A, Some(json!([newer])), None))["codex_holds"],
        json!([newer])
    );
    assert_eq!(merge_codex_holds(peer.path(), &holds, now), 0);
    assert!(account_health(peer.path(), &codex_agent("returning-worker"))
        .unwrap()
        .is_none());
    assert!(holds.is_empty());
}

/// Local reconciliation retries without another heartbeat. Even while a
/// captain workspace is locked, the production client receives the release.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn the_captain_reconciles_its_own_roots_against_what_it_publishes() {
    use crate::tokens_pool::health::{account_health, record_availability_at, AvailabilityOutcome};
    let base = ahead(0);
    let (one, two, reg_dir) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let reg_file = reg_dir.path().join("workspaces.json");
    let mut registry = crate::workspace_registry::WorkspaceRegistry::default();
    registry.add(one.path(), None).unwrap();
    registry.add(two.path(), None).unwrap();
    registry.save(&reg_file).unwrap();
    let _registry = super::super::test_server::RegistryEnv::set(&reg_file);
    for root in [one.path(), two.path()] {
        for name in ["own", "from-worker"] {
            crate::tokens_pool::health::record_terminal_for_class_with_reset_at(
                root,
                &codex_agent(name),
                crate::tokens_pool::health::TerminalClassification::TokenExhausted,
                None,
                Some(at(base, 90_000)),
                "adapter_v1",
                at(base, -600),
            )
            .unwrap();
        }
    }
    let clock = Arc::new(ManualClock::default());
    let s = Arc::new(
        Server::new(identity("node-a"), clock.clone(), roster(), Policy::default(), "e".into())
            .with_codex_health(one.path().to_path_buf()),
    );
    clock.set(91);
    let eligible = |root: &std::path::Path, name: &str| {
        account_health(root, &codex_agent(name))
            .unwrap()
            .unwrap()
            .is_eligible_at(base)
    };
    // The manual run lifts the first root only.
    record_availability_at(
        one.path(),
        &codex_agent("own"),
        AvailabilityOutcome::Available {
            observed_at: at(base, -30),
        },
        "quota",
        at(base, -20),
    )
    .unwrap();
    assert!(eligible(one.path(), "own") && !eligible(two.path(), "own"));
    let answer = beat(&s, B, &hb_body(B, json!([]), 1));
    assert!(answer["codex_releases"].to_string().contains("own"));
    s.reconcile_codex_releases();
    assert!(eligible(two.path(), "own"), "the sibling follows what the captain publishes");

    let lock = crate::tokens_pool::health::lock_path(two.path());
    std::fs::create_dir(&lock).unwrap();
    let addr = listen(Arc::clone(&s)).await;
    let heartbeat = |body| {
        tokio::task::spawn_blocking(move || {
            super::super::client::post_blocking::<Value, HeartbeatResponse>(
                &format!("http://{addr}"),
                HEARTBEAT_PATH,
                &body,
            )
            .unwrap()
        })
    };
    let release = json!([{"name": "from-worker", "observed_at": at(base, -60)}]);
    let received = heartbeat(hb_with(A, None, Some(release))).await.unwrap();
    assert!(received
        .codex_releases
        .unwrap()
        .iter()
        .any(|r| r.name == "from-worker"));

    // Let a complete reconciliation encounter the locked root. Subsequent
    // heartbeats can still read the evidence while that root awaits a retry.
    let retry = Arc::clone(&s);
    tokio::task::spawn_blocking(move || retry.reconcile_codex_releases())
        .await
        .unwrap();
    assert!(!eligible(two.path(), "from-worker"));
    let maintenance = spawn_maintenance(
        Arc::clone(&s),
        Arc::new(super::super::roster::StaticRoster(roster())),
        Options {
            sweep_interval: Duration::from_millis(25),
            ..Options::default()
        },
    );
    let reply = heartbeat(hb_body(A, json!([]), 1)).await.unwrap();
    assert!(reply
        .codex_releases
        .unwrap()
        .iter()
        .any(|r| r.name == "from-worker"));
    std::fs::remove_dir(&lock).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !eligible(two.path(), "from-worker") {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("maintenance must retry without another heartbeat");
    assert!(eligible(one.path(), "from-worker"));
    maintenance.abort();
    let _ = maintenance.await;
}

/// Releasing a plan hold keeps a separate, shorter session restriction on the
/// same account in the published answer: A's long plan hold, B's live session
/// limit, then A's newer plan release; the next heartbeat still sees the session hold (#16472
/// review).
#[test]
fn a_plan_release_leaves_a_separate_session_restriction_published() {
    let base = ahead(0);
    let s = open_server("node-a");
    let plan = plan_hold("agent-9", at(base, 90_000), at(base, -600));
    let session = json!({"name": "agent-9", "reason": "session_limit",
        "cooldown_until": at(base, 600), "learned_at": at(base, -5)});
    beat(&s, A, &hb_with(A, Some(json!([plan])), None));
    let overlap = beat(&s, B, &hb_with(B, Some(json!([session.clone()])), None));
    assert_eq!(overlap["codex_holds"].as_array().unwrap().len(), 2);
    beat(
        &s,
        A,
        &hb_with(A, None, Some(json!([{"name": "agent-9", "observed_at": at(base, -60)}]))),
    );
    let answer = beat(&s, B, &hb_body(B, json!([]), 1));
    let holds = answer["codex_holds"]
        .as_array()
        .expect("the session hold survives");
    assert_eq!(holds.len(), 1, "{answer}");
    assert_eq!(holds[0]["reason"], json!("session_limit"));
    assert_eq!(holds[0]["cooldown_until"], session["cooldown_until"]);
}

/// An old worker's heartbeat (no release field) and an old captain's answer
/// (none either) read as before (#16472 AC4).
#[test]
fn heartbeats_without_release_evidence_are_unchanged() {
    let s = open_server("node-a");
    let answer = beat(&s, A, &hb_body(A, json!([]), 1));
    assert!(answer.get("codex_releases").is_none());
    let legacy: crate::fleet_dispatch::proto::HeartbeatResponse =
        serde_json::from_value(json!({"server_epoch": "e", "grace": false})).unwrap();
    assert!(legacy.codex_releases.is_none());
}

// -----------------------------------------------------------------
// #13943: `POST /v1/tokens-refresh` — the on-demand fleet probe
// (`tokens refresh --fleet`, part 3 of #13893).
// -----------------------------------------------------------------

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::token_ranking_refresh::RefreshOutcome;

/// A probe's `.ranking` rewrite with a pinned mtime, so the probe instant
/// is a fact the test names rather than a race with the filesystem clock.
fn write_ranking_at(dir: &std::path::Path, rows: &str, mtime: SystemTime) {
    let path = dir.join(".ranking");
    std::fs::write(&path, rows).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

/// A captain that can run an on-demand probe over `pool` (#13943): the
/// clock is returned so a test can order arrivals and completions.
fn refreshing_server(
    probe: std::sync::Arc<dyn Fn() -> RefreshOutcome + Send + Sync>,
    ranking: &str,
) -> (Arc<Server<StaticIdentity>>, tempfile::TempDir, Arc<ManualClock>) {
    let pool = tempfile::tempdir().unwrap();
    write_ranking_at(pool.path(), ranking, UNIX_EPOCH);
    let clock = Arc::new(ManualClock::default());
    let s = Arc::new(
        Server::new(
            identity("node-a"),
            clock.clone(),
            roster(),
            Policy::default(),
            "epoch-test".into(),
        )
        .with_token_probe(pool.path().to_path_buf())
        .with_token_refresh(probe),
    );
    clock.set(91);
    (s, pool, clock)
}

/// The probe the request names runs now, the answer carries the probe
/// instant (`probed_at`), and the very next heartbeat publishes that same
/// instant to the fleet (#13943 acceptance: the snapshot workers receive
/// carries the new `probed_at`).
#[tokio::test]
async fn a_tokens_refresh_runs_the_captains_probe_and_answers_its_instant() {
    let runs = Arc::new(AtomicUsize::new(0));
    let pool = tempfile::tempdir().unwrap();
    write_ranking_at(pool.path(), "agent-1|available|0.42\n", UNIX_EPOCH);
    let clock = Arc::new(ManualClock::default());
    let dir = pool.path().to_path_buf();
    let seen_runs = Arc::clone(&runs);
    let probe: std::sync::Arc<dyn Fn() -> RefreshOutcome + Send + Sync> =
        std::sync::Arc::new(move || {
            seen_runs.fetch_add(1, Ordering::SeqCst);
            // What `tokens check --ranking` leaves behind: a fresh ranking
            // with a later mtime.
            write_ranking_at(
                &dir,
                "agent-1|exhausted||2026-11-21T03:00:00Z\n",
                UNIX_EPOCH + Duration::from_secs(1_000_000_500),
            );
            RefreshOutcome::Success
        });
    let s = Arc::new(
        Server::new(identity("node-a"), clock, roster(), Policy::default(), "epoch-test".into())
            .with_token_probe(pool.path().to_path_buf())
            .with_token_refresh(probe),
    );
    let addr = listen(Arc::clone(&s)).await;
    let (status, body) = post(addr, "/v1/tokens-refresh", &json!({"host_id": A})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["coalesced"], json!(false));
    let probed_at = body["probed_at"].as_str().expect("the probe instant");
    let expected = DateTime::<Utc>::from(UNIX_EPOCH + Duration::from_secs(1_000_000_500));
    assert_eq!(
        probed_at.parse::<DateTime<Utc>>().unwrap(),
        expected,
        "the answer names the probe the captain just ran"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1, "exactly one probe ran");

    // The snapshot the fleet receives carries the same new probe instant
    // and the probe's verdicts (AC: workers' snapshot carries new probed_at).
    let (_, hb) = post(addr, "/v1/heartbeat", &hb_body(A, json!([]), 1)).await;
    let probe_json = &hb["token_probe"];
    assert_eq!(probe_json["probed_at"].as_str().unwrap(), probed_at);
    assert_eq!(probe_json["accounts"][0]["status"], json!("exhausted"));
}

/// A request arriving while a probe runs joins that probe: one probe run,
/// both requests answered with its instant, the second marked coalesced
/// (#13943 acceptance: the coalescing rate-limit).
#[tokio::test]
async fn a_request_while_a_probe_runs_joins_it_without_a_second_probe() {
    let runs = Arc::new(AtomicUsize::new(0));
    let (probe_started, started_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = std::sync::Mutex::new(release_rx);
    let pool = tempfile::tempdir().unwrap();
    write_ranking_at(pool.path(), "agent-1|available|0.42\n", UNIX_EPOCH);
    let dir = pool.path().to_path_buf();
    let seen_runs = Arc::clone(&runs);
    let probe: std::sync::Arc<dyn Fn() -> RefreshOutcome + Send + Sync> =
        std::sync::Arc::new(move || {
            seen_runs.fetch_add(1, Ordering::SeqCst);
            let _ = probe_started.send(());
            // Hold the probe until the test has a second request arrive.
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10));
            write_ranking_at(
                &dir,
                "agent-1|exhausted||2026-11-21T03:00:00Z\n",
                UNIX_EPOCH + Duration::from_secs(1_000_000_500),
            );
            RefreshOutcome::Success
        });
    let (s, _pool, clock) = refreshing_server(probe, "agent-1|available|0.42\n");
    let body = json!({"host_id": A}).to_string();
    clock.set(100);
    let first = {
        let s = Arc::clone(&s);
        let body = body.clone();
        tokio::spawn(async move { s.tokens_refresh(A, body.as_bytes()).await })
    };
    // Wait for the probe to be running, yielding to the runtime: the
    // current-thread test runtime only polls the spawned task while this
    // main task awaits.
    let mut probe_running = false;
    for _ in 0..500 {
        if started_rx.try_recv().is_ok() {
            probe_running = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(probe_running, "the probe is running");
    // The second operator arrives mid-probe; the probe completes after
    // that, so the second answer must be the first probe's.
    clock.set(101);
    let second = {
        let s = Arc::clone(&s);
        let body = body.clone();
        tokio::spawn(async move { s.tokens_refresh(A, body.as_bytes()).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    clock.set(102);
    let _ = release_tx.send(());

    let (reply_a, call_a) = first.await.unwrap();
    let (reply_b, call_b) = second.await.unwrap();
    assert_eq!(reply_a.status, 200);
    assert_eq!(reply_b.status, 200);
    let a: Value = serde_json::from_str(&reply_a.body).unwrap();
    let b: Value = serde_json::from_str(&reply_b.body).unwrap();
    assert_eq!(a["coalesced"], json!(false), "the first request ran the probe");
    assert_eq!(b["coalesced"], json!(true), "the second joined it");
    assert_eq!(a["probed_at"], b["probed_at"], "one probe, one instant");
    assert_eq!(runs.load(Ordering::SeqCst), 1, "no second probe was started");
    assert_eq!(call_a.reason.as_deref(), Some("probed"));
    assert_eq!(call_b.reason.as_deref(), Some("coalesced"));
}

/// A captain built without a probe hook answers 503 with a reason — the
/// worker exits non-zero, nothing is probed (#13943).
#[tokio::test]
async fn a_server_without_a_probe_hook_refuses_the_refresh() {
    let (s, _pool) = probing_server("node-a", "agent-1|available|0.42\n");
    let (reply, call) = s
        .tokens_refresh(A, json!({"host_id": A}).to_string().as_bytes())
        .await;
    assert_eq!(reply.status, 503);
    let body: Value = serde_json::from_str(&reply.body).unwrap();
    assert!(body["error"].as_str().unwrap().contains("probe"), "{body}");
    assert_eq!(call.result, "error");
}

/// A probe that ran and failed is an answer carrying the failure, not a
/// protocol error: the worker exits non-zero on the captain's own reason
/// (#13943).
#[tokio::test]
async fn a_failed_probe_is_answered_with_its_reason() {
    let probe: std::sync::Arc<dyn Fn() -> RefreshOutcome + Send + Sync> =
        std::sync::Arc::new(|| RefreshOutcome::Failure("every account errored".into()));
    let (s, _pool, _clock) = refreshing_server(probe, "agent-1|available|0.42\n");
    let (reply, call) = s
        .tokens_refresh(A, json!({"host_id": A}).to_string().as_bytes())
        .await;
    assert_eq!(reply.status, 200, "the request was served");
    let body: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(body["error"], json!("every account errored"));
    assert!(body.get("probed_at").is_none(), "no instant for a failed probe: {body}");
    assert_eq!(call.result, "error", "the span reports the probe's failure");
}

/// A body naming another host is the same 403 every endpoint answers.
#[tokio::test]
async fn a_refresh_naming_another_host_is_refused() {
    let probe: std::sync::Arc<dyn Fn() -> RefreshOutcome + Send + Sync> =
        std::sync::Arc::new(|| RefreshOutcome::Success);
    let (s, _pool, _clock) = refreshing_server(probe, "agent-1|available|0.42\n");
    let (reply, _) = s
        .tokens_refresh(A, json!({"host_id": B}).to_string().as_bytes())
        .await;
    assert_eq!(reply.status, 403);
}

// -----------------------------------------------------------------
// #16596: the scoped API-key exchange — `POST /v1/key-marks` reports
// what a host saw of a pooled key, `POST /v1/key-marks-read` reads the
// fleet's observations back, before any heartbeat.
// -----------------------------------------------------------------

use crate::api_keys_pool::bad_marks::test_clock;

const T0: u64 = 1_800_000_000;

/// Pin the captain's wall clock to `unix` until the guard drops: the
/// exchange's deadlines are Unix instants, and the [`ManualClock`] above
/// only measures uptime.
fn pinned_wall(unix: u64) -> test_clock::Pin {
    test_clock::pin(unix)
}

/// One observation of `zai/agent-7`: `resets_at` only on a failure.
fn observation(kind: &str, observed_at: u64, resets_at: Option<u64>) -> Value {
    let mut observation = json!({
        "provider": "zai",
        "account": "agent-7",
        "kind": kind,
        "observed_at": observed_at
    });
    if let Some(resets_at) = resets_at {
        observation["resets_at"] = json!(resets_at);
    }
    observation
}

fn with(mut observation: Value, field: &str, value: Value) -> Value {
    observation[field] = value;
    observation
}

/// A model-scoped observation of `zai/agent-7`.
fn scoped(class: &str, kind: &str, observed_at: u64, resets_at: Option<u64>) -> Value {
    with(observation(kind, observed_at, resets_at), "model_class", json!(class))
}

fn key_report(host: &str, observations: Value) -> Value {
    json!({"host_id": host, "observations": observations})
}

/// `host` reports `observations` through the captain; the answer's
/// `(accepted, discarded)`.
fn report(s: &Server<StaticIdentity>, host: &str, observations: &[Value]) -> (u32, u32) {
    let body = key_report(host, json!(observations)).to_string();
    let (reply, call) = s.handle(host, KEY_MARKS_PATH, body.as_bytes());
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!((call.endpoint.as_str(), call.result), (KEY_MARKS_PATH, "ok"));
    let answer: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(answer["server_epoch"], json!("epoch-test"));
    let count = |key: &str| u32::try_from(answer[key].as_u64().unwrap()).unwrap();
    (count("accepted"), count("discarded"))
}

/// What `host` reads through the captain: the live observations.
fn read(s: &Server<StaticIdentity>, host: &str) -> Vec<Value> {
    let body = json!({"host_id": host}).to_string();
    let (reply, call) = s.handle(host, KEY_MARKS_READ_PATH, body.as_bytes());
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!((call.endpoint.as_str(), call.result), (KEY_MARKS_READ_PATH, "ok"));
    let answer: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(answer["server_epoch"], json!("epoch-test"));
    answer["observations"].as_array().unwrap().clone()
}

fn find<'a>(records: &'a [Value], provider: &str, account: &str, class: Option<&str>) -> &'a Value {
    records
        .iter()
        .find(|r| {
            r["provider"] == provider
                && r["account"] == account
                && r["model_class"].as_str() == class
        })
        .unwrap_or_else(|| panic!("no record for {provider}/{account}/{class:?}: {records:?}"))
}

/// #16596 AC1: a roster host publishes a mark and another host reads the
/// accepted mark at once — before either sends a heartbeat. A publishes
/// through the real listener (the ack it gets is the captain's 200) and B
/// reads through the captain; then the other way round.
#[tokio::test]
async fn a_report_is_readable_by_another_host_before_any_heartbeat() {
    let _wall = pinned_wall(T0);
    let s = open_key_server("node-a");
    let addr = listen(Arc::clone(&s)).await;

    let body = key_report(A, json!([observation("exhausted", T0, Some(T0 + 3_600))]));
    let (status, ack) = post(addr, KEY_MARKS_PATH, &body).await;
    assert_eq!(status, 200, "{ack}");
    assert_eq!(ack, json!({"server_epoch": "epoch-test", "accepted": 1, "discarded": 0}));
    let records = read(&s, B);
    assert_eq!(
        records,
        vec![json!({
            "provider": "zai",
            "account": "agent-7",
            "kind": "exhausted",
            "resets_at": T0 + 3_600,
            "observed_at": T0,
            "reported_by": A
        })],
        "the verified caller is the reporter"
    );
    // Neither host sent a heartbeat: the dispatch table knows neither.
    assert!(s.table.lock().unwrap().host(A).is_none());
    assert!(s.table.lock().unwrap().host(B).is_none());

    // The other way round: B reports through the captain, A reads over the
    // wire and sees B's recovery with the order it claims.
    assert_eq!(report(&s, B, &[observation("recovered", T0 + 50, None)]), (1, 0));
    let (status, answer) = post(addr, KEY_MARKS_READ_PATH, &json!({"host_id": A})).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["observations"].as_array().unwrap().len(), 1);
    assert_eq!(answer["observations"][0]["kind"], json!("recovered"));
    assert_eq!(answer["observations"][0]["reported_by"], json!(B));
    assert_eq!(answer["observations"][0]["observed_at"], json!(T0 + 50));
    assert!(answer["observations"][0].get("resets_at").is_none());
}

/// #16596: with the Unix clock under the test's control, a mark is live
/// immediately before its absolute reset and gone at the reset instant, for
/// both kinds — and replaying the lapsed evidence holds nothing.
#[test]
fn a_mark_is_live_immediately_before_its_reset_and_gone_at_the_instant() {
    for kind in ["exhausted", "rate_limited"] {
        let wall = pinned_wall(T0);
        let s = open_key_server("node-a");
        let reset = T0 + 7 * 24 * 3_600;
        let failure = observation(kind, T0, Some(reset));
        assert_eq!(report(&s, A, std::slice::from_ref(&failure)), (1, 0));

        for now in [T0 + MAX_OBSERVATION_AGE_SECS + 1, reset - 1] {
            wall.set(now);
            let records = read(&s, B);
            assert_eq!(records.len(), 1, "{kind} should still be live at {now}");
            assert_eq!(records[0]["resets_at"], json!(reset));
        }

        wall.set(reset);
        assert!(read(&s, B).is_empty(), "{kind}: at the reset instant");
        assert_eq!(
            report(&s, A, std::slice::from_ref(&failure)),
            (0, 1),
            "{kind}: lapsed evidence holds nothing"
        );
        assert!(read(&s, A).is_empty());
    }
}

#[test]
fn replay_after_a_short_failure_expires_does_not_restore_a_long_failure() {
    for class in [None, Some("glm-5.4")] {
        let wall = pinned_wall(T0);
        let s = open_key_server("node-a");
        let mark = |kind, at, reset| match class {
            Some(class) => scoped(class, kind, at, reset),
            None => observation(kind, at, reset),
        };
        let exhausted = mark("exhausted", T0, Some(T0 + 100));
        assert_eq!(report(&s, A, std::slice::from_ref(&exhausted)), (1, 0));
        wall.set(T0 + 1);
        assert_eq!(report(&s, B, &[mark("recovered", T0 + 1, None)]), (1, 0));
        wall.set(T0 + 2);
        assert_eq!(report(&s, A, &[mark("rate_limited", T0 + 2, Some(T0 + 5))]), (1, 0));

        wall.set(T0 + 5);
        assert_eq!(report(&s, A, &[exhausted]), (0, 1));
        assert!(read(&s, B).is_empty());
    }
}

/// #16596: a second provider with the same account label, a second account
/// and a second model class are separate scopes — a mark or a recovery on
/// one leaves the others as they were.
#[test]
fn providers_accounts_and_model_classes_are_independent_scopes() {
    let _wall = pinned_wall(T0);
    let s = open_key_server("node-a");
    let other_provider =
        with(observation("exhausted", T0, Some(T0 + 100)), "provider", json!("openai"));
    let other_account =
        with(observation("exhausted", T0, Some(T0 + 100)), "account", json!("agent-8"));
    assert_eq!(
        report(
            &s,
            A,
            &[
                other_provider,
                other_account,
                scoped("glm-5.4", "exhausted", T0, Some(T0 + 100)),
                scoped("glm-5.3-flash", "rate_limited", T0, Some(T0 + 60)),
            ]
        ),
        (4, 0)
    );
    let records = read(&s, B);
    assert_eq!(records.len(), 4);
    assert_eq!(find(&records, "openai", "agent-7", None)["kind"], json!("exhausted"));
    assert_eq!(find(&records, "zai", "agent-8", None)["kind"], json!("exhausted"));
    assert_eq!(find(&records, "zai", "agent-7", Some("glm-5.4"))["kind"], json!("exhausted"));
    assert_eq!(
        find(&records, "zai", "agent-7", Some("glm-5.3-flash"))["kind"],
        json!("rate_limited")
    );
    assert!(
        records.iter().all(|r| !(r["provider"] == "zai"
            && r["account"] == "agent-7"
            && r.get("model_class").is_none())),
        "no account-wide observation was reported: {records:?}"
    );

    // A recovery on one class clears that class only.
    assert_eq!(report(&s, B, &[scoped("glm-5.4", "recovered", T0 + 5, None)]), (1, 0));
    let records = read(&s, A);
    assert_eq!(records.len(), 4);
    assert_eq!(find(&records, "zai", "agent-7", Some("glm-5.4"))["kind"], json!("recovered"));
    assert_eq!(
        find(&records, "zai", "agent-7", Some("glm-5.3-flash"))["kind"],
        json!("rate_limited")
    );
    assert_eq!(find(&records, "openai", "agent-7", None)["kind"], json!("exhausted"));

    // Account-wide: a failure with no class is its own scope, above the
    // classes, and so is its recovery.
    assert_eq!(
        report(&s, A, &[observation("exhausted", T0 + 6, Some(T0 + 7 * 24 * 3_600))]),
        (1, 0)
    );
    assert_eq!(read(&s, B).len(), 5);
    assert_eq!(report(&s, B, &[observation("recovered", T0 + 10, None)]), (1, 0));
    let records = read(&s, A);
    assert_eq!(find(&records, "zai", "agent-7", None)["kind"], json!("recovered"));
    assert_eq!(
        find(&records, "zai", "agent-7", Some("glm-5.3-flash"))["kind"],
        json!("rate_limited"),
        "an account-wide recovery leaves a class's own mark alone"
    );
}

/// #16596 AC2: a failure, a later success from B, then the original failure
/// again. Both read the recovery and the replay leaves the key clear. A
/// still newer failure stays active with its original deadline through a
/// replay of B's success and an empty report. Account-wide and model-scoped.
#[test]
fn a_recovery_clears_a_failure_and_replays_and_empty_reports_change_nothing() {
    let _wall = pinned_wall(T0);
    let s = open_key_server("node-a");

    let failure = observation("exhausted", T0, Some(T0 + 3_600));
    assert_eq!(report(&s, A, std::slice::from_ref(&failure)), (1, 0));
    assert_eq!(report(&s, B, &[observation("recovered", T0 + 10, None)]), (1, 0));
    for host in [A, B] {
        let records = read(&s, host);
        assert_eq!(records.len(), 1, "{host}");
        assert_eq!(records[0]["kind"], json!("recovered"), "{host}");
        assert_eq!(records[0]["reported_by"], json!(B));
        assert_eq!(records[0]["observed_at"], json!(T0 + 10));
    }
    assert_eq!(
        report(&s, A, std::slice::from_ref(&failure)),
        (0, 1),
        "the original failure again"
    );
    assert_eq!(read(&s, A)[0]["kind"], json!("recovered"));

    assert_eq!(
        report(&s, A, &[observation("exhausted", T0 + 20, Some(T0 + 500))]),
        (1, 0),
        "a still newer failure"
    );
    assert_eq!(
        report(&s, B, &[observation("recovered", T0 + 10, None)]),
        (0, 1),
        "B's success replayed"
    );
    assert_eq!(report(&s, B, &[]), (0, 0), "an empty report");
    let records = read(&s, B);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["kind"], json!("exhausted"));
    assert_eq!(records[0]["resets_at"], json!(T0 + 500));
    assert_eq!(records[0]["reported_by"], json!(A));

    // The same story on one model class.
    let class_failure = scoped("glm-5.4", "rate_limited", T0, Some(T0 + 60));
    assert_eq!(report(&s, A, std::slice::from_ref(&class_failure)), (1, 0));
    assert_eq!(report(&s, B, &[scoped("glm-5.4", "recovered", T0 + 5, None)]), (1, 0));
    assert_eq!(report(&s, A, &[class_failure]), (0, 1));
    let glm: Vec<_> = read(&s, A)
        .into_iter()
        .filter(|r| r["model_class"] == json!("glm-5.4"))
        .collect();
    assert_eq!(glm.len(), 1);
    assert_eq!(glm[0]["kind"], json!("recovered"));
    assert_eq!(glm[0]["reported_by"], json!(B));
}

#[test]
fn key_mark_registration_uses_the_configured_pool_file_names() {
    let _wall = pinned_wall(T0);
    let workspace = tempfile::tempdir().unwrap();
    let provider = "fixture-key-marks";
    let dir = workspace.path().join(".loom/api-keys").join(provider);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("agent-7.env"), [0xff]).unwrap();

    let clock = Arc::new(ManualClock::default());
    let server =
        Server::new(identity("node-a"), clock, roster(), Policy::default(), "epoch-test".into());
    let mark = with(observation("recovered", T0, None), "provider", json!(provider));
    let body = key_report(A, json!([mark])).to_string();
    let (reply, _) = server.handle(A, KEY_MARKS_PATH, body.as_bytes());
    assert_eq!(reply.status, 400);
    assert!(read(&server, B).is_empty());

    let server = server.with_api_key_pool(workspace.path().to_owned());
    assert_eq!(report(&server, A, &[mark]), (1, 0));
    let records = read(&server, B);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["provider"], json!(provider));
    assert_eq!(records[0]["account"], json!("agent-7"));
}

/// #16596 AC3: a mismatched reporting host, an unregistered account, an
/// invalid explicit scope and an oversized request are refused, and each
/// refused write leaves the prior observations intact — including the
/// valid observations that shared a refused report.
#[tokio::test]
async fn rejected_writes_leave_prior_observations_intact() {
    let _wall = pinned_wall(T0);
    let s = open_key_server("node-a");
    let addr = listen(Arc::clone(&s)).await;
    assert_eq!(report(&s, A, &[observation("exhausted", T0, Some(T0 + 3_600))]), (1, 0));
    let before = read(&s, B);
    assert_eq!(before.len(), 1);

    // The caller is A (loopback); the body names B.
    let mismatched = key_report(B, json!([observation("recovered", T0 + 5, None)]));
    let (status, body) = post(addr, KEY_MARKS_PATH, &mismatched).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["server_epoch"], json!("epoch-test"));

    // A valid observation of another scope rides every refused report: it
    // must not be applied either.
    let spare = with(observation("recovered", T0 + 5, None), "account", json!("agent-8"));
    for (what, faulty, field) in [
        (
            "an unregistered account",
            with(observation("recovered", T0 + 5, None), "account", json!("../etc")),
            "observations[1].account",
        ),
        (
            "a well-formed account that is not registered",
            with(observation("recovered", T0 + 5, None), "account", json!("never-registered")),
            "observations[1].account",
        ),
        (
            "an uppercase account label",
            with(observation("recovered", T0 + 5, None), "account", json!("Agent-7")),
            "observations[1].account",
        ),
        (
            "an invalid provider",
            with(observation("recovered", T0 + 5, None), "provider", json!("Zai")),
            "observations[1].provider",
        ),
        (
            "an invalid explicit scope",
            with(observation("exhausted", T0, Some(T0 + 60)), "model_class", json!("has space")),
            "observations[1].model_class",
        ),
        (
            "an empty explicit scope",
            with(observation("exhausted", T0, Some(T0 + 60)), "model_class", json!("")),
            "observations[1].model_class",
        ),
        (
            "a failure without a reset",
            observation("exhausted", T0, None),
            "observations[1].resets_at",
        ),
        (
            "a recovery with a reset",
            observation("recovered", T0 + 5, Some(T0 + 60)),
            "observations[1].resets_at",
        ),
        (
            "an unknown kind",
            with(observation("recovered", T0 + 5, None), "kind", json!("quota_nuked")),
            "",
        ),
    ] {
        let body = key_report(A, json!([spare, faulty]));
        let (status, answer) = post(addr, KEY_MARKS_PATH, &body).await;
        assert_eq!(status, 400, "{what}: {answer}");
        if !field.is_empty() {
            let error = answer["error"].as_str().unwrap();
            assert!(error.contains(field), "{what}: {error}");
            assert!(!error.contains("../etc"), "{what}: the value is never echoed: {error}");
        }
        assert_eq!(read(&s, B), before, "{what}");
    }
    // Too many observations.
    let many = key_report(A, json!(vec![observation("recovered", T0 + 5, None); 65]));
    let (status, answer) = post(addr, KEY_MARKS_PATH, &many).await;
    assert_eq!(status, 400, "{answer}");
    assert_eq!(read(&s, B), before);

    // The listener's own limits: oversized, malformed, and POST only.
    let (status, body) = raw(
        addr,
        format!(
            "POST {KEY_MARKS_PATH} HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        ),
    )
    .await;
    assert_eq!((status, body["server_epoch"].clone()), (413, json!("epoch-test")));
    let (status, _) = raw(
        addr,
        format!("POST {KEY_MARKS_READ_PATH} HTTP/1.1\r\nContent-Length: 2\r\n\r\n{{}}"),
    )
    .await;
    assert_eq!(status, 400, "a read without host_id");
    let (status, _) = raw(addr, format!("GET {KEY_MARKS_PATH} HTTP/1.1\r\n\r\n")).await;
    assert_eq!(status, 405);
    assert_eq!(read(&s, B), before);

    // Still serving, and the read is served to the wire too.
    let (status, answer) = post(addr, KEY_MARKS_READ_PATH, &json!({"host_id": A})).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["observations"], json!(before));
    let (status, hb) = post(addr, "/v1/heartbeat", &hb_body(A, json!([]), 1)).await;
    assert_eq!(status, 200, "{hb}");
}

/// #16596 AC3: an old worker never calls the exchange, and its heartbeat
/// and claims get exactly the answers an old captain gave.
#[tokio::test]
async fn an_old_worker_heartbeats_and_claims_against_the_extended_captain_unchanged() {
    let s = open_server("node-a");
    let addr = listen(Arc::clone(&s)).await;
    let (status, hb) = post(addr, "/v1/heartbeat", &hb_body(A, json!([]), 4)).await;
    assert_eq!((status, hb), (200, json!({"server_epoch": "epoch-test", "grace": false})));
    let (status, grant) = post(addr, "/v1/claim", &claim_body(A, 7, "builder")).await;
    assert_eq!(status, 200, "{grant}");
    assert_eq!(grant["granted"], json!(true));
    assert_eq!(grant["ttl_s"], json!(1200));
    let mut keys: Vec<_> = grant.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        ["assignment_id", "granted", "server_epoch", "ttl_s"],
        "no exchange field rides a claim: {grant}"
    );
    // The exchange stays empty until a host of this build reports.
    assert!(read(&s, B).is_empty());
}

/// The exchange is soft state like the rest of the captain: a restart
/// starts it empty, and a host's report is simply accepted again.
#[test]
fn a_restarted_captain_starts_the_exchange_empty() {
    let _wall = pinned_wall(T0);
    let first = open_key_server("node-a");
    let failure = observation("exhausted", T0, Some(T0 + 3_600));
    assert_eq!(report(&first, A, std::slice::from_ref(&failure)), (1, 0));
    let second = open_key_server("node-a");
    assert!(read(&second, B).is_empty());
    assert_eq!(report(&second, A, &[failure]), (1, 0));
    assert_eq!(read(&second, B).len(), 1);
}

/// The captain's maintenance sweep runs the store's burst calendar (#17559):
/// a server built with a scheduler starts the occurrence that has fallen
/// due, with no request served and no operator command.
#[tokio::test]
async fn maintenance_sweeps_the_burst_calendar() {
    use crate::fleet_burst::scheduler::{Scheduler, StaticDefinition};
    use crate::fleet_burst::{Defined, Event, Ledger};
    use crate::fleet_captain::resolve_gate;
    use crate::fleet_store::{burst, compiled};

    let tmp = tempfile::tempdir().unwrap();
    // Start this hour, so the window remains open across midnight.
    let hour = chrono::Utc::now();
    let today = hour.date_naive();
    let mut doc = crate::fleet_store::test_support::sample_compiled();
    doc["burst"] = json!({
        "overlay": {},
        "default_hours": 1,
        "max_hours": 2,
        "schedule": {"weekly": format!("{} {}", burst::day_name(chrono::Datelike::weekday(&today)), hour.format("%H:00")), "hours": 2}
    });
    let doc = compiled::parse(&doc.to_string()).unwrap();
    let scheduler = Scheduler::new(
        resolve_gate(Some("node-a"), "node-a"),
        Ledger::new(tmp.path().join("fleet-burst")),
        Arc::new(StaticDefinition(Defined::Yes(burst::from_compiled(&doc).unwrap().unwrap()))),
        None,
    );
    scheduler.reload();
    let s = Arc::new(
        Server::new(
            identity("node-a"),
            Arc::new(ManualClock::default()),
            roster(),
            Policy::default(),
            "epoch-test".into(),
        )
        .with_burst_scheduler(scheduler),
    );
    assert!(s.has_burst_scheduler());
    let maintenance = spawn_maintenance(
        Arc::clone(&s),
        Arc::new(super::super::roster::StaticRoster(roster())),
        Options {
            sweep_interval: Duration::from_millis(25),
            ..Options::default()
        },
    );
    let ledger = Ledger::new(tmp.path().join("fleet-burst"));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !ledger
            .history()
            .is_ok_and(|h| h.iter().any(|r| r.event == Event::Started))
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the sweep starts the due occurrence");
    maintenance.abort();
    let _ = maintenance.await;
    let started = ledger.history().unwrap().remove(0);
    assert_eq!(started.event, Event::Started);
    assert_eq!(
        started.occurrence.as_deref(),
        Some(
            today
                .and_hms_opt(chrono::Timelike::hour(&hour), 0, 0)
                .unwrap()
                .and_utc()
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                .as_str()
        )
    );
    assert!(chrono::Utc::now() < started.until.unwrap());
    assert_eq!((started.by.as_str(), started.source.as_str()), ("captain", "schedule"));
}

/// A store a test changes while the captain runs, counting its reads.
struct CountedStore {
    defined: Mutex<crate::fleet_burst::Defined>,
    loads: std::sync::atomic::AtomicUsize,
}

impl CountedStore {
    fn new(defined: crate::fleet_burst::Defined) -> Arc<Self> {
        Arc::new(Self {
            defined: Mutex::new(defined),
            loads: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn set(&self, defined: crate::fleet_burst::Defined) {
        *self.defined.lock().unwrap() = defined;
    }

    fn loads(&self) -> usize {
        self.loads.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Wait until `more` reads have completed after this call, so the last
    /// [`CountedStore::set`] has reached the scheduler.
    async fn reloaded(&self, more: usize) {
        let target = self.loads() + more;
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.loads() < target {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the running captain must keep re-reading the burst definition");
        // A completed `load` is stored by the same blocking task right after.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

impl crate::fleet_burst::scheduler::DefinitionSource for CountedStore {
    fn load(&self) -> crate::fleet_burst::Defined {
        self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.defined.lock().unwrap().clone()
    }
}

/// The store's burst block for a `tue 02:00` calendar `schedule` (`None`: a
/// manual-only block), through the production reader.
fn burst_store(schedule: Option<Value>) -> crate::fleet_burst::Defined {
    let mut doc = crate::fleet_store::test_support::sample_compiled();
    doc["burst"] = json!({"overlay": {}, "default_hours": 1, "max_hours": 4});
    if let Some(schedule) = schedule {
        doc["burst"]["schedule"] = schedule;
    }
    let doc = crate::fleet_store::compiled::parse(&doc.to_string()).unwrap();
    crate::fleet_burst::Defined::Yes(
        crate::fleet_store::burst::from_compiled(&doc)
            .unwrap()
            .unwrap(),
    )
}

/// A captain over a fresh ledger whose store is `store`, read once at start
/// as `fleet-dispatch serve` does, and its maintenance loop: sweeps every
/// 10 ms, reloads every 20 ms.
fn burst_captain(tmp: &std::path::Path, store: &Arc<CountedStore>) -> tokio::task::JoinHandle<()> {
    use crate::fleet_burst::{scheduler::Scheduler, Ledger};
    let scheduler = Scheduler::new(
        crate::fleet_captain::resolve_gate(Some("node-a"), "node-a"),
        Ledger::new(tmp.join("fleet-burst")),
        Arc::clone(store) as Arc<dyn crate::fleet_burst::scheduler::DefinitionSource>,
        None,
    );
    scheduler.reload();
    let s = Arc::new(
        Server::new(
            identity("node-a"),
            Arc::new(ManualClock::default()),
            roster(),
            Policy::default(),
            "epoch-test".into(),
        )
        .with_burst_scheduler(scheduler),
    );
    spawn_maintenance(
        s,
        Arc::new(super::super::roster::StaticRoster(roster())),
        Options {
            sweep_interval: Duration::from_millis(10),
            roster_reload: Duration::from_millis(20),
            ..Options::default()
        },
    )
}

/// Tuesday 2026-12-22 at `hh:mm` UTC, as the pinned wall clock's seconds.
fn tuesday_at(hours: i64, minutes: i64) -> u64 {
    u64::try_from(
        chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 12, 22, 0, 0, 0)
            .unwrap()
            .timestamp()
            + hours * 3600
            + minutes * 60,
    )
    .unwrap()
}

/// The burst events the ledger under `tmp` holds.
fn burst_events(tmp: &std::path::Path) -> Vec<crate::fleet_burst::Event> {
    crate::fleet_burst::Ledger::new(tmp.join("fleet-burst"))
        .history()
        .unwrap_or_default()
        .iter()
        .map(|r| r.event)
        .collect()
}

/// #17559 review: the running captain re-reads the burst definition on every
/// reload tick, not once. A calendar added to the store after start reaches
/// the sweep and starts its occurrence.
#[tokio::test]
async fn the_running_captain_rereads_the_burst_definition_on_every_reload() {
    use crate::fleet_burst::Event;
    let pin = crate::api_keys_pool::bad_marks::test_clock::pin(tuesday_at(1, 0));
    let tmp = tempfile::tempdir().unwrap();
    let store = CountedStore::new(burst_store(None));
    let maintenance = burst_captain(tmp.path(), &store);
    // Many reload ticks, many reads (one at start, then one per tick).
    store.reloaded(8).await;
    assert!(store.loads() >= 9, "{} reads", store.loads());
    // The operator adds a calendar; the next reload carries it to the sweep.
    store.set(burst_store(Some(json!({"weekly": "tue 02:00", "hours": 1}))));
    store.reloaded(2).await;
    pin.set(tuesday_at(2, 10));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !burst_events(tmp.path()).contains(&Event::Started) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the added calendar starts its occurrence");
    maintenance.abort();
    let _ = maintenance.await;
}

/// #17559 review: a calendar removed from the store, made malformed, or
/// unreadable while the captain runs starts nothing from the next reload on
/// (fail closed), though it was valid when the captain started.
#[tokio::test]
async fn a_calendar_removed_or_broken_mid_run_starts_nothing() {
    use crate::fleet_burst::{Defined, Event};
    for unusable in [
        burst_store(None),
        Defined::No,
        Defined::Invalid("`burst.schedule.weekly` is missing".into()),
        Defined::Unreadable("cannot read the fleet store: no cache".into()),
    ] {
        let pin = crate::api_keys_pool::bad_marks::test_clock::pin(tuesday_at(1, 0));
        let tmp = tempfile::tempdir().unwrap();
        let store =
            CountedStore::new(burst_store(Some(json!({"weekly": "tue 02:00", "hours": 1}))));
        let maintenance = burst_captain(tmp.path(), &store);
        // Running on the calendar it read at start; before the occurrence
        // only last week's missed window is decided.
        store.reloaded(2).await;
        assert!(!burst_events(tmp.path()).contains(&Event::Started));
        store.set(unusable.clone());
        store.reloaded(2).await;
        // The occurrence falls due; many sweeps pass.
        pin.set(tuesday_at(2, 10));
        tokio::time::sleep(Duration::from_millis(200)).await;
        maintenance.abort();
        let _ = maintenance.await;
        assert!(
            !burst_events(tmp.path()).contains(&Event::Started),
            "{unusable:?} must start nothing: {:?}",
            burst_events(tmp.path())
        );
    }
}

/// #17558: every answer says whether a burst is running on the captain. Two
/// workers both hear of one by their next heartbeat — neither has a claim
/// for any target — and both hear of its end by the next one; a claim and a
/// work request say it too; and a captain built without a publisher, or with
/// none running, omits the field, which is the shape an older captain gave.
#[tokio::test]
async fn every_answer_carries_the_captains_burst_state() {
    use crate::fleet_burst::publish::Publisher;
    use crate::fleet_burst::{Event, Ledger, Request};
    use crate::fleet_store::burst::Definition;
    use crate::fleet_store::fetch::{self as store_fetch, Policy as StorePolicy};
    use crate::fleet_store::test_support::{location, sample_compiled, FakeForge};
    use crate::fleet_store::FLEET_JSON_PATH;

    let tmp = tempfile::tempdir().unwrap();
    let mut doc = sample_compiled();
    doc["burst"] = json!({"overlay": {"autonomous": {"modelFallback": {"enabled": true}}},
        "default_hours": 1, "max_hours": 4});
    let files = std::collections::BTreeMap::from([(
        FLEET_JSON_PATH.to_string(),
        serde_json::to_string_pretty(&doc).unwrap(),
    )]);
    let forge = FakeForge::new(files);
    let cache = tmp.path().join("cache");
    store_fetch::load(&forge, &cache, &location(), StorePolicy::AllowStale, Utc::now()).unwrap();
    let ledger =
        Ledger::new(crate::fleet_burst::ledger_dir(&tmp.path().join("loom"), &location()).unwrap());
    let publisher = Arc::new(Publisher::new(ledger.clone(), cache, location()));

    let clock = Arc::new(ManualClock::default());
    let s = Arc::new(
        Server::new(
            identity("node-a"),
            clock.clone() as Arc<dyn Clock>,
            roster(),
            Policy::default(),
            "epoch-test".into(),
        )
        .with_burst({
            let publisher = Arc::clone(&publisher);
            Arc::new(move || publisher.current(chrono::Utc::now()))
        }),
    );
    clock.set(91);
    let addr = listen(Arc::clone(&s)).await;

    // Loopback resolves to node-a, so B's calls go through the table as it
    // would answer B over HTTP.
    let heartbeat = |s: &Arc<Server<StaticIdentity>>, host: &str| {
        let (reply, _) =
            s.handle(host, "/v1/heartbeat", hb_body(host, json!([]), 4).to_string().as_bytes());
        assert_eq!(reply.status, 200, "{}", reply.body);
        serde_json::from_str::<Value>(&reply.body).unwrap()
    };

    // Nothing running: the field is absent, as an older captain's answer.
    for host in [A, B] {
        let hb = heartbeat(&s, host);
        assert!(hb.get("burst").is_none(), "{hb}");
    }

    let request = Request::new("alice", "manual", "use the weekly quota").unwrap();
    let started = Utc::now();
    let decision = ledger
        .on(
            &Definition {
                overlay: json!({}),
                default_length: chrono::Duration::hours(1),
                max_length: chrono::Duration::hours(4),
                schedule: None,
            },
            &request,
            None,
            started,
        )
        .unwrap();
    let interval = decision.status.interval.unwrap();
    let expected = json!({
        "interval": interval.id,
        "until": interval.until,
        "overlay": {"autonomous": {"modelFallback": {"enabled": true}}}
    });

    // Both workers learn of it by their next heartbeat, and it rides a claim
    // and a work request too.
    for host in [A, B] {
        let hb = heartbeat(&s, host);
        assert_eq!(hb["burst"], expected, "{host}");
    }
    let (status, grant) = post(addr, "/v1/claim", &claim_body(A, 7, "builder")).await;
    assert_eq!(status, 200);
    assert_eq!(grant["granted"], json!(true));
    assert_eq!(grant["burst"], expected);
    let (reply, _) = s.handle(B, "/v1/claim", claim_body(B, 7, "builder").to_string().as_bytes());
    assert_eq!(reply.status, 200);
    let refused: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(refused["granted"], json!(false));
    assert_eq!(refused["burst"], expected, "a refusal is an answer too");
    let next = ask_next(&s, B, 1, &["builder"]);
    assert_eq!(next["assignments"], json!([]));
    assert_eq!(next["burst"], expected);

    // A manual stop: both are back to baseline by their next heartbeat.
    ledger.off(&request, started).unwrap();
    assert_eq!(ledger.history().unwrap().last().unwrap().event, Event::Stopped);
    for host in [A, B] {
        let hb = heartbeat(&s, host);
        assert!(hb.get("burst").is_none(), "{host}: {hb}");
    }
    let (_, grant) = post(addr, "/v1/claim", &claim_body(A, 8, "builder")).await;
    assert!(grant.get("burst").is_none(), "{grant}");
}

/// A captain built without a burst publisher never says there is one.
#[tokio::test]
async fn a_captain_without_a_publisher_omits_the_burst() {
    let addr = listen(open_server("node-a")).await;
    let (status, hb) = post(addr, "/v1/heartbeat", &hb_body(A, json!([]), 4)).await;
    assert_eq!(status, 200);
    assert_eq!(hb, json!({"server_epoch": "epoch-test", "grace": false}));
}

/// #18047: a reader asks `/v1/held` who the record holds an item for, and
/// gets the row — its host, step, id and state — or an outright `free`; a
/// `claim_lost` hold reads as held for no host. The read changes nothing:
/// the claim it read is still A's to release, and a claim B makes meanwhile
/// is refused `held` as before. The answer carries the epoch, and the span
/// the item and `held` / `free`.
#[tokio::test]
async fn held_reads_the_record_without_changing_it() {
    let s = open_server("node-a");
    let addr = listen(Arc::clone(&s)).await;
    let (_, grant) = post(addr, CLAIM_PATH, &claim_body(A, 7, "judge")).await;
    let id = grant["assignment_id"].as_str().unwrap().to_string();
    let (_, lost) = post(addr, CLAIM_PATH, &claim_body(A, 8, "doctor")).await;
    let lost = lost["assignment_id"].as_str().unwrap().to_string();
    let refuse = json!({"host_id": A, "assignment_id": lost, "reason": "claim_lost"});
    assert_eq!(post(addr, REFUSE_PATH, &refuse).await.0, 200);

    // Over the wire, asked by the other host.
    let (status, answer) =
        post(addr, HELD_PATH, &json!({"host_id": A, "repo": "acme/w", "item": 7})).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(
        answer,
        json!({
            "server_epoch": "epoch-test",
            "held": true,
            "host": A,
            "step": "judge",
            "assignment_id": id,
            "state": "granted",
            "grace": false,
        })
    );
    // A `claim_lost` hold: held, for no host.
    let (_, answer) =
        post(addr, HELD_PATH, &json!({"host_id": A, "repo": "acme/w", "item": 8})).await;
    assert_eq!(
        answer,
        json!({
            "server_epoch": "epoch-test",
            "held": true,
            "step": "doctor",
            "assignment_id": lost,
            "state": "held",
            "grace": false,
        })
    );
    // Nobody holds it: an outright free, with no row fields at all.
    let (status, answer) =
        post(addr, HELD_PATH, &json!({"host_id": A, "repo": "acme/w", "item": 9})).await;
    assert_eq!(
        (status, answer),
        (200, json!({"server_epoch": "epoch-test", "held": false, "grace": false}))
    );
    // Another repo's item 7 is another item.
    let (_, answer) =
        post(addr, HELD_PATH, &json!({"host_id": A, "repo": "other/r", "item": 7})).await;
    assert_eq!(answer["held"], json!(false));

    // The span carries the item and the read's result.
    let (reply, call) =
        s.handle(B, HELD_PATH, br#"{"host_id":"worker-b","repo":"acme/w","item":7}"#);
    assert_eq!(reply.status, 200);
    assert_eq!((call.result, call.reason.as_deref()), ("ok", Some("held")));
    assert_eq!(call.item, Some(("acme/w".to_string(), 7, "judge".to_string())));
    assert_eq!(call.held_by.as_deref(), Some(A));
    let (_, call) = s.handle(B, HELD_PATH, br#"{"host_id":"worker-b","repo":"acme/w","item":9}"#);
    assert_eq!((call.result, call.reason.as_deref()), ("ok", Some("free")));

    // The read changed nothing: the grant is still A's, and still holds B off.
    let (reply, _) = s.handle(B, CLAIM_PATH, claim_body(B, 7, "judge").to_string().as_bytes());
    let refusal: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(refusal["granted"], json!(false));
    assert_eq!(refusal["reason"], json!("held"));
    let release = json!({"host_id": A, "assignment_id": id, "outcome": "verdict"});
    let (_, ack) = post(addr, RELEASE_PATH, &release).await;
    assert_eq!(ack["known"], json!(true));
    let (_, answer) =
        post(addr, HELD_PATH, &json!({"host_id": A, "repo": "acme/w", "item": 7})).await;
    assert_eq!(answer["held"], json!(false));
}

/// #18047: the read is a roster host's, for its own `host_id`, with a
/// well-formed body — `403`, `400` as every route — and during the grace
/// window it answers, saying the table may still be rebuilding.
#[tokio::test]
async fn held_is_identity_checked_and_answers_during_grace() {
    let s = open_server("node-a");
    let addr = listen(Arc::clone(&s)).await;
    // A body naming another host.
    let (status, reply) =
        post(addr, HELD_PATH, &json!({"host_id": B, "repo": "acme/w", "item": 1})).await;
    assert_eq!(status, 403);
    assert_eq!(reply["server_epoch"], json!("epoch-test"));
    // Malformed, or no repository named.
    for body in [
        String::from("{}"),
        r#"{"host_id":"worker-a","repo":"","item":1}"#.to_string(),
    ] {
        let (status, reply) = raw(
            addr,
            format!("POST {HELD_PATH} HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len()),
        )
        .await;
        assert_eq!(status, 400, "{body}");
        assert!(
            reply["error"].as_str().unwrap().contains("malformed")
                || reply["error"].as_str().unwrap().contains("repo")
        );
    }

    // In the grace window: the answer comes, and says so. A row a heartbeat
    // already rebuilt stands, with the flag.
    let clock = Arc::new(ManualClock::default());
    let fresh = server(identity("node-a"), Arc::clone(&clock));
    let addr = listen(Arc::clone(&fresh)).await;
    let (status, answer) =
        post(addr, HELD_PATH, &json!({"host_id": A, "repo": "acme/w", "item": 5})).await;
    assert_eq!(
        (status, answer),
        (200, json!({"server_epoch": "epoch-test", "held": false, "grace": true}))
    );
    let live = json!([{"repo": "acme/w", "item": 5, "step": "judge", "assignment_id": "a-old"}]);
    assert_eq!(post(addr, HEARTBEAT_PATH, &hb_body(A, live, 3)).await.0, 200);
    let (_, answer) =
        post(addr, HELD_PATH, &json!({"host_id": A, "repo": "acme/w", "item": 5})).await;
    assert_eq!(answer["held"], json!(true));
    assert_eq!((answer["host"].as_str(), answer["state"].as_str()), (Some(A), Some("live")));
    assert_eq!(answer["grace"], json!(true), "B itself has not heartbeated");
    // Past the window: a free is final.
    clock.set(91);
    let (_, answer) =
        post(addr, HELD_PATH, &json!({"host_id": A, "repo": "acme/w", "item": 6})).await;
    assert_eq!(answer, json!({"server_epoch": "epoch-test", "held": false, "grace": false}));
}

/// #18047: the no-verdict ledger's routes: a pass is recorded once, read by
/// another worker from a restarted captain still in its grace window, and
/// cleared. Identity and fields are checked as on every route.
#[tokio::test]
async fn no_verdict_passes_outlive_the_captain_that_recorded_them() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("passes.jsonl");
    let start = |node: &str| {
        let clock = Arc::new(ManualClock::default());
        let s = Server::new(identity(node), clock, roster(), Policy::default(), "e".into());
        Arc::new(s.with_no_verdicts(no_verdict::Ledger::open(&file).unwrap()))
    };
    let head = "ABCDEF0123";
    let pass = json!({"host_id": A, "repo": "acme/w", "item": 7, "head": head,
        "labels": "review-requested", "lease_host": "host-1", "sweep": "s1", "lease": 9});
    let with = |key: &str, value: Value| {
        let mut body = pass.clone();
        body[key] = value;
        body
    };
    let addr = listen(start("node-a")).await;
    let (status, ack) = post(addr, NO_VERDICT_PATH, &pass).await;
    assert_eq!((status, &ack["known"]), (200, &json!(false)), "{ack}");
    let (_, ack) = post(addr, NO_VERDICT_PATH, &pass).await;
    assert_eq!(ack["known"], json!(true));
    for (bad, status) in [
        (with("host_id", json!(B)), 403),
        (with("repo", json!("")), 400),
        (with("head", json!("main")), 400),
        (with("sweep", json!("")), 400),
        (with("labels", json!("x".repeat(MAX_LABELS_LEN + 1))), 400),
        (json!({}), 400),
    ] {
        assert_eq!(post(addr, NO_VERDICT_PATH, &bad).await.0, status, "{bad}");
    }

    let addr = listen(start("node-b")).await;
    let at = json!({"host_id": B, "repo": "acme/w", "item": 7, "head": head.to_lowercase()});
    let (status, read) = post(addr, NO_VERDICT_READ_PATH, &at).await;
    assert_eq!(status, 200);
    let passes = read["passes"].as_array().unwrap();
    assert_eq!(passes.len(), 1, "{read}");
    assert_eq!(passes[0]["sweep"], json!("s1"));
    assert_eq!(passes[0]["head"], json!("abcdef0123"));
    let (_, cleared) = post(addr, NO_VERDICT_CLEAR_PATH, &at).await;
    assert_eq!(cleared["cleared"], json!(1));
    let (_, read) = post(addr, NO_VERDICT_READ_PATH, &at).await;
    assert_eq!(read["passes"], json!([]));

    // No ledger is not an empty one.
    let addr = listen(open_server("node-b")).await;
    assert_eq!(post(addr, NO_VERDICT_READ_PATH, &at).await.0, 503);
}
