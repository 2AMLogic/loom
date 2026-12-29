//! One Champion or Guide pass per fleet for an unchanged queue (#18026): two
//! hosts' real dispatchers, each with its own guard and quiet ledger, asking
//! a real captain over a real socket. A temp root has no git remote, so its
//! repo name follows `LOOM_REPO`: they are serial with the tests that set it.

use super::*;
use crate::fleet_dispatch::identity::{Identity, IdentityError, TailnetNode};
use crate::fleet_dispatch::role_pass::RERUN_AFTER;
use crate::fleet_dispatch::roster::Roster;
use crate::fleet_dispatch::server::{Clock, Server};
use crate::fleet_dispatch::table::{Mono, Policy};
use crate::fleet_dispatch::test_server::TestServer;
use crate::role_runner::concurrent_dispatch::{
    admit_root_tick, DecideFn, QueueProbe, RoleDispatcher, RunnerFactory,
};
use crate::role_runner::triggers::{no_trigger_probe, Observation, TriggerLedger};
use crate::role_runner::{read_role_runner_config, InProgressGuard, DEFAULT_ROLES};
use serial_test::serial;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex};

const ROLES: [&str; 2] = ["champion", "guide"];

/// Every root a ratification lane tick ran for. Roots are unique temp dirs,
/// so tests in parallel never read each other's.
static RATIFIED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

pub(in crate::role_runner) fn note_ratification(root: &Path) {
    RATIFIED.lock().unwrap().push(root.to_path_buf());
}

fn ratifications(root: &Path) -> usize {
    RATIFIED
        .lock()
        .unwrap()
        .iter()
        .filter(|r| *r == root)
        .count()
}

// -- the captain ------------------------------------------------------------

struct NoIdentity;

impl Identity for NoIdentity {
    async fn whois(&self, _: std::net::SocketAddr) -> Result<TailnetNode, IdentityError> {
        Err(IdentityError::NotAPeer)
    }
}

#[derive(Default)]
struct StepClock(AtomicU64);

impl Clock for StepClock {
    fn now(&self) -> Mono {
        Mono(Duration::from_secs(self.0.load(Ordering::SeqCst)))
    }
}

struct Captain {
    http: TestServer,
    clock: Arc<StepClock>,
}

fn captain() -> Captain {
    let clock = Arc::new(StepClock::default());
    let server = Arc::new(Server::new(
        NoIdentity,
        clock.clone() as Arc<dyn Clock>,
        Roster::new(std::collections::BTreeMap::new()),
        Policy::default(),
        "e".into(),
    ));
    let http = TestServer::start(move |path, body| {
        let host = body["host_id"].as_str().unwrap().to_string();
        let (reply, _) = server.handle(&host, path, body.to_string().as_bytes());
        (reply.status, serde_json::from_str(&reply.body).unwrap())
    });
    Captain { http, clock }
}

// -- the queue --------------------------------------------------------------

fn row(number: u32, labels: &[&str], updated: &str, pr: bool) -> RestIssue {
    let labels: Vec<_> = labels
        .iter()
        .map(|l| serde_json::json!({ "name": l }))
        .collect();
    let mut raw = serde_json::json!({
        "number": number, "state": "open", "labels": labels, "updated_at": updated,
    });
    if pr {
        raw["pull_request"] = serde_json::json!({});
    }
    serde_json::from_value(raw).unwrap()
}

const T0: &str = "2026-12-01T00:00:00Z";
const T1: &str = "2026-12-02T00:00:00Z";

/// A queue that opens `role`'s gate and never changes by itself.
fn parked_queue(role: &str) -> Vec<RestIssue> {
    if role == "champion" {
        vec![
            row(1, &["loom:epic"], T0, false),
            row(2, &["loom:pr", "loom:operator"], T0, true),
        ]
    } else {
        vec![
            row(1, &["loom:epic"], T0, false),
            row(3, &["loom:issue"], T0, false),
        ]
    }
}

fn listings(role: &str, queue: &[RestIssue]) -> Vec<(&'static str, Vec<RestIssue>)> {
    work_queue_labels(role)
        .unwrap()
        .iter()
        .map(|label| {
            let rows = queue
                .iter()
                .filter(|r| label.split(',').all(|l| r.labels.iter().any(|x| x == l)))
                .cloned()
                .collect();
            (*label, rows)
        })
        .collect()
}

type Queue = Arc<Mutex<Vec<RestIssue>>>;

fn queue_of(role: &str) -> Queue {
    Arc::new(Mutex::new(parked_queue(role)))
}

// -- a host -----------------------------------------------------------------

