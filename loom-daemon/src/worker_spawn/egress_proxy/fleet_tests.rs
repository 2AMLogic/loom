//! The egress proxy's half of the fleet's API-key exchange (#16597), through
//! the real listener: a refusal the proxy marks is published and the next host
//! skips the key; a request the provider admits afterwards releases the mark
//! and the fleet's hold with it — while one it admitted *before* the refusal
//! proves nothing.
//!
//! On the wall clock, unlike `api_keys_pool::fleet_tests`: the proxy writes
//! its mark on a blocking thread, which no test can pin. Evidence is whole
//! seconds, so a success must land in a later second than the refusal it
//! outranks ([`past`]).

use super::registry::{Record, Registry};
use super::wait_for;
use super::{server, HeaderStyle, Placeholder, Upstream};
use crate::api_keys_pool::bad_marks;
use crate::api_keys_pool::fleet::{Captain, Link, Site};
use crate::api_keys_pool::registry::add;
use crate::api_keys_pool::select::select_api_key_in;
use crate::fleet_dispatch::key_marks::Exchange;
use crate::fleet_dispatch::proto::{KeyMarksRequest, KEY_MARKS_PATH, KEY_MARKS_READ_PATH};
use crate::fleet_dispatch::test_server::TestServer;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;

const PROVIDER: &str = "zai";
const ENV: &str = "ZAI_API_KEY";
const CLASS: &str = "glm-5.3-flash";
const RATE_LIMITED: &str =
    "{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"rate limited\"}}";
const OK: &str = "{\"type\":\"message\",\"role\":\"assistant\"}";

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A captain on loopback: the real exchange (#16596), served over the real
/// client calls, on the wall clock.
struct TestCaptain {
    server: TestServer,
}

impl TestCaptain {
    fn start() -> Self {
        let exchange = Mutex::new(Exchange::new());
        let server = TestServer::start(move |path, body| {
            let mut exchange = exchange.lock().unwrap();
            match path {
                KEY_MARKS_PATH => {
                    let request: KeyMarksRequest = serde_json::from_value(body.clone()).unwrap();
                    match exchange.report(
                        &request.host_id,
                        &request.observations,
                        now(),
                        &|_, _| true,
                    ) {
                        Ok(outcome) => (
                            200,
                            json!({
                                "server_epoch": "test",
                                "accepted": outcome.accepted,
                                "discarded": outcome.discarded,
                            }),
                        ),
                        Err(rejection) => {
                            (400, json!({"server_epoch": "test", "error": rejection.message()}))
                        }
                    }
                }
                KEY_MARKS_READ_PATH => {
                    (200, json!({"server_epoch": "test", "observations": exchange.snapshot(now())}))
                }
                _ => (404, json!({"server_epoch": "test", "error": "not found"})),
            }
        });
        Self { server }
    }

    fn client(&self, host: &str) -> Captain {
        Captain {
            url: self.server.url(),
            host_id: host.to_string(),
        }
    }

    fn reports(&self) -> Vec<Value> {
        self.server.requests_to(KEY_MARKS_PATH)
    }

    fn reported(&self, n: usize) -> Vec<Value> {
        self.server.wait_for(KEY_MARKS_PATH, n)
    }
}

/// A host in fleet mode whose shared pool carries `accounts`.
fn host(captain: &TestCaptain, name: &str, accounts: &[&str]) -> (tempfile::TempDir, Site) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("api-keys");
    for account in accounts {
        add(&root, PROVIDER, account, ENV, "fake-key-not-a-real-credential", false).unwrap();
    }
    let site = Site {
        workspace: dir.path().to_path_buf(),
        root,
        link: Link::Shared(Some(captain.client(name))),
    };
    (dir, site)
}

/// The account `site`'s host selects for `class`, with the rotation cursor
/// rewound: `alpha` unless it is withheld, then `beta`.
fn chosen(site: &Site, class: Option<&str>) -> String {
    std::fs::write(site.root.join(PROVIDER).join(".rotation_cursor"), "0").unwrap();
    select_api_key_in(site, PROVIDER, Some(ENV), class, None)
        .unwrap()
        .name
}

fn refused(site: &Site, class: Option<&str>) -> String {
    select_api_key_in(site, PROVIDER, Some(ENV), class, None)
        .unwrap_err()
        .to_string()
}

fn active(site: &Site, account: &str, class: Option<&str>) -> Option<bad_marks::BadMark> {
    bad_marks::active_mark_for_class(&site.root, PROVIDER, account, class, bad_marks::epoch_now())
        .unwrap()
}

/// A proxy in front of `upstream`, with one live launch on `account`.
async fn start_proxy(
    site: &Site,
    upstream: &str,
    account: &str,
    class: Option<&str>,
) -> (std::net::SocketAddr, Placeholder) {
    let registry = Registry::new();
    let placeholder = Placeholder::generate();
    let record = Record::new(
        "launch-16597",
        PROVIDER,
        Upstream::parse(&format!("http://{upstream}")).unwrap(),
        HeaderStyle::AuthorizationBearer,
        "fake-key-not-a-real-credential",
    )
    .with_pool_account(site.clone(), account, class.map(str::to_string));
    registry.insert(&placeholder, record);
    let bound = server::Bound::bind(std::net::Ipv4Addr::LOCALHOST.into()).unwrap();
    let addr = bound.addr();
    let listener = bound.into_tokio().unwrap();
    tokio::spawn(server::serve(listener, registry.clone()));
    (addr, placeholder)
}

