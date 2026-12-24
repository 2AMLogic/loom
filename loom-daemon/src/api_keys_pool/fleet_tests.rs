//! Tests for [`super`] — the pool's side of the fleet's API-key exchange
//! (#16597): two hosts with independent pool roots and the same account
//! labels, one captain serving the real exchange (#16596) behind the real
//! client calls, and one clock the test turns.
//!
//! The egress proxy's own half — a refusal it marks, a later success it
//! releases — is exercised through the real listener in
//! `worker_spawn::egress_proxy::fleet_tests`.

use super::*;
use crate::api_keys_pool::bad_marks::{self, test_clock};
use crate::api_keys_pool::classify::{
    Classification, CAPTURED_ZAI_RATE_LIMIT_EVENT, CAPTURED_ZAI_WEEKLY_LIMIT_EVENT,
};
use crate::api_keys_pool::ingest::{ingest_launch_log_in, LaunchFeedback, LAUNCH_RECORD_PREFIX};
use crate::api_keys_pool::registry::{add, set_enabled};
use crate::api_keys_pool::select::{select_api_key_in, EmptyApiKeyPoolError, SelectedApiKey};
use crate::api_keys_pool::{inflight, limits};
use crate::fleet_dispatch::client::CALL_TIMEOUT;
use crate::fleet_dispatch::key_marks::Exchange;
use crate::fleet_dispatch::proto::{KeyMarksRequest, KEY_MARKS_PATH, KEY_MARKS_READ_PATH};
use crate::fleet_dispatch::test_server::TestServer;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PROVIDER: &str = "zai";
const ENV: &str = "ZAI_API_KEY";
const A: &str = "host-a";
const B: &str = "host-b";
const CLASS: &str = "glm-5.3-flash";
const OTHER_CLASS: &str = "glm-5.4";
const ANCHOR: &str = "==== loom-daemon dispatch: sweep_id=sweep-16597 ====";
/// A fixed instant (2027-01-15) the tests pin the clocks to.
const T0: u64 = 1_800_000_000;

/// A captain on loopback: the real exchange (#16596), served over the real
/// client calls, on a clock the test turns by hand.
struct TestCaptain {
    server: TestServer,
    clock: Arc<AtomicU64>,
}

impl TestCaptain {
    fn start() -> Self {
        let exchange = Mutex::new(Exchange::new());
        let clock = Arc::new(AtomicU64::new(T0));
        let served = Arc::clone(&clock);
        let server = TestServer::start(move |path, body| {
            let now = served.load(Ordering::SeqCst);
            let mut exchange = exchange.lock().unwrap();
            match path {
                KEY_MARKS_PATH => {
                    let request: KeyMarksRequest = serde_json::from_value(body.clone()).unwrap();
                    match exchange
                        .report(&request.host_id, &request.observations, now, &|_, _| true)
                    {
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
                    (200, json!({"server_epoch": "test", "observations": exchange.snapshot(now)}))
                }
                _ => (404, json!({"server_epoch": "test", "error": "not found"})),
            }
        });
        Self { server, clock }
    }

    /// The fleet link of the roster host `host`.
    fn link(&self, host: &str) -> Link {
        Link::Shared(Some(self.client(host)))
    }

    fn client(&self, host: &str) -> Captain {
        Captain {
            url: self.server.url(),
            host_id: host.to_string(),
        }
    }

    fn set(&self, now: u64) {
        self.clock.store(now, Ordering::SeqCst);
    }

    /// Every report the captain has received so far.
    fn reports(&self) -> Vec<Value> {
        self.server.requests_to(KEY_MARKS_PATH)
    }

    /// How many times the captain has been asked for its observations.
    fn reads(&self) -> usize {
        self.server.requests_to(KEY_MARKS_READ_PATH).len()
    }

    /// Wait for the `n`-th report and return every report so far.
    fn reported(&self, n: usize) -> Vec<Value> {
        self.server.wait_for(KEY_MARKS_PATH, n)
    }

    /// What the captain holds right now.
    fn snapshot(&self) -> Snapshot {
        Snapshot::read(&self.client("reader")).unwrap()
    }
}

/// One host: its own workspace and its own pool root — a stand-in for
/// `~/.loom/api-keys` — carrying the fleet's account labels.
struct Host {
    _dir: tempfile::TempDir,
    site: Site,
}

impl Host {
    fn new(link: Link, accounts: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("api-keys");
        for account in accounts {
            add(&root, PROVIDER, account, ENV, "fake-key-not-a-real-credential", false).unwrap();
        }
        Self {
            _dir: dir,
            site: Site {
                workspace: root.parent().unwrap().to_path_buf(),
                root,
                link,
            },
        }
    }

    /// A host in fleet mode, served by `captain` as roster host `host`.
    fn fleet(captain: &TestCaptain, host: &str, accounts: &[&str]) -> Self {
        Self::new(captain.link(host), accounts)
    }

    fn select(&self, class: Option<&str>) -> Result<SelectedApiKey, EmptyApiKeyPoolError> {
        select_api_key_in(&self.site, PROVIDER, Some(ENV), class, None)
    }

    /// Start the rotation cursor at the first account, so a selection over
    /// several eligible accounts is not decided by a earlier selection.
    fn rewind(&self) {
        std::fs::write(self.site.root.join(PROVIDER).join(".rotation_cursor"), "0").unwrap();
    }

    /// The account this host selects for `class`: with the cursor rewound,
    /// the first eligible account in name order — `alpha` unless it is
    /// withheld, then `beta`.
    fn chosen(&self, class: Option<&str>) -> String {
        self.rewind();
        self.select(class).unwrap().name
    }

    fn refused(&self, class: Option<&str>) -> String {
        self.select(class).unwrap_err().to_string()
    }