/// Returns `outcome`; with `hold`, only once the sender side is dropped.
struct Agent {
    outcome: RoleTickOutcome,
    invoked: Arc<AtomicUsize>,
    hold: Option<Arc<Mutex<mpsc::Receiver<()>>>>,
}

impl RoleInvocationRunner for Agent {
    fn invoke(&mut self, _role: &str, _prompt: &str) -> RoleTickOutcome {
        self.invoked.fetch_add(1, Ordering::SeqCst);
        if let Some(hold) = &self.hold {
            let _ = hold.lock().unwrap().recv_timeout(Duration::from_secs(60));
        }
        self.outcome.clone()
    }
}

struct Host {
    dispatcher: RoleDispatcher,
    guard: InProgressGuard,
    invoked: Arc<AtomicUsize>,
    /// Queue-gate probes made, which a full pass skips.
    probed: Arc<AtomicUsize>,
}

struct HostSpec {
    outcome: RoleTickOutcome,
    hold: Option<mpsc::Receiver<()>>,
}

impl Default for HostSpec {
    fn default() -> Self {
        Self {
            outcome: RoleTickOutcome::Success,
            hold: None,
        }
    }
}

fn host(role: &'static str, arbiter: PassArbiter, spec: HostSpec) -> Host {
    let invoked = Arc::new(AtomicUsize::new(0));
    let probed = Arc::new(AtomicUsize::new(0));
    let factory: RunnerFactory = {
        let invoked = Arc::clone(&invoked);
        let hold = spec.hold.map(|rx| Arc::new(Mutex::new(rx)));
        let outcome = spec.outcome;
        Arc::new(move |_| {
            Box::new(Agent {
                outcome: outcome.clone(),
                invoked: Arc::clone(&invoked),
                hold: hold.clone(),
            })
        })
    };
    let probe: QueueProbe = {
        let probed = Arc::clone(&probed);
        Arc::new(move |_, _| {
            probed.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        })
    };
    let decide: DecideFn = Box::new(move |root, in_progress, _| {
        admit_root_tick(
            root,
            role,
            format!("/loom:{role}"),
            in_progress,
            &read_role_runner_config(root),
        )
    });
    let spec = *DEFAULT_ROLES.iter().find(|s| s.name == role).unwrap();
    let dispatcher =
        RoleDispatcher::with_decide(spec, Duration::from_secs(600), factory, probe, None, decide)
            .with_triggers(no_trigger_probe(), Box::leak(Box::new(TriggerLedger::default())))
            .with_pass_arbiter(arbiter);
    let guard = crate::role_runner::new_in_progress_guard();
    guard.set_ceiling(6);
    Host {
        dispatcher,
        guard,
        invoked,
        probed,
    }
}

fn arbiter_at(name: &str, url: &str, queue: &Queue) -> PassArbiter {
    let (url, queue) = (url.to_string(), Arc::clone(queue));
    arbiter(
        name.to_string(),
        move |_| Some(url.clone()),
        move |_, role| Some(queue_fingerprint(role, &listings(role, &queue.lock().unwrap()), &[])),
    )
}

struct Fleet {
    rt: tokio::runtime::Runtime,
    root: tempfile::TempDir,
}

impl Fleet {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".loom")).unwrap();
        std::fs::write(
            root.path().join(".loom/config.json"),
            r#"{"autonomous":{"roleRunner":{"enabled":true}}}"#,
        )
        .unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        Self { rt, root }
    }

    fn start(&self, host: &mut Host) {
        let _enter = self.rt.enter();
        let report = host
            .dispatcher
            .dispatch_tick(vec![self.root.path().to_path_buf()], &host.guard);
        assert_eq!(report.spawned.len(), 1, "the tick was admitted");
    }

    fn finish(&self, host: &mut Host) -> RoleTickOutcome {
        let joined = self
            .rt
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(90), host.dispatcher.join_next()).await
            })
            .expect("a run finished")
            .expect("a run was in flight");
        let outcome = joined.as_ref().unwrap().1.outcome.clone();
        host.dispatcher.handle_joined(joined);
        outcome
    }

    fn tick(&self, host: &mut Host) -> RoleTickOutcome {
        self.start(host);
        self.finish(host)
    }
}

const UNCHANGED: RoleTickOutcome = RoleTickOutcome::QueueUnchanged(PassSkip::Completed);

fn invoked(host: &Host) -> usize {
    host.invoked.load(Ordering::SeqCst)
}

// -- acceptance -------------------------------------------------------------