async fn send(addr: std::net::SocketAddr, placeholder: &str) -> String {
    send_request(addr, placeholder, "/v1/messages", CLASS).await
}

async fn send_request(
    addr: std::net::SocketAddr,
    placeholder: &str,
    path: &str,
    model: &str,
) -> String {
    let body = json!({"model": model}).to_string();
    super::tests::raw_request(
        addr,
        &format!(
            "POST {path} HTTP/1.1\r\nhost: {addr}\r\nauthorization: Bearer {placeholder}\r\n\
             content-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        ),
    )
    .await
}

/// Wait until the wall clock is past `second`.
async fn past(second: u64) {
    while now() <= second {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Read a client's complete request so the fake upstream can reply.
async fn read_request(stream: &mut tokio::net::TcpStream) {
    use crate::http1_frame::{self, Head, MissingLength};

    let (head, leftover) = http1_frame::read_head(stream, 4096).await.unwrap();
    http1_frame::read_body(
        stream,
        &Head::parse(&head).unwrap(),
        leftover,
        4096,
        MissingLength::Empty,
    )
    .await
    .unwrap();
}

/// A fake provider on loopback that answers each request with the next
/// `(status, body)` of `script`, repeating the last. Returns `host:port`.
async fn scripted_upstream(script: Vec<(u16, &'static str)>) -> String {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let script = Arc::new(script);
    let served = Arc::new(AtomicUsize::new(0));
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                continue;
            };
            let (script, served) = (Arc::clone(&script), Arc::clone(&served));
            tokio::spawn(async move {
                read_request(&mut stream).await;
                let index = served.fetch_add(1, Ordering::SeqCst).min(script.len() - 1);
                let (status, body) = script[index];
                let _ = stream
                    .write_all(
                        format!(
                            "HTTP/1.1 {status} \r\ncontent-length: {}\r\nconnection: close\r\n\r\n\
                             {body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
                let _ = stream.shutdown().await;
            });
        }
    });
    addr.to_string()
}

/// A 429 on a pool-selected launch is published from the proxy — the instant
/// the provider answered, before the child exits — and the next host skips
/// the key for that class only. A weekly refusal at the proxy is published
/// account-wide and covers every class.
#[tokio::test]
async fn a_refusal_the_proxy_marks_is_published_and_the_next_host_skips_the_key() {
    let captain = TestCaptain::start();
    let (_a, a) = host(&captain, "host-a", &["alpha", "beta"]);
    let (_b, b) = host(&captain, "host-b", &["alpha", "beta"]);
    let upstream = scripted_upstream(vec![(429, RATE_LIMITED)]).await;
    let (addr, placeholder) = start_proxy(&a, &upstream, "alpha", Some(CLASS)).await;

    assert!(send(addr, placeholder.as_str())
        .await
        .starts_with("HTTP/1.1 429"));

    let reports = captain.reported(1);
    assert_eq!(reports[0]["host_id"], "host-a");
    let observation = &reports[0]["observations"][0];
    assert_eq!(observation["provider"], PROVIDER);
    assert_eq!(observation["account"], "alpha");
    assert_eq!(observation["kind"], "rate_limited");
    assert_eq!(observation["model_class"], CLASS);
    let observed_at = observation["observed_at"].as_u64().unwrap();
    let deadline = observation["resets_at"].as_u64().unwrap();
    assert!((24..=36).contains(&(deadline - observed_at)), "{observation}");
    assert_eq!(active(&a, "alpha", Some(CLASS)).unwrap().resets_at, Some(deadline));
    assert_eq!(
        observation.as_object().unwrap().len(),
        6,
        "nothing but the mark's own facts: {observation}"
    );
    assert!(!observation.to_string().contains("fake-key"), "{observation}");

    // The next host skips the key for that class and still launches another.
    assert_eq!(chosen(&b, Some(CLASS)), "beta");
    assert_eq!(chosen(&b, Some("glm-5.4")), "alpha");
    // The marking host enforces its own mark, stamped with the same instant.
    assert_eq!(chosen(&a, Some(CLASS)), "beta");
    assert_eq!(
        active(&a, "alpha", Some(CLASS)).map(|mark| mark.observed_at),
        Some(Some(observed_at))
    );
    assert_eq!(captain.reports().len(), 1, "a selection publishes nothing");

    // A weekly refusal is the account's, at the proxy as in the log.
    let upstream = scripted_upstream(vec![(
        429,
        crate::api_keys_pool::classify::CAPTURED_ZAI_WEEKLY_LIMIT_EVENT,
    )])
    .await;
    let (_c, c) = host(&captain, "host-c", &["alpha", "beta"]);
    let (addr, placeholder) = start_proxy(&c, &upstream, "alpha", Some(CLASS)).await;
    assert!(send(addr, placeholder.as_str())
        .await
        .starts_with("HTTP/1.1 429"));
    let reports = captain.reported(2);
    let observation = &reports[1]["observations"][0];
    assert_eq!(observation["kind"], "exhausted");
    assert!(observation.get("model_class").is_none(), "{observation}");
    assert!(observation["resets_at"].as_u64().unwrap() > now());
    assert_eq!(chosen(&b, Some("glm-5.4")), "beta", "an account-wide hold covers every class");
}

#[tokio::test]
async fn zai_proxied_weekly_limit_keeps_its_retry_after_on_log_replay() {
    use crate::api_keys_pool::ingest::ingest_launch_log_in;
    const BODY: &str = r#"{"error":{"code":"1310","message":"Weekly/Monthly Limit Exhausted."}}"#;
    let captain = TestCaptain::start();
    let (_dir, site) = host(&captain, "host-a", &["alpha"]);
    let (upstream, _) =
        super::tests::fake_upstream_with(429, &[("Retry-After", "120")], BODY).await;
    let (addr, key) = start_proxy(&site, &upstream, "alpha", Some(CLASS)).await;
    assert!(send(addr, key.as_str()).await.starts_with("HTTP/1.1 429"));
    captain.reported(1);
    let mark = active(&site, "alpha", Some("another-model")).unwrap();
    let at = mark.observed_at.unwrap();
    assert_eq!(mark.resets_at, Some(at + 120));
    let mut launch = json!({"credentialSource":"pool", "credentialProvider":PROVIDER,
        "credentialAccount":"alpha", "model":CLASS, "launchId":"launch-16597"});
    for has_proxy_flag in [false, true] {
        if has_proxy_flag {
            launch["credentialProxied"] = true.into();
        }
        let log = format!("# LOOM_LAUNCH {launch}\n{BODY}\n# LOOM_EGRESS_USAGE launch=launch-16597 provider=zai account=alpha bad_marked=true bad_marked_at={at}\n");
        assert_eq!(
            ingest_launch_log_in(&site, &log, "", Some(1), None)
                .unwrap()
                .mark
                .as_ref(),
            Some(&mark)
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn zai_proxy_commits_a_refusal_when_the_receipt_directory_is_read_only() {
    use crate::api_keys_pool::ingest::ingest_launch_log_in;
    use std::os::unix::fs::PermissionsExt;

    let captain = TestCaptain::start();
    let (_a, site) = host(&captain, "host-a", &["alpha", "beta"]);
    let (_b, peer) = host(&captain, "host-b", &["alpha", "beta"]);
    let receipts = site.root.join(PROVIDER).join(".proxy-responses");
    std::fs::create_dir(&receipts).unwrap();
    std::fs::set_permissions(&receipts, std::fs::Permissions::from_mode(0o500)).unwrap();
    let (upstream, _) =
        super::tests::fake_upstream_with(429, &[("Retry-After", "1800")], RATE_LIMITED).await;
    let (addr, key) = start_proxy(&site, &upstream, "alpha", Some(CLASS)).await;
    assert!(send(addr, key.as_str()).await.starts_with("HTTP/1.1 429"));
    // Restore permissions for fixture cleanup after the proxy has handled the response.
    let mark = wait_for(|| active(&site, "alpha", Some(CLASS))).await;
    std::fs::set_permissions(&receipts, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(mark.resets_at, Some(mark.observed_at.unwrap() + 1800));
    let launch = json!({"credentialSource":"pool", "credentialProvider":PROVIDER,
        "credentialAccount":"alpha", "credentialProxied":true, "model":CLASS,
        "launchId":"launch-16597"});
    let log = format!("# LOOM_LAUNCH {launch}\n{RATE_LIMITED}\nRetry-After: 1800\n");
    assert_eq!(
        ingest_launch_log_in(&site, &log, "", Some(1), None)
            .unwrap()
            .mark,
        Some(mark)
    );
    assert_eq!(captain.reported(1).len(), 1);
    assert_eq!(std::fs::read_dir(receipts).unwrap().count(), 0);
    assert_eq!(chosen(&site, Some(CLASS)), "beta");
    assert_eq!(chosen(&peer, Some(CLASS)), "beta");
}

#[cfg(unix)]
#[tokio::test]
async fn review_zai_proxy_forwards_a_directly_committed_refusal_before_fleet_publication() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;

    let (unblock, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let slow = TestServer::start(move |path, _| {
        assert_eq!(path, KEY_MARKS_PATH);
        let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(5));
        (200, json!({"server_epoch":"test","accepted":1,"discarded":0}))
    });
    let captain = TestCaptain::start();
    let (_dir, mut site) = host(&captain, "host-a", &["alpha"]);
    site.link = Link::Shared(Some(Captain {
        url: slow.url(),
        host_id: "host-a".into(),
    }));
    let receipts = site.root.join(PROVIDER).join(".proxy-responses");
    std::fs::create_dir(&receipts).unwrap();
    std::fs::set_permissions(&receipts, std::fs::Permissions::from_mode(0o500)).unwrap();
    let (upstream, _) =
        super::tests::fake_upstream_with(429, &[("Retry-After", "1800")], RATE_LIMITED).await;
    let (addr, key) = start_proxy(&site, &upstream, "alpha", Some(CLASS)).await;

    let reply = tokio::time::timeout(Duration::from_millis(1500), send(addr, key.as_str())).await;
    let mark = active(&site, "alpha", Some(CLASS));
    std::fs::set_permissions(&receipts, std::fs::Permissions::from_mode(0o700)).unwrap();
    unblock.send(()).unwrap();
    assert!(reply
        .expect("proxy waited for the captain")
        .starts_with("HTTP/1.1 429"));
    let mark = mark.expect("the fallback must commit locally before replying");
    assert_eq!(mark.resets_at, Some(mark.observed_at.unwrap() + 1800));
    wait_for(|| (!slow.requests_to(KEY_MARKS_PATH).is_empty()).then_some(())).await;
}

/// A 2xx the proxy sees after its own refusal releases the mark — the harness
/// retried and the provider took it — and the fleet's hold with it.
#[tokio::test]
async fn a_request_admitted_after_the_refusal_releases_the_mark_and_the_fleets_hold() {
    let captain = TestCaptain::start();
    let (_a, a) = host(&captain, "host-a", &["alpha", "beta"]);
    let (_b, b) = host(&captain, "host-b", &["alpha"]);
    let upstream = scripted_upstream(vec![(429, RATE_LIMITED), (200, OK)]).await;
    let (addr, placeholder) = start_proxy(&a, &upstream, "alpha", Some(CLASS)).await;

    assert!(send(addr, placeholder.as_str())
        .await
        .starts_with("HTTP/1.1 429"));
    let reports = captain.reported(1);
    let refusal = reports[0]["observations"][0]["observed_at"]
        .as_u64()
        .unwrap();
    assert!(active(&a, "alpha", Some(CLASS)).is_some());
    assert!(refused(&b, Some(CLASS)).contains("fleet observation from host-a"));

    // The same launch's next request is admitted, in a later second.
    past(refusal).await;
    assert!(send(addr, placeholder.as_str())
        .await
        .starts_with("HTTP/1.1 200"));

    let reports = captain.reported(2);
    assert_eq!(reports[1]["host_id"], "host-a");
    let observations = reports[1]["observations"].as_array().unwrap().clone();
    let classes: Vec<Option<&str>> = observations
        .iter()
        .map(|o| o["model_class"].as_str())
        .collect();
    assert_eq!(
        classes,
        vec![None, Some(CLASS)],
        "the success speaks for its class and the account"
    );
    assert!(observations
        .iter()
        .all(|o| o["kind"] == "recovered" && o.get("resets_at").is_none()));
    assert!(active(&a, "alpha", Some(CLASS)).is_none(), "released on the marking host");
    assert_eq!(chosen(&b, Some(CLASS)), "alpha", "and on the fleet");
    assert!(
        a.root
            .join(PROVIDER)
            .join(".released_accounts.json")
            .exists(),
        "the release is on record on the marking host"
    );
}

/// A fake provider that admits its first request — answering `200` at once but
/// holding back the last of its body — refuses its second with a 429, and
/// admits every later one in full. Returns its address and the two signals
/// that drive it: the first request's head has been sent, and the release of
/// its body.
async fn staged_upstream() -> (String, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let (admitted, release) =
        (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
    let (task_admitted, task_release, served) =
        (Arc::clone(&admitted), Arc::clone(&release), Arc::new(AtomicUsize::new(0)));
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                continue;
            };
            let (admitted, release, served) =
                (Arc::clone(&task_admitted), Arc::clone(&task_release), Arc::clone(&served));
            tokio::spawn(async move {
                read_request(&mut stream).await;
                match served.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        stream
                            .write_all(
                                format!(
                                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: \
                                     close\r\n\r\n{}",
                                    OK.len(),
                                    &OK[..OK.len() / 2]
                                )
                                .as_bytes(),
                            )
                            .await
                            .unwrap();
                        stream.flush().await.unwrap();
                        admitted.notify_one();
                        release.notified().await;
                        let _ = stream.write_all(&OK.as_bytes()[OK.len() / 2..]).await;
                    }
                    1 => {
                        let _ = stream
                            .write_all(
                                format!(
                                    "HTTP/1.1 429 \r\ncontent-length: {}\r\nconnection: \
                                     close\r\n\r\n{RATE_LIMITED}",
                                    RATE_LIMITED.len()
                                )
                                .as_bytes(),
                            )
                            .await;
                    }
                    _ => {
                        let _ = stream
                            .write_all(
                                format!(
                                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: \
                                     close\r\n\r\n{OK}",
                                    OK.len()
                                )
                                .as_bytes(),
                            )
                            .await;
                    }
                }
                let _ = stream.shutdown().await;
            });
        }
    });
    (addr.to_string(), admitted, release)
}