    fn active(&self, account: &str, class: Option<&str>) -> Option<BadMark> {
        bad_marks::active_mark_for_class(
            &self.site.root,
            PROVIDER,
            account,
            class,
            bad_marks::epoch_now(),
        )
        .unwrap()
    }

    fn releases(&self) -> Vec<Release> {
        bad_marks::read_releases(&self.site.root, PROVIDER).unwrap()
    }
}

/// Pin the pool's clock (this thread) and the captain's to `now`.
fn pin(captain: &TestCaptain, now: u64) -> test_clock::Pin {
    captain.set(now);
    test_clock::pin(now)
}

/// A retained launch log: the dispatch anchor, Loom's own launch record for a
/// pool-selected run, then the harness's output.
fn launch_log(account: &str, model: &str, output: &str) -> String {
    format!(
        "{ANCHOR}\n{LAUNCH_RECORD_PREFIX}{}\n{output}\n",
        serde_json::json!({
            "schema": 1,
            "runtime": "opencode",
            "provider": "zai-coding-plan",
            "model": model,
            "profile": "zai-flash",
            "effort": null,
            "credentialSource": "pool",
            "credentialProvider": PROVIDER,
            "credentialAccount": account,
            "usage": "native-json-events",
            "billing": "not-measured",
        })
    )
}

/// The captured 1302 event as a harness that stamps nothing writes it
/// (SYNTHETIC: the capture without its `timestamp`). The ladder cannot tell
/// such a refusal from a replay and leaves it the flat 60 seconds (#16600),
/// which is the hold these tests time; the stamped event, which the ladder
/// sizes, is `a_ladder_hold_sized_from_a_launch_log_is_published_once`'s.
fn rate_limit_event() -> String {
    CAPTURED_ZAI_RATE_LIMIT_EVENT.replace("\"timestamp\":1794828816841,", "")
}

/// The host's launch-log ingest reads `account`'s failed run, whose evidence
/// was first seen at `seen` (`None`: the exit-time pass with no earlier
/// instant).
fn ingest(
    host: &Host,
    account: &str,
    model: &str,
    output: &str,
    seen: Option<u64>,
) -> Option<LaunchFeedback> {
    ingest_launch_log_in(&host.site, &launch_log(account, model, output), ANCHOR, Some(1), seen)
}

/// Mark `account` of `host` through the log ingest, the way a failed run on
/// it does, and return the mark.
fn ingested(host: &Host, account: &str, seen: u64) -> BadMark {
    ingest(host, account, CLASS, &rate_limit_event(), Some(seen))
        .unwrap()
        .mark
        .unwrap()
}

/// One recovery observation of `PROVIDER/account`, as a reporter sends it.
fn recovery(account: &str, class: Option<&str>, observed_at: u64) -> KeyObservation {
    KeyObservation {
        provider: PROVIDER.to_string(),
        account: account.to_string(),
        model_class: class.map(str::to_string),
        kind: KeyMarkKind::Recovered,
        resets_at: None,
        observed_at,
    }
}

/// A captain that accepts one connection, says so on the channel, and never
/// answers: the shape of a captain that has stopped responding.
fn silent_captain() -> (String, std::sync::mpsc::Receiver<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (said, accepted) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let held = listener.accept().unwrap();
        let _ = said.send(());
        std::thread::sleep(Duration::from_secs(6));
        drop(held);
    });
    (url, accepted)
}

// ---------------------------------------------------------------------------
// #16597 acceptance criterion 1: a mark either automatic writer records is
// published, and the next host skips the key.
// ---------------------------------------------------------------------------

/// The log-ingest writer, with a weekly exhaustion: once A's publication is
/// acknowledged, B's next selection skips the key for every class — with no
/// heartbeat from B in between, because the selection itself reads the
/// captain. The report is the mark's own facts and nothing else.
#[test]
fn a_mark_the_log_ingest_writes_is_published_and_the_next_host_skips_the_key() {
    let captain = TestCaptain::start();
    let a = Host::fleet(&captain, A, &["alpha", "beta"]);
    let b = Host::fleet(&captain, B, &["alpha", "beta"]);
    let _clock = pin(&captain, T0);
    assert_eq!(b.chosen(Some(OTHER_CLASS)), "alpha", "nothing is held yet");

    // Host A's launch on `alpha` ran out for the week.
    let feedback = ingest(&a, "alpha", CLASS, CAPTURED_ZAI_WEEKLY_LIMIT_EVENT, Some(T0)).unwrap();
    assert_eq!(feedback.classification, Classification::Exhausted);
    let mark = feedback.mark.unwrap();
    assert_eq!(mark.model_class, None, "a weekly exhaustion is the account's");

    let reports = captain.reported(1);
    assert_eq!(reports.len(), 1, "one report, not one per selection");
    assert_eq!(reports[0]["host_id"], A);
    assert_eq!(
        reports[0]["observations"],
        json!([{
            "provider": PROVIDER,
            "account": "alpha",
            "kind": "exhausted",
            "resets_at": mark.resets_at,
            "observed_at": T0,
        }]),
        "the report is the mark's scope, deadline and instant — no reason, no body"
    );
    let reads = captain.reads();

    // B's next selection skips the key for every class; A enforces its own
    // mark too.
    assert_eq!(b.chosen(None), "beta");
    assert_eq!(b.chosen(Some(OTHER_CLASS)), "beta");
    assert_eq!(a.chosen(Some(CLASS)), "beta");
    // Each of B's three selections read the captain itself.
    assert_eq!(captain.reads(), reads + 3);
    assert_eq!(captain.reports().len(), 1, "a read publishes nothing");
}