#[test]
#[serial(loom_config_env, role_tick_ring)]
fn two_hosts_with_an_unchanged_queue_make_one_pass() {
    for role in ROLES {
        let (fleet, captain, queue) = (Fleet::new(), captain(), queue_of(role));
        let url = captain.http.url();
        let mut a = host(role, arbiter_at("a", &url, &queue), HostSpec::default());
        let mut b = host(role, arbiter_at("b", &url, &queue), HostSpec::default());
        assert_eq!(fleet.tick(&mut a), RoleTickOutcome::Success, "{role}");
        // B's first tick is a full pass, as after a restart: it bypasses the
        // queue gate, not the fleet's.
        assert_eq!(fleet.tick(&mut b), UNCHANGED, "{role}");
        assert_eq!(b.probed.load(Ordering::SeqCst), 0, "{role}: a full pass");
        // The fleet's pass satisfies B's quiet ceiling: the next is gated.
        assert_eq!(fleet.tick(&mut b), UNCHANGED, "{role}");
        assert_eq!(b.probed.load(Ordering::SeqCst), 1, "{role}");
        // A single owning host does not repeat itself either.
        assert_eq!(fleet.tick(&mut a), UNCHANGED, "{role}");
        assert_eq!((invoked(&a), invoked(&b)), (1, 0), "{role}");
    }
}

/// One edit to a queue.
type Change = dyn Fn(&mut Vec<RestIssue>);

#[test]
#[serial(loom_config_env, role_tick_ring)]
fn a_changed_row_opens_the_gate_at_once() {
    for role in ROLES {
        let (fleet, captain, queue) = (Fleet::new(), captain(), queue_of(role));
        let url = captain.http.url();
        let mut a = host(role, arbiter_at("a", &url, &queue), HostSpec::default());
        let mut b = host(role, arbiter_at("b", &url, &queue), HostSpec::default());
        assert_eq!(fleet.tick(&mut a), RoleTickOutcome::Success, "{role}");
        let new_hold = |q: &mut Vec<RestIssue>| {
            q.push(row(9, &["loom:blocked", "loom:changes-requested"], T0, true));
        };
        // A push moves the PR's `updated_at`, as any activity on a row does.
        let new_head = |q: &mut Vec<RestIssue>| q[1].updated_at = Some(T1.to_string());
        let relabel = |q: &mut Vec<RestIssue>| q[0].labels.push("loom:important".to_string());
        let changes: [&Change; 3] = [&new_hold, &new_head, &relabel];
        for (n, change) in changes.iter().enumerate() {
            change(&mut queue.lock().unwrap());
            assert_eq!(fleet.tick(&mut b), RoleTickOutcome::Success, "{role} change {n}");
            assert_eq!(fleet.tick(&mut a), UNCHANGED, "{role} change {n}");
        }
        assert_eq!((invoked(&a), invoked(&b)), (1, 3), "{role}");
    }
}

#[test]
#[serial(loom_config_env, role_tick_ring)]
fn an_unchanged_queue_still_gets_a_pass_after_the_long_interval() {
    for role in ROLES {
        let (fleet, captain, queue) = (Fleet::new(), captain(), queue_of(role));
        let url = captain.http.url();
        let mut a = host(role, arbiter_at("a", &url, &queue), HostSpec::default());
        let mut b = host(role, arbiter_at("b", &url, &queue), HostSpec::default());
        assert_eq!(fleet.tick(&mut a), RoleTickOutcome::Success, "{role}");
        captain
            .clock
            .0
            .store(RERUN_AFTER.as_secs() - 1, Ordering::SeqCst);
        assert_eq!(fleet.tick(&mut b), UNCHANGED, "{role}");
        captain
            .clock
            .0
            .store(RERUN_AFTER.as_secs(), Ordering::SeqCst);
        assert_eq!(fleet.tick(&mut b), RoleTickOutcome::Success, "{role}");
        assert_eq!(fleet.tick(&mut a), UNCHANGED, "{role}");
    }
}

#[test]
#[serial(loom_config_env, role_tick_ring)]
fn overlapping_ticks_make_one_pass() {
    for role in ROLES {
        let (fleet, captain, queue) = (Fleet::new(), captain(), queue_of(role));
        let url = captain.http.url();
        let (release, hold) = mpsc::channel();
        let held = HostSpec {
            hold: Some(hold),
            ..HostSpec::default()
        };
        let mut a = host(role, arbiter_at("a", &url, &queue), held);
        let mut b = host(role, arbiter_at("b", &url, &queue), HostSpec::default());
        fleet.start(&mut a);
        let asked = std::time::Instant::now();
        while invoked(&a) == 0 {
            assert!(asked.elapsed() < Duration::from_secs(60), "{role}: A never started");
            std::thread::sleep(Duration::from_millis(5));
        }
        let skipped = fleet.tick(&mut b);
        assert_eq!(skipped, RoleTickOutcome::QueueUnchanged(PassSkip::InFlight), "{role}");
        // A pass still in flight does not satisfy B's quiet ceiling.
        assert!(!skipped.done_by_fleet());
        drop(release);
        assert_eq!(fleet.finish(&mut a), RoleTickOutcome::Success, "{role}");
        assert_eq!(fleet.tick(&mut b), UNCHANGED, "{role}");
        assert_eq!(b.probed.load(Ordering::SeqCst), 0, "{role}: still a full pass");
        assert_eq!((invoked(&a), invoked(&b)), (1, 0), "{role}");
    }
}