/// An already-running request: one the provider admitted *before* it refused a
/// later one, finishing after it, releases nothing. Only a request admitted
/// after the refusal does.
#[tokio::test]
async fn a_request_admitted_before_the_refusal_releases_nothing() {
    let captain = TestCaptain::start();
    let (_a, a) = host(&captain, "host-a", &["alpha", "beta"]);
    let (_b, b) = host(&captain, "host-b", &["alpha"]);
    let (upstream, admitted, release) = staged_upstream().await;
    let (addr, placeholder) = start_proxy(&a, &upstream, "alpha", Some(CLASS)).await;

    // Request 1 is admitted and starts streaming.
    let token = placeholder.as_str().to_string();
    let running = tokio::spawn(async move { send(addr, &token).await });
    admitted.notified().await;
    // Request 2 is refused meanwhile: the proxy marks and publishes.
    assert!(send(addr, placeholder.as_str())
        .await
        .starts_with("HTTP/1.1 429"));
    let reports = captain.reported(1);
    let refusal = reports[0]["observations"][0]["observed_at"]
        .as_u64()
        .unwrap();
    assert!(refused(&b, Some(CLASS)).contains("fleet observation from host-a"));

    // Request 1 finishes successfully, after the refusal it was admitted
    // before. It is not recovery evidence.
    past(refusal).await;
    release.notify_one();
    assert!(running.await.unwrap().starts_with("HTTP/1.1 200"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        captain.reports().len(),
        1,
        "a request admitted before the refusal publishes nothing"
    );
    let mark = active(&a, "alpha", Some(CLASS)).expect("the mark stands");
    assert_eq!(mark.observed_at, Some(refusal));
    assert!(select_api_key_in(&b, PROVIDER, Some(ENV), Some(CLASS), None).is_err());

    // Request 3 is admitted after the refusal: that is recovery.
    assert!(send(addr, placeholder.as_str())
        .await
        .starts_with("HTTP/1.1 200"));
    let reports = captain.reported(2);
    assert_eq!(reports[1]["observations"][0]["kind"], "recovered");
    assert!(active(&a, "alpha", Some(CLASS)).is_none());
    assert_eq!(chosen(&b, Some(CLASS)), "alpha");
}

#[tokio::test]
async fn a_peers_first_success_releases_the_key_and_a_new_refusal_marks_it_again() {
    let captain = TestCaptain::start();
    let (_a, a) = host(&captain, "host-a", &["alpha", "beta"]);
    let (_b, b) = host(&captain, "host-b", &["alpha", "beta"]);
    let failing = scripted_upstream(vec![(429, RATE_LIMITED)]).await;
    let succeeding = scripted_upstream(vec![(200, OK)]).await;
    let (a_addr, a_token) = start_proxy(&a, &failing, "alpha", Some(CLASS)).await;
    let (b_addr, b_token) = start_proxy(&b, &succeeding, "alpha", Some(CLASS)).await;

    assert!(send(a_addr, a_token.as_str())
        .await
        .starts_with("HTTP/1.1 429"));
    let first = captain.reported(1)[0]["observations"][0]["observed_at"]
        .as_u64()
        .unwrap();
    assert_eq!(chosen(&b, Some(CLASS)), "beta");

    past(first).await;
    assert!(send(b_addr, b_token.as_str())
        .await
        .starts_with("HTTP/1.1 200"));
    let recovered = &captain.reported(2)[1]["observations"][0];
    assert_eq!(recovered["kind"], "recovered");
    assert_eq!(chosen(&a, Some(CLASS)), "alpha");

    past(recovered["observed_at"].as_u64().unwrap()).await;
    assert!(send(a_addr, a_token.as_str())
        .await
        .starts_with("HTTP/1.1 429"));
    let reports = captain.reported(3);
    assert_eq!(reports[2]["observations"][0]["kind"], "rate_limited");
    assert_eq!(chosen(&b, Some(CLASS)), "beta");

    let third = reports[2]["observations"][0]["observed_at"]
        .as_u64()
        .unwrap();
    let deadline = reports[2]["observations"][0]["resets_at"].as_u64().unwrap();
    assert!((48..=72).contains(&(deadline - third)), "{reports:?}");
    assert_eq!(active(&a, "alpha", Some(CLASS)).unwrap().resets_at, Some(deadline));
    past(third).await;
    bad_marks::unmark(&a.root, PROVIDER, "alpha").unwrap();
    past(now()).await;
    assert!(send(a_addr, a_token.as_str())
        .await
        .starts_with("HTTP/1.1 429"));
    let reports = captain.reported(4);
    assert_eq!(reports[3]["observations"][0]["kind"], "rate_limited");
    assert_eq!(chosen(&b, Some(CLASS)), "beta");
}

#[tokio::test]
async fn a_proxy_success_prevents_delayed_refusals_from_restoring_its_model_hold() {
    use crate::api_keys_pool::ingest::ingest_launch_log_in;

    let captain = TestCaptain::start();
    let (_dir, mut site) = host(&captain, "host-a", &["alpha", "beta"]);
    site.link = Link::Shared(None);
    let upstream = scripted_upstream(vec![(200, OK), (429, RATE_LIMITED)]).await;
    let (addr, key) = start_proxy(&site, &upstream, "alpha", Some("configured-model")).await;
    let before_success = now() - 10;
    assert!(send(addr, key.as_str()).await.starts_with("HTTP/1.1 200"));

    wait_for(|| {
        site.root
            .join(PROVIDER)
            .join(".bad_accounts.backoff.json")
            .is_file()
            .then_some(())
    })
    .await;
    let ingest = |id: &str, model: &str, evidence: &str, at| {
        let launch = json!({
            "launchId": id,
            "credentialSource": "pool",
            "credentialProvider": "zai",
            "credentialAccount": "alpha",
            "model": model,
            "runtime": "opencode",
        });
        let log = format!("# LOOM_LAUNCH {launch}\n{evidence}");
        ingest_launch_log_in(&site, &log, "", Some(1), Some(at))
            .unwrap()
            .mark
    };
    let transient = "Error: rate limit reached";
    let directed = format!("{transient}\nRetry-After: 1800");
    assert!(ingest("old-directed", CLASS, &directed, before_success).is_none());
    for age in 0..4 {
        assert!(ingest(&format!("old-{age}"), CLASS, transient, before_success - age).is_none());
    }
    let other = ingest("other-model", "other", &directed, before_success).unwrap();
    assert_eq!(other.resets_at, Some(before_success + 1800));
    assert_eq!(chosen(&site, Some(CLASS)), "alpha");
    assert_eq!(chosen(&site, Some("other")), "beta");

    past(now()).await;
    assert!(send(addr, key.as_str()).await.starts_with("HTTP/1.1 429"));
    let mark = wait_for(|| active(&site, "alpha", Some(CLASS))).await;
    assert!((24..=36).contains(&(mark.resets_at.unwrap() - mark.observed_at.unwrap())));
}

#[tokio::test]
async fn a_retired_proxys_in_flight_success_preserves_the_replacements_hold() {
    let captain = TestCaptain::start();
    let (_dir, site) = host(&captain, "host-a", &["alpha", "beta"]);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let (addr, key) =
        start_proxy(&site, &listener.local_addr().unwrap().to_string(), "alpha", Some(CLASS)).await;
    let running = tokio::spawn(async move { send(addr, key.as_str()).await });
    let (mut stream, _) = listener.accept().await.unwrap();
    read_request(&mut stream).await;

    crate::api_keys_pool::registry::remove(&site.root, PROVIDER, "alpha").unwrap();
    add(&site.root, PROVIDER, "alpha", ENV, "fake-replacement", false).unwrap();
    let generation = crate::api_keys_pool::registry::zai_generation(&site.root, "alpha").unwrap();
    let t = now() - 2;
    bad_marks::observe_zai(
        &site.root,
        "alpha",
        generation,
        Some(CLASS),
        bad_marks::ZaiResponse::Hold {
            at_ms: t * 1000,
            until: t + 1800,
            kind: crate::api_keys_pool::classify::Classification::RateLimited,
            source: crate::api_keys_pool::reset::CooldownSource::ProviderReset,
        },
    )
    .unwrap();
    stream
        .write_all(
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{OK}", OK.len()).as_bytes(),
        )
        .await
        .unwrap();
    stream.shutdown().await.unwrap();
    assert!(running.await.unwrap().starts_with("HTTP/1.1 200"));
    // A new refusal on the replacement must preserve its provider hold.
    bad_marks::observe_zai(
        &site.root,
        "alpha",
        generation,
        Some("other-model"),
        bad_marks::ZaiResponse::Refusal {
            at_ms: bad_marks::epoch_now_ms(),
        },
    )
    .unwrap();
    assert_eq!(active(&site, "alpha", Some(CLASS)).unwrap().resets_at, Some(t + 1800));
    assert_eq!(chosen(&site, Some(CLASS)), "beta");
}

#[tokio::test]
async fn selection_uses_the_installed_mark_until_recovery_commits() {
    let captain = TestCaptain::start();
    let (_dir, site) = host(&captain, "host-a", &["alpha", "beta"]);
    let (failing, _) =
        super::tests::fake_upstream_with(429, &[("Retry-After", "1800")], RATE_LIMITED).await;
    let (addr, key) = start_proxy(&site, &failing, "alpha", Some(CLASS)).await;
    assert!(send(addr, key.as_str()).await.starts_with("HTTP/1.1 429"));
    let refusal = captain.reported(1)[0]["observations"][0]["observed_at"]
        .as_u64()
        .unwrap();
    past(refusal).await;
    let lock = site.root.join(PROVIDER).join(".bad_accounts.lock");
    std::fs::create_dir(&lock).unwrap();
    let success = scripted_upstream(vec![(200, OK)]).await;
    let (addr, key) = start_proxy(&site, &success, "alpha", Some(CLASS)).await;
    assert!(send(addr, key.as_str()).await.starts_with("HTTP/1.1 200"));
    assert_eq!(chosen(&site, Some(CLASS)), "beta");
    std::fs::remove_dir(lock).unwrap();
    captain.reported(2);
    assert_eq!(chosen(&site, Some(CLASS)), "alpha");
}

#[tokio::test]
async fn a_contended_pool_forwards_success_and_orders_the_next_refusals() {
    let captain = TestCaptain::start();
    let (_dir, site) = host(&captain, "host-a", &["alpha", "beta"]);
    let upstream =
        scripted_upstream(vec![(429, RATE_LIMITED), (200, OK), (429, RATE_LIMITED)]).await;
    let (addr, key) = start_proxy(&site, &upstream, "alpha", Some(CLASS)).await;
    assert!(send(addr, key.as_str()).await.starts_with("HTTP/1.1 429"));
    captain.reported(1); // The reply can finish before its writer releases the pool lock.
    let lock = site.root.join(PROVIDER).join(".bad_accounts.lock");
    std::fs::create_dir(&lock).unwrap();
    let reply = tokio::time::timeout(
        Duration::from_secs(2),
        send_request(addr, key.as_str(), "/v1/messages", "healthy-other-model"),
    )
    .await;
    let reply = reply.expect("the full response must reach the client while the pool lock is held");
    assert!(reply.starts_with("HTTP/1.1 200") && reply.contains(OK), "{reply}");
    assert_eq!(chosen(&site, Some(CLASS)), "beta");
    // Another proxy saw a refusal after the 200, but before either writer
    // could acquire the lock. Keep its timestamp distinct from the replay.
    tokio::time::sleep(Duration::from_millis(10)).await;
    let refused_at = bad_marks::epoch_now_ms();
    tokio::time::sleep(Duration::from_millis(10)).await;
    std::fs::remove_dir(lock).unwrap();
    // Use fresh model scopes so the earlier hold cannot mask the new interval.
    bad_marks::observe_zai(
        &site.root,
        "alpha",
        uuid::Uuid::nil(),
        Some("next"),
        bad_marks::ZaiResponse::Refusal { at_ms: refused_at },
    )
    .unwrap();
    let first = wait_for(|| {
        active(&site, "alpha", Some("next"))
            .filter(|m| (24..=36).contains(&(m.resets_at.unwrap() - refused_at / 1000)))
    })
    .await;
    assert!((24..=36).contains(&(first.resets_at.unwrap() - refused_at / 1000)), "{first:?}");
    assert!(send_request(addr, key.as_str(), "/v1/messages", "again")
        .await
        .starts_with("HTTP/1.1 429"));
    let second = wait_for(|| active(&site, "alpha", Some("again"))).await;
    assert!(
        (48..=72).contains(&(second.resets_at.unwrap() - second.marked_at)),
        "{second:?}"
    );
}

#[tokio::test]
async fn durable_refusal_with_retry_after_withholds_only_its_scope_during_contention() {
    let captain = TestCaptain::start();
    let (_dir, site) = host(&captain, "host-a", &["alpha", "beta"]);
    let (upstream, _) =
        super::tests::fake_upstream_with(429, &[("Retry-After", "1800")], RATE_LIMITED).await;
    let (addr, key) = start_proxy(&site, &upstream, "alpha", Some(CLASS)).await;
    let lock = site.root.join(PROVIDER).join(".bad_accounts.lock");
    std::fs::create_dir(&lock).unwrap();
    assert!(send(addr, key.as_str()).await.starts_with("HTTP/1.1 429"));
    assert_eq!(chosen(&site, Some(CLASS)), "beta");
    assert_eq!(chosen(&site, Some("other-model")), "alpha");
    std::fs::remove_dir(lock).unwrap();
    captain.reported(1);
    assert_eq!(chosen(&site, Some(CLASS)), "beta");
}

#[tokio::test]
async fn a_contended_pool_forwards_the_refusal_and_replays_it_once() {
    use crate::api_keys_pool::ingest::ingest_launch_log_in;
    let captain = TestCaptain::start();
    let (_dir, site) = host(&captain, "host-a", &["alpha", "beta"]);
    let upstream = scripted_upstream(vec![(429, RATE_LIMITED)]).await;
    let (addr, key) = start_proxy(&site, &upstream, "alpha", Some(CLASS)).await;
    let lock = site.root.join(PROVIDER).join(".bad_accounts.lock");
    std::fs::create_dir(&lock).unwrap();
    let started = now();
    let reply = tokio::time::timeout(Duration::from_secs(2), send(addr, key.as_str()))
        .await
        .expect("the pool lock must not delay the provider response");
    assert!(reply.starts_with("HTTP/1.1 429") && reply.contains(RATE_LIMITED), "{reply}");
    assert_eq!(
        std::fs::read_dir(site.root.join(PROVIDER).join(".proxy-responses"))
            .unwrap()
            .count(),
        1,
        "the response survives the launcher before the pool writer can take the lock",
    );
    let preview = crate::api_keys_pool::registry::list_provider(&site.root, PROVIDER)
        .unwrap()
        .into_iter()
        .find(|account| account.name == "alpha")
        .unwrap();
    assert!(!preview.selectable());
    let replied_at = now();
    // Past the live writer's five-second timeout. Exit replay is now the
    // only path that can apply the original response.
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(captain.reports().is_empty());
    std::fs::remove_dir(lock).unwrap();
    let log = format!("# LOOM_LAUNCH {{\"credentialSource\":\"pool\",\"credentialProvider\":\"zai\",\"credentialAccount\":\"alpha\",\"credentialProxied\":true,\"model\":\"{CLASS}\",\"runtime\":\"opencode\"}}\n{RATE_LIMITED}");
    let replay = || {
        ingest_launch_log_in(&site, &log, "", Some(1), None)
            .unwrap()
            .mark
            .unwrap()
    };
    let first = replay();
    assert_eq!(
        preview.resets_at, first.resets_at,
        "committing the receipt preserves its jitter"
    );
    captain.reported(1);
    assert!((started..=replied_at).contains(&first.observed_at.unwrap()), "{first:?}");
    assert!((24..=36).contains(&(first.resets_at.unwrap() - first.observed_at.unwrap())));
    assert_eq!(chosen(&site, Some(CLASS)), "beta");
    assert_eq!(chosen(&site, Some("other-model")), "alpha");
    assert_eq!(replay(), first);
    assert!(send(addr, key.as_str()).await.starts_with("HTTP/1.1 429"));
    captain.reported(2);
    let second = replay();
    assert!((48..=72).contains(&(second.resets_at.unwrap() - second.observed_at.unwrap())));
}

#[tokio::test]
async fn a_generation_response_only_marks_or_releases_its_own_model() {
    let captain = TestCaptain::start();
    let (_a, a) = host(&captain, "host-a", &["alpha", "beta"]);
    let (_b, b) = host(&captain, "host-b", &["alpha", "beta"]);
    let upstream =
        scripted_upstream(vec![(429, RATE_LIMITED), (429, RATE_LIMITED), (200, OK)]).await;
    let (addr, token) = start_proxy(&a, &upstream, "alpha", Some("configured-model")).await;
    let generate = "/v1beta/models/gemini-3.5-flash:streamGenerateContent";

    let count = "/v1beta/models/gemini-3.5-flash:countTokens";
    assert!(send_request(addr, token.as_str(), count, "ignored-model")
        .await
        .starts_with("HTTP/1.1 429"));

    assert!(send_request(addr, token.as_str(), generate, "ignored-model")
        .await
        .starts_with("HTTP/1.1 429"));
    let first = &captain.reported(1)[0]["observations"][0];
    assert_eq!(first["model_class"], "gemini-3.5-flash");
    past(first["observed_at"].as_u64().unwrap()).await;
    assert_eq!(chosen(&b, Some("gemini-3.5-flash")), "beta");
    assert_eq!(chosen(&b, Some("configured-model")), "alpha");

    for (path, model) in [
        (count, "gemini-3.5-flash"),
        ("/v1/chat/completions", "another-model"),
    ] {
        assert!(send_request(addr, token.as_str(), path, model)
            .await
            .starts_with("HTTP/1.1 200"));
        assert_eq!(chosen(&a, Some("gemini-3.5-flash")), "beta");
        assert_eq!(captain.reports().len(), 1);
    }

    assert!(send_request(addr, token.as_str(), generate, "ignored-model")
        .await
        .starts_with("HTTP/1.1 200"));
    captain.reported(2);
    assert_eq!(chosen(&b, Some("gemini-3.5-flash")), "alpha");
}

/// The weigh-in of a successful response may ask the captain, which can hang:
/// the harness must have its complete response before that call, not after.
#[tokio::test]
async fn a_captain_that_never_answers_does_not_delay_a_successful_response() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let held = listener.accept().unwrap();
        let _ = accepted_tx.send(());
        std::thread::sleep(Duration::from_secs(6));
        drop(held);
    });

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("api-keys");
    add(&root, PROVIDER, "alpha", ENV, "fake-key-not-a-real-credential", false).unwrap();
    let site = Site {
        workspace: dir.path().to_path_buf(),
        root,
        link: Link::Shared(Some(Captain {
            url,
            host_id: "host-a".to_string(),
        })),
    };
    let upstream = scripted_upstream(vec![(200, OK)]).await;
    let (addr, token) = start_proxy(&site, &upstream, "alpha", Some(CLASS)).await;

    let started = std::time::Instant::now();
    let response = send(addr, token.as_str()).await;
    let elapsed = started.elapsed();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(
        elapsed < crate::fleet_dispatch::client::CALL_TIMEOUT,
        "the response waited {elapsed:?} on the captain"
    );
    // The weigh-in still ran: it reached the captain after the reply.
    accepted_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the success was still weighed against the captain");
}