/// A class-scoped hold leaves the account's other classes available, and the
/// key is eligible again at the reset instant.
#[test]
fn a_class_scoped_hold_leaves_other_classes_available_until_its_reset() {
    let captain = TestCaptain::start();
    let a = Host::fleet(&captain, A, &["alpha", "beta"]);
    let b = Host::fleet(&captain, B, &["alpha"]);
    let clock = pin(&captain, T0);

    let feedback = ingest(&a, "alpha", CLASS, &rate_limit_event(), Some(T0)).unwrap();
    assert_eq!(feedback.classification, Classification::RateLimited);
    let mark = feedback.mark.unwrap();
    assert_eq!(mark.model_class.as_deref(), Some(CLASS));
    assert_eq!(mark.resets_at, Some(T0 + 60));
    captain.reported(1);
    let reports = captain.reports();
    assert_eq!(reports[0]["observations"][0]["kind"], "rate_limited");
    assert_eq!(reports[0]["observations"][0]["model_class"], CLASS);
    assert_eq!(reports[0]["observations"][0]["resets_at"], T0 + 60);

    // The hold is the class's: another class of the same key still launches.
    assert_eq!(b.chosen(Some(OTHER_CLASS)), "alpha");

    // One second before the reset the class itself is skipped, and B's own
    // pool says why and until when.
    clock.set(T0 + 59);
    captain.set(T0 + 59);
    let refused = b.refused(Some(CLASS));
    assert!(refused.contains("held by a fleet observation from host-a"), "{refused}");
    assert!(refused.contains("rate-limited [model-class:glm-5.3-flash]"), "{refused}");
    assert!(refused.contains(&format!("resets at unix {}", T0 + 60)), "{refused}");
    assert!(b.active("alpha", Some(CLASS)).is_none(), "B holds no mark of its own");

    // Eligible again at the reset instant, with nothing written on B.
    clock.set(T0 + 60);
    captain.set(T0 + 60);
    assert_eq!(b.chosen(Some(CLASS)), "alpha");
    assert!(b.releases().is_empty(), "a lapsed hold releases nothing");
}

/// Only the fleet-shared pool takes part: a per-repo pool's marks never leave
/// the host, it never asks the fleet, and an account of the same name in one
/// is a different key. A shared pool on a host without a captain is likewise
/// untouched.
#[test]
fn a_local_pool_neither_publishes_nor_honours() {
    let captain = TestCaptain::start();
    let _clock = pin(&captain, T0);

    // The fleet holds (zai, alpha): a shared-pool host saw it fail.
    let shared = Host::fleet(&captain, A, &["alpha", "beta"]);
    ingested(&shared, "alpha", T0);
    captain.reported(1);

    // A repo with its own `zai` pool and an account of the same name.
    let local = Host::new(Link::Local, &["alpha", "beta"]);
    ingested(&local, "alpha", T0 + 5);
    assert_eq!(local.chosen(Some(CLASS)), "beta", "its own mark holds on its own");
    // Another repo's `alpha`, unmarked: the fleet's word is not for it.
    let other = Host::new(Link::Local, &["alpha"]);
    assert_eq!(other.chosen(Some(CLASS)), "alpha");
    assert_eq!(other.chosen(None), "alpha");

    // A shared pool on a host that is not in fleet mode: nothing to honour…
    let off = Host::new(Link::Shared(None), &["alpha", "beta"]);
    assert_eq!(off.chosen(Some(CLASS)), "alpha");
    // …and nothing published.
    ingested(&off, "beta", T0 + 6);
    assert_eq!(off.chosen(Some(CLASS)), "alpha", "its own mark holds on its own");

    assert_eq!(captain.reports().len(), 1, "nothing else was published");
    assert_eq!(captain.reads(), 0, "and nothing else asked the fleet");
}

// ---------------------------------------------------------------------------
// #16597 acceptance criterion 2: the reset instant, and recovery.
// ---------------------------------------------------------------------------

/// A later successful request on the originating host clears its own
/// automatic mark and the fleet's hold with it: one recovery per scope the
/// success speaks for.
#[test]
fn a_later_success_on_the_originating_host_releases_its_mark_and_the_fleets_hold() {
    let captain = TestCaptain::start();
    let a = Host::fleet(&captain, A, &["alpha", "beta"]);
    let b = Host::fleet(&captain, B, &["alpha"]);
    let clock = pin(&captain, T0);
    let mark = ingested(&a, "alpha", T0);
    captain.reported(1);
    assert!(b.select(Some(CLASS)).is_err());

    // A's proxy then sees the provider admit a request on the key.
    clock.set(T0 + 30);
    captain.set(T0 + 30);
    assert_eq!(
        recovered(&a.site, PROVIDER, "alpha", Some(CLASS), T0 + 30),
        Ok(ReleaseOutcome::Cleared(vec![mark]))
    );
    let reports = captain.reported(2);
    assert_eq!(reports[1]["host_id"], A);
    assert_eq!(
        reports[1]["observations"],
        json!([
            {
                "provider": PROVIDER,
                "account": "alpha",
                "kind": "recovered",
                "observed_at": T0 + 30,
            },
            {
                "provider": PROVIDER,
                "account": "alpha",
                "kind": "recovered",
                "model_class": CLASS,
                "observed_at": T0 + 30,
            },
        ]),
        "the success speaks for its class and for the account as a whole"
    );
    // The originating host: its mark is gone and the release is on record.
    assert!(a.active("alpha", Some(CLASS)).is_none());
    assert_eq!(
        a.releases(),
        vec![Release {
            name: "alpha".into(),
            model_class: Some(CLASS.into()),
            released_at: T0 + 30,
        }]
    );
    // The fleet: B selects the key again, well before the old reset.
    assert_eq!(b.chosen(Some(CLASS)), "alpha");

    // With nothing left to release, a further success is not news.
    clock.set(T0 + 31);
    captain.set(T0 + 31);
    assert_eq!(
        recovered(&a.site, PROVIDER, "alpha", Some(CLASS), T0 + 31),
        Ok(ReleaseOutcome::Unmarked)
    );
    assert_eq!(captain.reports().len(), 2);
}