#[test]
#[serial(loom_config_env, role_tick_ring)]
fn a_failed_pass_does_not_suppress_the_next() {
    for role in ROLES {
        let (fleet, captain, queue) = (Fleet::new(), captain(), queue_of(role));
        let url = captain.http.url();
        let failing = HostSpec {
            outcome: RoleTickOutcome::Failure("boom".into()),
            hold: None,
        };
        let mut a = host(role, arbiter_at("a", &url, &queue), failing);
        let mut b = host(role, arbiter_at("b", &url, &queue), HostSpec::default());
        assert!(matches!(fleet.tick(&mut a), RoleTickOutcome::Failure(_)), "{role}");
        assert_eq!(fleet.tick(&mut b), RoleTickOutcome::Success, "{role}");
    }
}

#[test]
#[serial(loom_config_env, role_tick_ring)]
fn without_a_usable_captain_every_host_passes() {
    let old = TestServer::start(|_, _| (404, serde_json::json!({"server_epoch": "e0"})));
    let (old_url, dead_url) = (old.url(), TestServer::dead_url());
    let good = captain();
    let good_url = good.http.url();
    for role in ROLES {
        let fleet = Fleet::new();
        let queue = queue_of(role);
        let disabled = |name: &str| {
            arbiter(name.to_string(), crate::fleet_dispatch::worker::endpoint, |_, _| {
                Some("q".into())
            })
        };
        let unreadable = |name: &str| {
            let url = good_url.clone();
            arbiter(name.to_string(), move |_| Some(url.clone()), |_, _| None)
        };
        let cases: [(&str, [PassArbiter; 2]); 4] = [
            ("disabled", [disabled("a"), disabled("b")]),
            (
                "unreachable",
                [
                    arbiter_at("a", &dead_url, &queue),
                    arbiter_at("b", &dead_url, &queue),
                ],
            ),
            (
                "no route",
                [
                    arbiter_at("a", &old_url, &queue),
                    arbiter_at("b", &old_url, &queue),
                ],
            ),
            ("unreadable queue", [unreadable("a"), unreadable("b")]),
        ];
        for (case, arbiters) in cases {
            for arbiter in arbiters {
                let mut h = host(role, arbiter, HostSpec::default());
                assert_eq!(fleet.tick(&mut h), RoleTickOutcome::Success, "{role}: {case}");
            }
        }
    }
    assert!(good.http.requests().is_empty(), "no fingerprint, no call");
    assert!(!old.requests().is_empty(), "the old captain was asked");
}

#[test]
#[serial(loom_config_env, role_tick_ring)]
fn a_skip_has_its_own_reason_frees_the_slot_and_still_ratifies() {
    for role in ROLES {
        let (fleet, captain, queue) = (Fleet::new(), captain(), queue_of(role));
        let url = captain.http.url();
        let mut a = host(role, arbiter_at("a", &url, &queue), HostSpec::default());
        let mut b = host(role, arbiter_at("b", &url, &queue), HostSpec::default());
        fleet.tick(&mut a);
        let before = ratifications(fleet.root.path());
        let skipped = fleet.tick(&mut b);
        assert_eq!(skipped, UNCHANGED, "{role}");
        let lane_ticks = usize::from(role == "champion");
        assert_eq!(ratifications(fleet.root.path()) - before, lane_ticks, "{role}");

        let (result, detail) = crate::role_tick_telemetry::classify(&skipped);
        assert_eq!(result, crate::telemetry::RoleTickResult::SkippedQueueUnchanged);
        assert_eq!(detail.as_deref(), Some("queue-unchanged"));
        assert!(!result.spawned() && !skipped.is_success() && skipped.queue_skip());
        assert_eq!(
            serde_json::to_value(result).unwrap(),
            serde_json::json!("skipped_queue_unchanged")
        );
    }
}

