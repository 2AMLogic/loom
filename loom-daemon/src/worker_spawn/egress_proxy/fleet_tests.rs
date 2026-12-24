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
    // #16600: a Z.ai key's first plain rate limit backs off 30s nominal,
    // inside its ±20% jitter band.
    let hold = observation["resets_at"].as_u64().unwrap() - observed_at;
    assert!((24..=36).contains(&hold), "first refusal held for {hold}s");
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

/// Wait until `account`'s active hold on [`CLASS`] is `band` seconds long,
/// and return it. The proxy writes its mark on a blocking thread after it has
/// replied, so a hold is read by polling.
async fn hold_within(site: &Site, account: &str, band: std::ops::RangeInclusive<u64>) -> u64 {
    for _ in 0..500 {
        if let Some(mark) = active(site, account, Some(CLASS)) {
            let seconds = mark.resets_at.unwrap() - mark.observed_at.unwrap();
            if band.contains(&seconds) {
                return seconds;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "no hold of {band:?} seconds for {account}: {:?}",
        active(site, account, Some(CLASS))
    );
}

/// #16600: through the real listener, a Z.ai key's plain rate limits back off
/// exponentially — 30s nominal for the first, 60s for the next — and a request
/// the provider then admits starts the ladder over. Two refusals of one launch
/// are two steps even inside one second, and each hold stays inside its jitter
/// band. A per-repo pool, so nothing travels and only the ladder is observed.
#[tokio::test]
async fn a_zai_key_backs_off_at_the_proxy_and_an_admitted_request_starts_it_over() {
    let dir = tempfile::tempdir().unwrap();
    let root = crate::api_keys_pool::paths::per_repo_api_keys_dir(dir.path());
    add(&root, PROVIDER, "alpha", ENV, "fake-key-not-a-real-credential", false).unwrap();
    let site = Site::resolve(dir.path(), PROVIDER).unwrap();
    let upstream = scripted_upstream(vec![
        (429, RATE_LIMITED),
        (429, RATE_LIMITED),
        (200, OK),
        (429, RATE_LIMITED),
    ])
    .await;
    let (addr, placeholder) = start_proxy(&site, &upstream, "alpha", Some(CLASS)).await;

    assert!(send(addr, placeholder.as_str())
        .await
        .starts_with("HTTP/1.1 429"));
    hold_within(&site, "alpha", 24..=36).await;

    assert!(send(addr, placeholder.as_str())
        .await
        .starts_with("HTTP/1.1 429"));
    hold_within(&site, "alpha", 48..=72).await;
    let second = active(&site, "alpha", Some(CLASS))
        .unwrap()
        .observed_at
        .unwrap();

    // The harness retried and the provider took it, in a later second.
    past(second).await;
    assert!(send(addr, placeholder.as_str())
        .await
        .starts_with("HTTP/1.1 200"));
    for _ in 0..500 {
        if active(&site, "alpha", Some(CLASS)).is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        active(&site, "alpha", Some(CLASS)).is_none(),
        "the admitted request released the hold"
    );

    // The next refusal is a first refusal again.
    assert!(send(addr, placeholder.as_str())
        .await
        .starts_with("HTTP/1.1 429"));
    hold_within(&site, "alpha", 24..=36).await;
    let back = root.join(PROVIDER).join(".backoff_accounts.json");
    assert!(back.exists(), "the streak is kept beside the marks");
    assert!(
        serde_json::from_str::<serde_json::Value>(
            &std::fs::read_to_string(root.join(PROVIDER).join(".bad_accounts.json")).unwrap()
        )
        .unwrap()
        .is_array(),
        "the marks file is still the array every earlier daemon reads"
    );
}

/// A Z.ai refusal as `bad_mark_at_proxy` hands it to the pool write: a plain
/// rate limit with no provider deadline, seen at `at_ms`.
fn zai_refusal(at_ms: u64) -> server::ProxyRefusal<'static> {
    server::ProxyRefusal {
        provider: PROVIDER,
        account: "alpha",
        model_class: Some(CLASS),
        classification: crate::api_keys_pool::classify::Classification::RateLimited,
        cooldown: 60,
        source: crate::api_keys_pool::reset::CooldownSource::Default,
        observed_at_ms: at_ms,
        launch_id: "launch-test",
    }
}

/// #16600 review, finding 2: the proxy writes a first refusal seen at T only
/// at T+40, after every first-step hold (at most 36 s) has ended. It writes
/// nothing — the ladder's lapsed answer is not handed to the flat 60 s.
#[test]
fn the_proxy_writes_no_hold_for_a_refusal_whose_ladder_hold_already_ended() {
    const T: u64 = 1_791_500_000;
    let dir = tempfile::tempdir().unwrap();
    let root = crate::api_keys_pool::paths::per_repo_api_keys_dir(dir.path());
    add(&root, PROVIDER, "alpha", ENV, "fake-key-not-a-real-credential", false).unwrap();
    let _clock = bad_marks::test_clock::pin(T + 40);
    let (written, resized) = server::mark_refusal(&root, &zai_refusal(T * 1000)).unwrap();
    assert_eq!((written, resized), (None, Vec::new()));
    assert!(bad_marks::active_mark_for_class(&root, PROVIDER, "alpha", Some(CLASS), T + 40)
        .unwrap()
        .is_none());
}

/// #16600 review, finding 3: two refusals the proxy's workers finish in
/// reverse order, with the production jitter, are two steps — the later one
/// holds the key for its second step (48–72 s), not a first (24–36 s).
#[test]
fn the_proxy_counts_two_refusals_finished_in_reverse_order_as_two_steps() {
    const T: u64 = 1_791_500_000;
    for _ in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::api_keys_pool::paths::per_repo_api_keys_dir(dir.path());
        add(&root, PROVIDER, "alpha", ENV, "fake-key-not-a-real-credential", false).unwrap();
        let _clock = bad_marks::test_clock::pin(T + 1);
        server::mark_refusal(&root, &zai_refusal((T + 1) * 1000)).unwrap();
        let (written, resized) = server::mark_refusal(&root, &zai_refusal(T * 1000)).unwrap();
        // The later refusal moved up a step: their class's hold is written
        // again, longer, and handed back for the fleet.
        assert!(
            matches!(written, Some(crate::api_keys_pool::MarkWrite::Written(_))),
            "{written:?}"
        );
        assert!(resized.is_empty(), "one class: {resized:?}");
        let until = bad_marks::active_mark_for_class(&root, PROVIDER, "alpha", Some(CLASS), T + 1)
            .unwrap()
            .and_then(|mark| mark.resets_at)
            .unwrap();
        assert!((T + 1 + 48..=T + 1 + 72).contains(&until), "held until T+{}", until - T);
    }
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
    // #16600: this host's ladder saw no success of its own — the recovery was
    // the peer's — so its second refusal takes the second step, 60s nominal.
    let hold = reports[2]["observations"][0]["resets_at"].as_u64().unwrap() - third;
    assert!((48..=72).contains(&hold), "second refusal held for {hold}s");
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

/// The proxy's record for one live launch on `account`, as [`start_proxy`]
/// registers it.
fn record(site: &Site, account: &str, class: Option<&str>) -> Record {
    Record::new(
        "launch-16597",
        PROVIDER,
        Upstream::parse("http://127.0.0.1:9").unwrap(),
        HeaderStyle::AuthorizationBearer,
        "fake-key-not-a-real-credential",
    )
    .with_pool_account(site.clone(), account, class.map(str::to_string))
}

/// #17764: the recovery the proxy runs after a 2xx, awaited to its end, so
/// no assertion races its blocking thread. A generation the provider admits
/// on another model is no recovery of the class the key is held for — the
/// hold stands, and the fleet hears nothing; the other class was never held.
/// The held model admitted afterwards releases the hold here and on the
/// fleet.
#[tokio::test]
async fn an_admitted_generation_on_another_model_leaves_the_held_models_hold_standing() {
    let captain = TestCaptain::start();
    let (_a, a) = host(&captain, "host-a", &["alpha", "beta"]);
    let (_b, b) = host(&captain, "host-b", &["alpha", "beta"]);
    let upstream = scripted_upstream(vec![(429, RATE_LIMITED)]).await;
    let (addr, token) = start_proxy(&a, &upstream, "alpha", Some("configured-model")).await;
    let generate = "/v1beta/models/gemini-3.5-flash:streamGenerateContent";
    assert!(send_request(addr, token.as_str(), generate, "ignored-model")
        .await
        .starts_with("HTTP/1.1 429"));
    let first = &captain.reported(1)[0]["observations"][0];
    assert_eq!(first["model_class"], "gemini-3.5-flash");
    assert_eq!(chosen(&a, Some("gemini-3.5-flash")), "beta");
    past(first["observed_at"].as_u64().unwrap()).await;
    let now_ms = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };

    server::recover_at_proxy(
        record(&a, "alpha", Some("configured-model")),
        "another-model".to_string(),
        now_ms(),
    )
    .await;
    assert_eq!(
        chosen(&a, Some("gemini-3.5-flash")),
        "beta",
        "another model's success is no recovery of this class"
    );
    assert_eq!(chosen(&a, Some("another-model")), "alpha");
    assert_eq!(captain.reports().len(), 1, "the fleet hears nothing");

    server::recover_at_proxy(
        record(&a, "alpha", Some("configured-model")),
        "gemini-3.5-flash".to_string(),
        now_ms(),
    )
    .await;
    assert_eq!(chosen(&a, Some("gemini-3.5-flash")), "alpha");
    captain.reported(2);
    assert_eq!(chosen(&b, Some("gemini-3.5-flash")), "alpha");
}

/// Only a generation response is evidence of its model: a `countTokens`
/// refusal is neither marked nor recovered, and a generation's refusal marks
/// and its success releases its own model alone — on the marking host and on
/// the fleet. The proxy's recovery runs once it has replied, so each
/// assertion is made after it has had time to land (#17764).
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
        tokio::time::sleep(Duration::from_millis(500)).await;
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