/// An unrelated success, a generic role exit or a request on a different
/// account cannot prove recovery.
#[test]
fn an_unrelated_success_a_role_exit_or_another_account_cannot_prove_recovery() {
    let captain = TestCaptain::start();
    let a = Host::fleet(&captain, A, &["alpha", "beta"]);
    let b = Host::fleet(&captain, B, &["alpha"]);
    let clock = pin(&captain, T0);
    let mark = ingested(&a, "alpha", T0);
    captain.reported(1);
    clock.set(T0 + 10);
    captain.set(T0 + 10);
    let unchanged = || {
        assert_eq!(captain.reports().len(), 1, "nothing was published");
        assert_eq!(a.active("alpha", Some(CLASS)), Some(mark.clone()));
        assert!(b.select(Some(CLASS)).is_err(), "the fleet still holds the key");
    };

    // A request on another class of the same key.
    assert_eq!(
        recovered(&a.site, PROVIDER, "alpha", Some(OTHER_CLASS), T0 + 10),
        Ok(ReleaseOutcome::Unmarked)
    );
    unchanged();
    // A request on another key.
    assert_eq!(
        recovered(&a.site, PROVIDER, "beta", Some(CLASS), T0 + 10),
        Ok(ReleaseOutcome::Unmarked)
    );
    unchanged();
    // A role run that merely ended — cleanly, or on something that is not a
    // quota refusal — is not a provider's answer.
    let log = launch_log("alpha", CLASS, &rate_limit_event());
    assert!(
        ingest_launch_log_in(&a.site, &log, ANCHOR, Some(0), None).is_none(),
        "an exit-0 run is no opinion at all"
    );
    assert!(ingest(&a, "alpha", CLASS, "Error: tool not found", Some(1)).is_none());
    unchanged();
    assert!(a.releases().is_empty());
}

/// An already-running request: one the provider admitted *before* it refused
/// a later one proves nothing about that refusal, whenever it finishes. Only
/// a request admitted after the refusal releases the mark.
#[test]
fn a_request_admitted_before_the_refusal_proves_nothing_and_one_after_releases() {
    let captain = TestCaptain::start();
    let a = Host::fleet(&captain, A, &["alpha", "beta"]);
    let b = Host::fleet(&captain, B, &["alpha"]);
    let clock = pin(&captain, T0);
    let mark = ingested(&a, "alpha", T0);
    captain.reported(1);
    clock.set(T0 + 20);
    captain.set(T0 + 20);

    for admitted in [T0 - 5, T0] {
        assert_eq!(
            recovered(&a.site, PROVIDER, "alpha", Some(CLASS), admitted),
            Ok(ReleaseOutcome::Outlived),
            "admitted at {admitted}"
        );
    }
    assert_eq!(captain.reports().len(), 1, "no recovery was published");
    assert_eq!(a.active("alpha", Some(CLASS)), Some(mark.clone()));
    assert!(b.select(Some(CLASS)).is_err());
    assert!(a.releases().is_empty());

    assert_eq!(
        recovered(&a.site, PROVIDER, "alpha", Some(CLASS), T0 + 1),
        Ok(ReleaseOutcome::Cleared(vec![mark]))
    );
    captain.reported(2);
    assert_eq!(b.chosen(Some(CLASS)), "alpha");
}

/// The other direction of "across hosts": a recovery one host reports
/// releases the mark on the host that wrote it too, when that host next
/// selects — and a late re-read of its own stale evidence cannot bring the
/// mark back.
#[test]
fn a_recovery_another_host_reported_releases_the_originating_hosts_mark_too() {
    let captain = TestCaptain::start();
    let a = Host::fleet(&captain, A, &["alpha"]);
    let b = Host::fleet(&captain, B, &["alpha"]);
    let clock = pin(&captain, T0);
    // Both hosts learned of the rate limit for themselves.
    ingested(&a, "alpha", T0);
    ingested(&b, "alpha", T0);
    assert_eq!(captain.reported(2).len(), 2, "the duplicate is the captain's to discard");
    assert!(a.active("alpha", Some(CLASS)).is_some());
    assert!(b.active("alpha", Some(CLASS)).is_some());

    // B's proxy then sees a request on the key admitted.
    clock.set(T0 + 30);
    captain.set(T0 + 30);
    assert!(matches!(
        recovered(&b.site, PROVIDER, "alpha", Some(CLASS), T0 + 30),
        Ok(ReleaseOutcome::Cleared(_))
    ));
    assert_eq!(captain.reported(3).len(), 3);
    assert!(b.active("alpha", Some(CLASS)).is_none());

    // A still holds its own mark until it reads the fleet again…
    assert!(a.active("alpha", Some(CLASS)).is_some());
    // …which its next selection does, before listing the pool.
    clock.set(T0 + 40);
    captain.set(T0 + 40);
    assert_eq!(a.chosen(Some(CLASS)), "alpha");
    assert!(a.active("alpha", Some(CLASS)).is_none(), "released on A by B's recovery");
    assert_eq!(
        a.releases(),
        vec![Release {
            name: "alpha".into(),
            model_class: Some(CLASS.into()),
            released_at: T0 + 30,
        }]
    );

    // Delayed failure delivery: A's exit-time pass over the same launch log.
    let replay = ingest(&a, "alpha", CLASS, &rate_limit_event(), Some(T0)).unwrap();
    assert!(replay.mark.is_none(), "{replay:?}");
    assert!(replay.detail.contains("NOT re-marked"), "{}", replay.detail);
    assert!(a.active("alpha", Some(CLASS)).is_none());
    assert_eq!(captain.reports().len(), 3, "the replay was not published either");
}