/// Guide's event trigger (#10816) watches only the ready/backlog set, which a
/// new blocked PR does not move.
#[test]
#[serial(loom_config_env, role_tick_ring)]
fn an_event_triggered_guide_follows_the_fleets_gate() {
    let (fleet, captain, queue) = (Fleet::new(), captain(), queue_of("guide"));
    std::fs::write(
        fleet.root.path().join(".loom/config.json"),
        r#"{"autonomous":{"roleRunner":{"enabled":true,"eventTriggers":{"enabled":true}}}}"#,
    )
    .unwrap();
    let url = captain.http.url();
    let guide = |arbiter| {
        let mut h = host("guide", arbiter, HostSpec::default());
        h.dispatcher = h.dispatcher.with_triggers(
            Arc::new(|_, _| Observation::Fingerprint("stable ready set".into())),
            Box::leak(Box::new(TriggerLedger::default())),
        );
        h
    };
    let mut a = guide(arbiter_at("a", &url, &queue));
    assert_eq!(fleet.tick(&mut a), RoleTickOutcome::Success);
    assert_eq!(fleet.tick(&mut a), UNCHANGED);
    queue
        .lock()
        .unwrap()
        .push(row(9, &["loom:blocked"], T0, true));
    assert_eq!(fleet.tick(&mut a), RoleTickOutcome::Success, "a new blocked PR");
    captain
        .clock
        .0
        .store(RERUN_AFTER.as_secs(), Ordering::SeqCst);
    assert_eq!(fleet.tick(&mut a), RoleTickOutcome::Success, "six hours on");
    assert_eq!(invoked(&a), 3);
    // With no usable captain the local trigger decides, as before.
    let mut alone = guide(arbiter_at("c", &TestServer::dead_url(), &queue));
    assert_eq!(fleet.tick(&mut alone), RoleTickOutcome::Success);
    assert_eq!(fleet.tick(&mut alone), RoleTickOutcome::QueueEmpty);
}

#[test]
#[serial(loom_config_env)]
fn a_refusal_without_a_known_reason_runs_the_pass() {
    for body in [
        serde_json::json!({"server_epoch": "e", "granted": false}),
        serde_json::json!({"server_epoch": "e", "granted": false, "reason": "other"}),
    ] {
        let odd = TestServer::start(move |_, _| (200, body.clone()));
        let request = RolePassRequest {
            host_id: "a".into(),
            repo: "o/r".into(),
            role: "guide".into(),
            fingerprint: "q".into(),
        };
        assert!(matches!(begin_at(&odd.url(), request), PassClaim::Run(None)));
    }
}

/// The idle edge (#4364) is a second way onto the same pass.
#[test]
#[serial(loom_config_env)]
fn an_idle_edge_run_of_an_unchanged_queue_spawns_nothing() {
    let (fleet, captain, queue) = (Fleet::new(), captain(), queue_of("champion"));
    let url = captain.http.url();
    let run = |name: &str| {
        let invoked = Arc::new(AtomicUsize::new(0));
        let mut agent = Agent {
            outcome: RoleTickOutcome::Success,
            invoked: Arc::clone(&invoked),
            hold: None,
        };
        let outcome = idle_tick(
            &arbiter_at(name, &url, &queue),
            &mut agent,
            fleet.root.path(),
            "champion",
            "/loom:champion --non-item",
            Duration::from_secs(600),
        );
        (outcome, invoked.load(Ordering::SeqCst))
    };
    assert_eq!(run("a"), (RoleTickOutcome::Success, 1));
    let before = ratifications(fleet.root.path());
    assert_eq!(run("b"), (UNCHANGED, 0));
    assert_eq!(ratifications(fleet.root.path()) - before, 1);
}

#[test]
fn the_fingerprint_reads_only_the_rows_that_open_the_gate() {
    let of = |queue: &[RestIssue]| queue_fingerprint("champion", &listings("champion", queue), &[]);
    let parked = parked_queue("champion");
    let base = of(&parked);
    // A mergeable PR is a step's work, and row order and the timestamp's
    // spelling say nothing.
    let mut same = parked.clone();
    same.reverse();
    same.push(row(8, &["loom:pr"], T1, true));
    same[0].updated_at = Some("2026-12-01T00:00:00+00:00".to_string());
    assert_eq!(of(&same), base);
    // A lifted hold leaves the queue.
    let mut lifted = parked;
    lifted[1].labels = vec!["loom:pr".to_string()];
    assert_ne!(of(&lifted), base);
    // Guide's backlog is a set of numbers.
    let guide = |backlog: &[u32]| queue_fingerprint("guide", &[], backlog);
    assert_eq!(guide(&[2, 1, 2]), guide(&[1, 2]));
    assert_ne!(guide(&[1]), guide(&[1, 2]));
}