/// A failure only another host holds is still proved over by this host's
/// success: B never failed, so it releases nothing locally, but it publishes
/// the recovery and A lets the key go when it next selects.
#[test]
fn a_recovery_on_a_host_that_never_failed_releases_the_peers_mark() {
    let captain = TestCaptain::start();
    let a = Host::fleet(&captain, A, &["alpha", "beta"]);
    let b = Host::fleet(&captain, B, &["alpha"]);
    let clock = pin(&captain, T0);
    ingested(&a, "alpha", T0);
    captain.reported(1);
    assert!(a.active("alpha", Some(CLASS)).is_some());

    clock.set(T0 + 30);
    captain.set(T0 + 30);
    assert_eq!(
        recovered(&b.site, PROVIDER, "alpha", Some(CLASS), T0 + 30),
        Ok(ReleaseOutcome::Unmarked)
    );
    assert_eq!(captain.reported(2).len(), 2, "B published the recovery it witnessed");

    clock.set(T0 + 40);
    captain.set(T0 + 40);
    assert_eq!(a.chosen(Some(CLASS)), "alpha");
    assert!(a.active("alpha", Some(CLASS)).is_none());

    // A success on a key nobody holds is still not news.
    let before = captain.reports().len();
    assert_eq!(
        recovered(&b.site, PROVIDER, "alpha", Some(CLASS), T0 + 41),
        Ok(ReleaseOutcome::Unmarked)
    );
    assert_eq!(captain.reports().len(), before);
}

/// Delayed success delivery: a recovery delivered again after a newer
/// failure keeps its original place. The newer failure stays, with its
/// original deadline, on the fleet and on the host.
#[test]
fn a_delayed_recovery_cannot_clear_a_newer_failure() {
    let captain = TestCaptain::start();
    let a = Host::fleet(&captain, A, &["alpha", "beta"]);
    let b = Host::fleet(&captain, B, &["alpha"]);
    let clock = pin(&captain, T0);
    ingested(&a, "alpha", T0);
    clock.set(T0 + 30);
    captain.set(T0 + 30);
    recovered(&a.site, PROVIDER, "alpha", Some(CLASS), T0 + 30).unwrap();
    assert_eq!(captain.reported(2).len(), 2);

    // A fresh refusal after the recovery.
    clock.set(T0 + 60);
    captain.set(T0 + 60);
    let newer = ingested(&a, "alpha", T0 + 60);
    assert_eq!(newer.resets_at, Some(T0 + 120));
    assert_eq!(captain.reported(3).len(), 3);

    // The old recovery, delivered again (a retried report from the wire).
    clock.set(T0 + 70);
    captain.set(T0 + 70);
    let ack = publish(
        &captain.client(A),
        vec![
            recovery("alpha", None, T0 + 30),
            recovery("alpha", Some(CLASS), T0 + 30),
        ],
    )
    .unwrap();
    assert_eq!((ack.accepted, ack.discarded), (0, 2), "superseded on arrival");
    let refused = b.refused(Some(CLASS));
    assert!(refused.contains(&format!("resets at unix {}", T0 + 120)), "{refused}");
    // …and refused by the newer mark on the host it was replayed to.
    assert_eq!(
        recovered(&a.site, PROVIDER, "alpha", Some(CLASS), T0 + 30),
        Ok(ReleaseOutcome::Outlived)
    );
    assert_eq!(a.active("alpha", Some(CLASS)), Some(newer));
}

#[test]
fn a_newer_local_class_refusal_does_not_hide_an_older_peer_account_hold() {
    let captain = TestCaptain::start();
    let a = Host::fleet(&captain, A, &["alpha", "beta"]);
    let b = Host::fleet(&captain, B, &["alpha", "beta"]);
    let clock = pin(&captain, T0);

    let account_mark = bad_marks::escalate_bad_until_for_class(
        &a.site.root,
        PROVIDER,
        "alpha",
        "exhausted",
        T0 + 3600,
        None,
        T0,
    )
    .unwrap();
    let bad_marks::MarkWrite::Written(account_mark) = account_mark else {
        panic!("expected an account-wide failure");
    };
    publish_mark(&a.site, PROVIDER, &account_mark, Classification::Exhausted, Delivery::Awaited);

    clock.set(T0 + 20);
    captain.set(T0 + 20);
    ingested(&b, "alpha", T0 + 20);
    captain.reported(2);
    assert_eq!(
        recovered(&b.site, PROVIDER, "alpha", Some(CLASS), T0 + 10),
        Ok(ReleaseOutcome::Outlived),
    );
    captain.reported(3);
    assert_eq!(a.chosen(Some(OTHER_CLASS)), "alpha");
    assert_eq!(a.chosen(Some(CLASS)), "beta");
    assert_eq!(b.chosen(Some(CLASS)), "beta");
}

// ---------------------------------------------------------------------------
// #16597 acceptance criterion 3: failure modes, and what stays the host's own.
// ---------------------------------------------------------------------------

/// If publication fails, the mark still holds on the host that wrote it.
#[test]
fn when_publication_fails_the_mark_still_holds_on_its_own_host() {
    let a = Host::new(
        Link::Shared(Some(Captain {
            url: TestServer::dead_url(),
            host_id: A.into(),
        })),
        &["alpha", "beta"],
    );
    let _clock = test_clock::pin(T0);
    let mark = ingested(&a, "alpha", T0);
    assert_eq!(a.active("alpha", Some(CLASS)), Some(mark));
    assert_eq!(a.chosen(Some(CLASS)), "beta", "the mark holds where it was written");
    // The host's own read of the same dead captain changes nothing either.
    assert!(a.select(Some(OTHER_CLASS)).is_ok(), "another class is not held");
}

/// If the read is unavailable, malformed, times out or reaches a captain from
/// before the exchange, the host uses its normal local selection rules: an
/// eligible account is selected, and a local hold still withholds.
/// #16600: a Z.ai hold the ladder sizes from an unproxied launch's log is
/// news for the fleet exactly as a flat one — published once, when it is
/// written — and the same log read again is news neither way.
#[test]
fn a_ladder_hold_sized_from_a_launch_log_is_published_once() {
    use crate::api_keys_pool::bad_marks::backoff::test_jitter;

    let captain = TestCaptain::start();
    let a = Host::fleet(&captain, A, &["alpha"]);
    let _jitter = test_jitter::pin(0);
    let clock = pin(&captain, T0);
    // SYNTHETIC: the captured 1302 event, stamped in the tests' own clock.
    let event = CAPTURED_ZAI_RATE_LIMIT_EVENT
        .replace("\"timestamp\":1794828816841", &format!("\"timestamp\":{}000", T0));
    let log = launch_log("alpha", CLASS, &event);
    let replay = || ingest_launch_log_in(&a.site, &log, ANCHOR, Some(1), None).unwrap();

    let feedback = replay();
    assert_eq!(
        feedback.mark.and_then(|mark| mark.resets_at),
        Some(T0 + 30),
        "{}",
        feedback.detail
    );
    captain.reported(1);
    assert_eq!(captain.reports()[0]["observations"][0]["resets_at"], T0 + 30);

    // Read again while the hold stands: covered, and not published again.
    clock.set(T0 + 1);
    captain.set(T0 + 1);
    assert!(replay().mark.is_some());
    // Read again once it has lapsed: nothing held, nothing published.
    clock.set(T0 + 31);
    captain.set(T0 + 31);
    let feedback = replay();
    assert!(feedback.mark.is_none(), "{feedback:?}");
    assert_eq!(captain.reports().len(), 1);
}

#[test]
fn a_host_that_cannot_read_the_captain_chooses_by_its_own_rules() {
    let unavailable = TestServer::dead_url();
    let timeouts = TestServer::silent();
    let malformed = TestServer::start(|_, _| {
        (200, json!({"server_epoch": "test", "observations": "not a list"}))
    });
    let older = TestServer::start(|_, _| (404, json!({"server_epoch": "old", "error": "nf"})));
    let statuses = TestServer::start(|_, _| (503, json!({"server_epoch": "test"})));

    // The fleet does hold (zai, alpha) — but these captains are not the one
    // that knows, exactly as a partitioned or rolled captain is not.
    let knowing = TestCaptain::start();
    let _clock = pin(&knowing, T0);
    ingested(&Host::fleet(&knowing, A, &["alpha"]), "alpha", T0);
    knowing.reported(1);

    for (what, url) in [
        ("unavailable", unavailable),
        ("timing out", timeouts.url()),
        ("malformed", malformed.url()),
        ("older", older.url()),
        ("refusing", statuses.url()),
    ] {
        let link = Link::Shared(Some(Captain {
            url,
            host_id: B.into(),
        }));
        // An eligible account is selected, by the local rules alone.
        assert_eq!(
            Host::new(link.clone(), &["alpha"]).chosen(Some(CLASS)),
            "alpha",
            "a captain that is {what}"
        );
        // A local hold still withholds, and says so.
        let held = Host::new(link, &["alpha"]);
        bad_marks::mark_bad_for_class(
            &held.site.root,
            PROVIDER,
            "alpha",
            "operator hold",
            Some(600),
            Some(CLASS),
        )
        .unwrap();
        let refused = held.refused(Some(CLASS));
        assert!(refused.contains("operator hold"), "a captain that is {what}: {refused}");
        assert!(!refused.contains("fleet observation"), "{refused}");
    }
}

/// Manual holds, disabled accounts and the per-host concurrency cap are the
/// host's own: the fleet neither releases them nor outranks them.
#[test]
fn manual_holds_disabled_accounts_and_the_capacity_cap_stay_authoritative() {
    let captain = TestCaptain::start();
    let a = Host::fleet(&captain, A, &["alpha", "beta"]);
    let d = Host::fleet(&captain, "host-d", &["alpha"]);
    let clock = pin(&captain, T0);

    // An operator's hold is never published…
    let hold =
        bad_marks::mark_bad(&a.site.root, PROVIDER, "alpha", "operator hold", Some(600)).unwrap();
    assert_eq!(captain.snapshot().observations.len(), 0);
    clock.set(T0 + 10);
    captain.set(T0 + 10);
    // …no success on the host proves it over…
    assert_eq!(
        recovered(&a.site, PROVIDER, "alpha", Some(CLASS), T0 + 10),
        Ok(ReleaseOutcome::Unmarked)
    );
    assert_eq!(a.active("alpha", None), Some(hold.clone()));

    // …and neither does a recovery the fleet reports for the same scope.
    ingested(&d, "alpha", T0);
    captain.reported(1);
    assert_eq!(a.chosen(Some(CLASS)), "beta", "held on A by its operator, on the fleet by D");
    clock.set(T0 + 20);
    captain.set(T0 + 20);
    recovered(&d.site, PROVIDER, "alpha", Some(CLASS), T0 + 20).unwrap();
    captain.reported(2);
    assert_eq!(captain.snapshot().observations.len(), 2, "the fleet released the key");
    assert_eq!(a.chosen(Some(CLASS)), "beta", "the operator's hold stands");
    assert_eq!(a.active("alpha", None), Some(hold), "and is still the operator's");

    // A disabled account stays disabled, whatever the fleet says.
    set_enabled(&a.site.root, PROVIDER, "beta", false).unwrap();
    let refused = a.refused(Some(CLASS));
    assert!(
        refused.contains("operator hold") && refused.contains("disabled by operator"),
        "{refused}"
    );
    assert!(!refused.contains("fleet observation"), "{refused}");

    // A local mark is the stronger statement when both would withhold.
    clock.set(T0 + 30);
    captain.set(T0 + 30);
    ingested(&d, "alpha", T0 + 30);
    captain.reported(3);
    let c = Host::fleet(&captain, "host-c", &["alpha"]);
    assert!(c
        .refused(Some(CLASS))
        .contains("fleet observation from host-d"));
    bad_marks::mark_bad_for_class(
        &c.site.root,
        PROVIDER,
        "alpha",
        "operator hold",
        Some(600),
        Some(CLASS),
    )
    .unwrap();
    let refused = c.refused(Some(CLASS));
    assert!(refused.contains("operator hold"), "{refused}");
    assert!(!refused.contains("fleet observation"), "{refused}");

    // The concurrency cap is this host's own count: a key the fleet has
    // released is still skipped while this host holds its slots.
    clock.set(T0 + 40);
    captain.set(T0 + 40);
    recovered(&d.site, PROVIDER, "alpha", Some(CLASS), T0 + 40).unwrap();
    captain.reported(4);
    assert_eq!(Host::fleet(&captain, B, &["alpha"]).chosen(Some(CLASS)), "alpha");
    let capped = Host::fleet(&captain, B, &["alpha", "beta"]);
    limits::set_max_concurrent(&capped.site.root, PROVIDER, "alpha", Some(1)).unwrap();
    let _slot = inflight::register(&capped.site.root, PROVIDER, "alpha").unwrap();
    assert_eq!(capped.chosen(Some(CLASS)), "beta", "at its cap on this host");
}

/// The unblock is the host's own word: on the host that marked, it lets that
/// host launch again ahead of an older fleet observation. Elsewhere there is
/// nothing to unblock, and the fleet's word stands.
#[test]
fn an_unblock_on_the_host_that_marked_lets_that_host_launch_again() {
    let captain = TestCaptain::start();
    let a = Host::fleet(&captain, A, &["alpha", "beta"]);
    let b = Host::fleet(&captain, B, &["alpha"]);
    let clock = pin(&captain, T0);
    ingested(&a, "alpha", T0);
    captain.reported(1);
    assert_eq!(a.chosen(Some(CLASS)), "beta");
    assert!(b.select(Some(CLASS)).is_err());

    clock.set(T0 + 10);
    captain.set(T0 + 10);
    bad_marks::unmark_for_class(&a.site.root, PROVIDER, "alpha", None).unwrap();
    assert_eq!(a.chosen(Some(CLASS)), "alpha");
    assert!(bad_marks::unmark_for_class(&b.site.root, PROVIDER, "alpha", None).is_err());
    assert!(b.select(Some(CLASS)).is_err());

    // What the provider says after the unblock is marked again.
    clock.set(T0 + 20);
    captain.set(T0 + 20);
    assert!(ingest(&a, "alpha", CLASS, &rate_limit_event(), Some(T0 + 20))
        .unwrap()
        .mark
        .is_some());
    assert_eq!(a.chosen(Some(CLASS)), "beta");
}

// ---------------------------------------------------------------------------
// The ordering the issue names: the captain is asked before the capacity
// lock is taken.
// ---------------------------------------------------------------------------

/// A slow captain delays the selection that asks it, and nothing else: the
/// capacity lock is not held while the network is asked, so another local
/// selection over the same pool is never behind it.
#[test]
fn the_fleet_is_asked_before_the_capacity_lock_is_taken() {
    let (url, accepted) = silent_captain();
    let asking = Host::new(
        Link::Shared(Some(Captain {
            url,
            host_id: A.into(),
        })),
        &["alpha", "beta"],
    );
    // A declared cap is what makes the capacity lock real.
    limits::set_max_concurrent(&asking.site.root, PROVIDER, "alpha", Some(2)).unwrap();

    // One selection asks the captain, which never answers.
    let site = asking.site.clone();
    let first = std::thread::spawn(move || {
        select_api_key_in(&site, PROVIDER, Some(ENV), Some(CLASS), None).map(|s| s.name)
    });
    accepted
        .recv_timeout(Duration::from_secs(5))
        .expect("the first selection reached the captain");

    // A second selection over the same pool, not in fleet mode, must not
    // wait behind the first one's read.
    let local = Site {
        link: Link::Local,
        ..asking.site.clone()
    };
    let started = Instant::now();
    let second = select_api_key_in(&local, PROVIDER, Some(ENV), Some(CLASS), None)
        .unwrap()
        .name;
    assert!(second == "alpha" || second == "beta", "{second}");
    assert!(
        started.elapsed() < CALL_TIMEOUT,
        "the second selection waited {:?} behind the first one's read of the captain",
        started.elapsed()
    );

    // The first completes by the local rules once the call's deadline passes.
    let first = first.join().unwrap();
    assert!(first.is_ok(), "{first:?}");
}

#[test]
fn a_pool_root_that_is_not_the_shared_pool_is_a_local_link() {
    // No `LOOM_SHARED_API_KEYS_DIR` is set outside `#[serial]` tests, so no
    // root is the shared pool and none has a fleet link.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("api-keys");
    assert_eq!(Link::for_root(tmp.path(), &root), Link::Local);
    assert_eq!(Link::Local.captain(), None);
    assert_eq!(Link::Shared(None).captain(), None);
}

// ---------------------------------------------------------------------------
// #16600 review: a host's own fleet observation never outranks its own marks.
// ---------------------------------------------------------------------------

/// The review's probe, with real pool writes and the real exchange: host A's
/// Z.ai ladder climbs to its fourth step and publishes that long hold; then an
/// admission seen *before* the last refusal is recorded late, and the backoff
/// shortens A's local hold to a first step. The exchange never shortens the
/// published copy. A's own selection goes by its own (shorter) mark — the
/// fleet's copy of A's observation is A's word, not new evidence — while host
/// B, which has only the fleet's copy, still honours it until its reset.
#[test]
fn a_hosts_own_fleet_observation_does_not_outlast_its_shortened_local_hold() {
    use crate::api_keys_pool::bad_marks::backoff;
    let captain = TestCaptain::start();
    let a = Host::fleet(&captain, A, &["alpha", "beta"]);
    let b = Host::fleet(&captain, B, &["alpha", "beta"]);
    let clock = pin(&captain, T0);
    let refuse = |at_ms: u64| {
        let refused = backoff::refuse_jittered(
            &a.site.root,
            "alpha",
            Some(CLASS),
            at_ms,
            "rate limited",
            || 0,
        )
        .unwrap();
        if let backoff::Outcome::Held {
            mark: bad_marks::MarkWrite::Written(mark),
            ..
        } = refused.outcome
        {
            publish_mark(&a.site, PROVIDER, &mark, Classification::RateLimited, Delivery::Awaited);
        }
    };

    // Three refusals at T-9, then a fourth at T-3: the fourth step, 240 s.
    for ms in 0..3 {
        refuse((T0 - 9) * 1000 + ms);
    }
    refuse((T0 - 3) * 1000);
    let long = a.active("alpha", Some(CLASS)).unwrap();
    assert_eq!(long.resets_at, Some(T0 - 3 + 240), "{long:?}");

    // The admission the provider gave at T-5 is recorded only now, the way
    // the proxy records it once its response has streamed.
    let _ = recovered(&a.site, PROVIDER, "alpha", Some(CLASS), T0 - 5).unwrap();
    backoff::recover(&a.site.root, "alpha", Some(CLASS), (T0 - 5) * 1000).unwrap();
    let short = a.active("alpha", Some(CLASS)).unwrap();
    assert_eq!(short.resets_at, Some(T0 - 3 + 30), "the late admission shortened the hold");

    // The fleet still holds A's first, longer word.
    let held = captain.snapshot();
    let published = held
        .observations
        .iter()
        .find(|o| o.account == "alpha" && o.kind != KeyMarkKind::Recovered)
        .unwrap();
    assert_eq!((published.reported_by.as_str(), published.resets_at), (A, Some(T0 - 3 + 240)));

    // Past the shortened hold, before the published one ends.
    clock.set(T0 + 28);
    captain.set(T0 + 28);
    assert_eq!(a.active("alpha", Some(CLASS)), None, "A's own hold has ended");
    assert_eq!(a.chosen(Some(CLASS)), "alpha", "A goes by its own, shorter hold");
    assert_eq!(b.chosen(Some(CLASS)), "beta", "a peer still honours the fleet's copy");
    let refused = {
        let lone = Host::fleet(&captain, B, &["alpha"]);
        lone.refused(Some(CLASS))
    };
    assert!(refused.contains(&format!("held by a fleet observation from {A}")), "{refused}");
}

/// One failure observation, as the captain hands it back.
fn reported(reported_by: &str, resets_at: u64) -> ReportedObservation {
    ReportedObservation {
        provider: PROVIDER.to_string(),
        account: "alpha".to_string(),
        model_class: Some(CLASS.to_string()),
        kind: KeyMarkKind::RateLimited,
        resets_at: Some(resets_at),
        observed_at: T0,
        reported_by: reported_by.to_string(),
    }
}

/// [`Snapshot::hold`]'s reporter rule: a failure this host reported is set
/// aside, a peer's holds, and so does any record whose reporter is not
/// provably this host — an empty `reported_by` included (fail closed). With
/// no host to compare against, nothing is set aside.
#[test]
fn only_a_failure_this_host_reported_is_set_aside_by_its_own_selection() {
    let now = T0 + 1;
    let hold = |by: &str, this_host: Option<&str>| {
        let snapshot = Snapshot {
            observations: vec![reported(by, T0 + 300)],
        };
        snapshot
            .hold(PROVIDER, "alpha", Some(CLASS), now, &[], this_host)
            .map(|o| o.reported_by.clone())
    };
    assert_eq!(hold(A, Some(A)), None, "this host's own observation");
    assert_eq!(hold(B, Some(A)), Some(B.to_string()), "a peer's observation");
    assert_eq!(hold("", Some(A)), Some(String::new()), "no reporter named: a peer's");
    assert_eq!(hold(A, None), Some(A.to_string()), "no host to compare: nothing set aside");
    assert_eq!(hold(A, Some("")), Some(A.to_string()), "an empty host id sets nothing aside");

    // A peer's record still holds when this host's own record of the same
    // account sits beside it.
    let both = Snapshot {
        observations: vec![reported(A, T0 + 900), reported(B, T0 + 300)],
    };
    let peer = both
        .hold(PROVIDER, "alpha", Some(CLASS), now, &[], Some(A))
        .unwrap();
    assert_eq!((peer.reported_by.as_str(), peer.resets_at), (B, Some(T0 + 300)));
}

/// A captain answer whose records carry no `reported_by` at all is not a
/// readable fleet: the read fails as a malformed one does, and selection
/// goes by the host's own marks — no hold is guessed onto, or off, a record
/// that cannot say who reported it.
#[test]
fn a_read_whose_records_name_no_reporter_falls_back_to_the_local_rules() {
    let legacy = TestServer::start(|_, _| {
        (
            200,
            json!({"server_epoch": "test", "observations": [{
                "provider": PROVIDER,
                "account": "alpha",
                "model_class": CLASS,
                "kind": "rate_limited",
                "resets_at": T0 + 300,
                "observed_at": T0,
            }]}),
        )
    });
    let captain = Captain {
        url: legacy.url(),
        host_id: A.into(),
    };
    assert!(
        Snapshot::read(&captain).is_err(),
        "a record without its reporter does not parse"
    );
    let a = Host::new(Link::Shared(Some(captain)), &["alpha", "beta"]);
    let _clock = test_clock::pin(T0 + 1);
    assert_eq!(a.chosen(Some(CLASS)), "alpha", "no fleet hold from an unreadable answer");
}
