//! Tests for concurrent per-`(repository, role)` dispatch (#9391).
//!
//! Most tests inject a narrow per-root decision (`admit_root_tick` against the
//! root's own config) so they do not depend on the `LOOM_ROLE_RUNNER` env
//! tier; the one test that drives the production decision is `#[serial]`,
//! like the `decide_root_tick_*` tests it mirrors. Tests that reap through
//! the #4349 log dedup write the process-global tick ring, so they hold
//! `#[serial(role_tick_ring)]`.

use super::*;
use serial_test::serial;
use std::sync::atomic::AtomicUsize;
use std::sync::Condvar;

// -- fixtures ---------------------------------------------------------------

fn spec(name: &'static str) -> RoleSpec {
    *DEFAULT_ROLES
        .iter()
        .find(|s| s.name == name)
        .expect("role is in DEFAULT_ROLES")
}

fn workspace(config: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".loom")).unwrap();
    std::fs::write(tmp.path().join(".loom").join("config.json"), config).unwrap();
    tmp
}

const ENABLED: &str = r#"{"autonomous":{"roleRunner":{"enabled":true}}}"#;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// Admission only, against each root's own config — no enablement/shard
/// prefix, so no env dependence.
fn admit_only(role: &'static str) -> DecideFn {
    Box::new(move |root, in_progress, _| {
        admit_root_tick(
            root,
            role,
            format!("/loom:{role}"),
            in_progress,
            &read_role_runner_config(root),
        )
    })
}

fn queue_has_work() -> QueueProbe {
    Arc::new(|_, _| Ok(true))
}

fn dispatcher(role: &'static str, factory: RunnerFactory, decide: DecideFn) -> RoleDispatcher {
    RoleDispatcher::with_decide(
        spec(role),
        Duration::from_secs(300),
        factory,
        queue_has_work(),
        None,
        decide,
    )
}

fn join_one(
    rt: &tokio::runtime::Runtime,
    d: &mut RoleDispatcher,
) -> Result<(Id, FinishedRun), JoinError> {
    rt.block_on(async { tokio::time::timeout(Duration::from_secs(30), d.join_next()).await })
        .expect("a run finished within 30s")
        .expect("a run was in flight")
}

/// A runner that returns a fixed outcome.
struct FixedRunner(RoleTickOutcome, Arc<AtomicUsize>);

impl RoleInvocationRunner for FixedRunner {
    fn invoke(&mut self, _role: &str, _prompt: &str) -> RoleTickOutcome {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.clone()
    }
}

/// An N-party latch: each invocation arrives, then waits until all N have
/// arrived. Under the pre-#9391 serial `await` the first arrival is alone,
/// so it times out and reports `Failure`.
struct LatchRunner {
    latch: Arc<(Mutex<usize>, Condvar)>,
    parties: usize,
    timeout: Duration,
}

impl RoleInvocationRunner for LatchRunner {
    fn invoke(&mut self, _role: &str, _prompt: &str) -> RoleTickOutcome {
        let (lock, cvar) = &*self.latch;
        let mut arrived = lock.lock().unwrap();
        *arrived += 1;
        cvar.notify_all();
        let (arrived, timeout) = cvar
            .wait_timeout_while(arrived, self.timeout, |n| *n < self.parties)
            .unwrap();
        if timeout.timed_out() {
            RoleTickOutcome::Failure(format!(
                "latch timed out with {} of {} arrived",
                *arrived, self.parties
            ))
        } else {
            RoleTickOutcome::Success
        }
    }
}

/// A gate that blocked runners wait on until `open`.
///
/// The wait's timeout is only a backstop against a hung test, never the
/// thing a test relies on: every test opens its gates explicitly, and holds
/// an [`OpenOnDrop`] so a failed assertion releases them too. It is long
/// because a loaded host (the 6 x 8 stress loop) has taken over 50 s to get
/// from spawn to `open`, and a timed-out wait lets a "still running" root
/// finish early (`ac2_…` failed that way at a 30 s timeout).
#[derive(Clone, Default)]
struct Gate(Arc<(Mutex<bool>, Condvar)>);

impl Gate {
    fn wait(&self) {
        let (lock, cvar) = &*self.0;
        let open = lock.lock().unwrap();
        let _open = cvar
            .wait_timeout_while(open, Duration::from_secs(600), |o| !*o)
            .unwrap();
    }
    fn open(&self) {
        let (lock, cvar) = &*self.0;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
}

/// Opens its gate when dropped, so a failed assertion (or a `join_one`
/// timeout) cannot leave a run blocked on it until the backstop timeout.
struct OpenOnDrop(Gate);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        self.0.open();
    }
}

/// Blocks on the gate paired with its root, if any; otherwise returns at once.
struct GatedRunner {
    root: PathBuf,
    gates: Arc<Vec<(PathBuf, Gate)>>,
}

impl RoleInvocationRunner for GatedRunner {
    fn invoke(&mut self, _role: &str, _prompt: &str) -> RoleTickOutcome {
        if let Some((_, gate)) = self.gates.iter().find(|(r, _)| *r == self.root) {
            gate.wait();
        }
        RoleTickOutcome::Success
    }
}

/// Every root in `blocked` waits on the one `gate`.
fn gated_factory(blocked: Vec<PathBuf>, gate: Gate) -> RunnerFactory {
    gated_factory_per_root(blocked.into_iter().map(|r| (r, gate.clone())).collect())
}

/// Each listed root waits on its own gate; the rest return at once.
fn gated_factory_per_root(gates: Vec<(PathBuf, Gate)>) -> RunnerFactory {
    let gates = Arc::new(gates);
    Arc::new(move |root| {
        Box::new(GatedRunner {
            root,
            gates: Arc::clone(&gates),
        })
    })
}

/// Why the fairness tests gate their runs: a run's guard (its budget/ceiling
/// slot) is released when its blocking task returns, which can happen while
/// `dispatch_tick` is still walking the roots. An instant run admitted early
/// in the walk could then free its slot and let a later root in the same
/// tick be admitted too, so an exact `spawned` list flakes under load
/// (#12325). Holding each tick's runs until `dispatch_tick` has returned
/// keeps every slot taken for the whole walk; no timeout is involved.
///
/// A gate per tick: runs read the current one when they start, and the test
/// swaps in a fresh gate only after the previous tick's runs are all joined.
#[derive(Clone, Default)]
struct TickGate(Arc<Mutex<Gate>>);

impl TickGate {
    fn current(&self) -> Gate {
        self.0.lock().unwrap().clone()
    }
    fn next(&self) {
        *self.0.lock().unwrap() = Gate::default();
    }
    fn factory(&self) -> RunnerFactory {
        let tick = self.clone();
        Arc::new(move |_| Box::new(TickGatedRunner(tick.current())))
    }
}

struct TickGatedRunner(Gate);

impl RoleInvocationRunner for TickGatedRunner {
    fn invoke(&mut self, _role: &str, _prompt: &str) -> RoleTickOutcome {
        self.0.wait();
        RoleTickOutcome::Success
    }
}

// -- AC1: concurrent across repositories -----------------------------------

fn latch_factory(parties: usize, timeout: Duration) -> RunnerFactory {
    let latch = Arc::new((Mutex::new(0usize), Condvar::new()));
    Arc::new(move |_| {
        Box::new(LatchRunner {
            latch: Arc::clone(&latch),
            parties,
            timeout,
        })
    })
}

/// AC1: three enabled roots' judge runs are all in flight at once. The runner
/// is a 3-party latch, so a serial loop (await each root before the next)
/// would leave the first run alone until its latch timed out — see the
/// control test below.
#[test]
fn ac1_one_tick_runs_three_repositories_concurrently() {
    let rt = runtime();
    let _enter = rt.enter();
    let roots: Vec<tempfile::TempDir> = (0..3).map(|_| workspace(ENABLED)).collect();
    let factory = latch_factory(3, Duration::from_secs(10));
    let mut d = dispatcher("judge", factory, admit_only("judge"));
    let in_progress = new_in_progress_guard();

    let report =
        d.dispatch_tick(roots.iter().map(|t| t.path().to_path_buf()).collect(), &in_progress);
    assert_eq!(report.spawned.len(), 3, "all three roots admitted in one tick");
    assert_eq!(d.in_flight_len(), 3);

    for _ in 0..3 {
        let (_, run) = join_one(&rt, &mut d).unwrap();
        assert_eq!(
            run.outcome,
            RoleTickOutcome::Success,
            "every run must meet the other two at the latch — they ran concurrently"
        );
    }
    assert_eq!(active_run_count(&in_progress), 0, "every guard released on completion");
}

/// Control for AC1: the same latch driven in the pre-#9391 serial shape (each
/// root's run awaited before the next starts) times out, so the AC1 test
/// really does distinguish concurrent from serial dispatch.
#[test]
fn ac1_control_the_latch_times_out_under_serial_dispatch() {
    let rt = runtime();
    let _enter = rt.enter();
    let roots: Vec<tempfile::TempDir> = (0..3).map(|_| workspace(ENABLED)).collect();
    let factory = latch_factory(3, Duration::from_millis(300));
    let mut d = dispatcher("judge", factory, admit_only("judge"));
    let in_progress = new_in_progress_guard();
    let mut outcomes = Vec::new();
    for root in &roots {
        d.dispatch_tick(vec![root.path().to_path_buf()], &in_progress);
        outcomes.push(join_one(&rt, &mut d).unwrap().1.outcome);
    }
    assert!(
        matches!(&outcomes[0], RoleTickOutcome::Failure(m) if m.contains("latch timed out")),
        "serial dispatch leaves the first run alone at the latch: {outcomes:?}"
    );
}

// -- AC2: one instance per (repository, role) -------------------------------

/// AC2, through the production decision: while root A's judge run is still
/// in flight, the next tick refuses A as in progress and admits B and C again.
#[test]
#[serial]
fn ac2_a_root_still_in_flight_is_refused_and_the_others_are_admitted() {
    let prev = std::env::var(ROLE_RUNNER_ENABLE_ENV).ok();
    std::env::remove_var(ROLE_RUNNER_ENABLE_ENV);
    let rt = runtime();
    let _enter = rt.enter();
    let (a, b, c) = (workspace(ENABLED), workspace(ENABLED), workspace(ENABLED));
    let roots = vec![
        a.path().to_path_buf(),
        b.path().to_path_buf(),
        c.path().to_path_buf(),
    ];
    let gate = Gate::default();
    let mut d = RoleDispatcher::with_decide(
        spec("judge"),
        Duration::from_secs(300),
        gated_factory(vec![a.path().to_path_buf()], gate.clone()),
        queue_has_work(),
        None,
        production_decide(spec("judge")),
    );
    let in_progress = new_in_progress_guard();
    let _open = OpenOnDrop(gate.clone());

    let first = d.dispatch_tick(roots.clone(), &in_progress);
    // B and C finish; A stays blocked.
    let finished: Vec<PathBuf> = (0..2)
        .map(|_| join_one(&rt, &mut d).unwrap().1.root)
        .collect();
    let second = d.dispatch_tick(roots.clone(), &in_progress);
    let a_still_running = d.in_flight_len();
    gate.open();
    while d.in_flight_len() > 0 {
        join_one(&rt, &mut d).unwrap();
    }
    match prev {
        Some(v) => std::env::set_var(ROLE_RUNNER_ENABLE_ENV, v),
        None => std::env::remove_var(ROLE_RUNNER_ENABLE_ENV),
    }

    assert_eq!(first.spawned, roots, "first tick admits every root");
    assert!(!finished.contains(&roots[0]), "A is the one still blocked");
    assert_eq!(second.in_progress, vec![roots[0].clone()], "A refused as in progress");
    assert_eq!(second.spawned, roots[1..].to_vec(), "B and C admitted again");
    assert_eq!(a_still_running, 3, "no second instance of A was spawned");
}

// -- AC3: different roles in the same repository ----------------------------

/// AC3: judge and doctor on the same root are admitted at the same time — the
/// guard key is `(root, role)` and no role declares exclusivity.
#[test]
fn ac3_judge_and_doctor_run_in_the_same_repository_at_once() {
    let root = workspace(ENABLED);
    let in_progress = new_in_progress_guard();
    let config = read_role_runner_config(root.path());
    let judge = admit_root_tick(root.path(), "judge", "/loom:judge".into(), &in_progress, &config);
    let doctor =
        admit_root_tick(root.path(), "doctor", "/loom:doctor".into(), &in_progress, &config);
    assert!(matches!(judge, RootTickDecision::Admit { .. }));
    assert!(matches!(doctor, RootTickDecision::Admit { .. }));
    assert_eq!(active_run_count(&in_progress), 2);
}

// -- AC4: per-role budget ----------------------------------------------------

/// AC4: with `roleMaxConcurrent.judge = 2`, the third judge is refused with
/// `RoleBudgetReached` while curator on another root is still admitted; the
/// host ceiling still binds across every role together.
#[test]
fn ac4_role_budget_refuses_the_third_judge_but_not_another_role() {
    let set = new_in_progress_guard();
    let root = |n: u8| PathBuf::from(format!("/tmp/loom-9391-budget-{n}"));
    let _j1 = RoleRunGuard::admit_with_role_budget(set.clone(), root(1), "judge", 4, 2)
        .into_guard()
        .unwrap();
    let _j2 = RoleRunGuard::admit_with_role_budget(set.clone(), root(2), "judge", 4, 2)
        .into_guard()
        .unwrap();
    match RoleRunGuard::admit_with_role_budget(set.clone(), root(3), "judge", 4, 2) {
        RoleAdmission::RoleBudgetReached {
            role,
            active,
            budget,
        } => {
            assert_eq!((role, active, budget), ("judge", 2, 2));
        }
        other => panic!("expected RoleBudgetReached, got {other:?}"),
    }
    let _c = RoleRunGuard::admit_with_role_budget(set.clone(), root(4), "curator", 4, 2)
        .into_guard()
        .expect("curator has its own budget");
    let _d = RoleRunGuard::admit_with_role_budget(set.clone(), root(5), "doctor", 4, 2)
        .into_guard()
        .expect("fourth run fits the host ceiling of 4");
    // Host ceiling (4) now full: checked before the role budget.
    assert!(matches!(
        RoleRunGuard::admit_with_role_budget(set.clone(), root(6), "champion", 4, 2),
        RoleAdmission::CeilingReached {
            active: 4,
            ceiling: 4
        }
    ));
    // InProgress is checked first of all.
    assert!(matches!(
        RoleRunGuard::admit_with_role_budget(set, root(1), "judge", 4, 2),
        RoleAdmission::InProgress
    ));
}

/// AC4 through config: `roleMaxConcurrent.judge = 2` read from the root's own
/// config becomes a `Refused(RoleBudget)` decision for the third judge.
#[test]
fn ac4_role_budget_is_read_from_config_by_the_tick_decision() {
    let cfg = r#"{"autonomous":{"roleRunner":{"enabled":true,"roleMaxConcurrent":{"judge":2}}}}"#;
    let roots: Vec<tempfile::TempDir> = (0..4).map(|_| workspace(cfg)).collect();
    let in_progress = new_in_progress_guard();
    let mut held = Vec::new();
    for t in &roots[..2] {
        let config = read_role_runner_config(t.path());
        held.push(admit_root_tick(t.path(), "judge", "/loom:judge".into(), &in_progress, &config));
    }
    let config = read_role_runner_config(roots[2].path());
    let third =
        admit_root_tick(roots[2].path(), "judge", "/loom:judge".into(), &in_progress, &config);
    assert!(matches!(
        third,
        RootTickDecision::Refused(LimitRefusal::RoleBudget {
            active: 2,
            budget: 2
        })
    ));
    let curator =
        admit_root_tick(roots[3].path(), "curator", "/loom:curator".into(), &in_progress, &config);
    assert!(matches!(curator, RootTickDecision::Admit { .. }));
}

/// AC4: idle-edge admissions (`plan_idle_runs`) count against the same
/// per-role budget as interval ticks.
#[test]
#[serial]
fn ac4_idle_edge_runs_count_against_the_role_budget() {
    let prev = std::env::var(ROLE_RUNNER_ENABLE_ENV).ok();
    std::env::remove_var(ROLE_RUNNER_ENABLE_ENV);
    let root = workspace(r#"{"autonomous":{"roleRunner":{"roleMaxConcurrent":{"judge":1}}}}"#);
    let set = new_in_progress_guard();
    // An interval judge run elsewhere already holds the whole budget of 1.
    let _held = RoleRunGuard::admit_with_role_budget(
        set.clone(),
        PathBuf::from("/tmp/loom-9391-idle-other"),
        "judge",
        7,
        1,
    )
    .into_guard()
    .unwrap();
    let config = RoleRunnerConfig {
        enabled: Some(true),
        on_idle: Some(vec!["judge".to_string()]),
        ..RoleRunnerConfig::default()
    };
    let mut trigger = IdleTrigger::new();
    let now = Instant::now();
    let _ = plan_idle_runs(&mut trigger, &set, root.path(), &config, false, false, now);
    let fired = plan_idle_runs(&mut trigger, &set, root.path(), &config, true, false, now);
    match prev {
        Some(v) => std::env::set_var(ROLE_RUNNER_ENABLE_ENV, v),
        None => std::env::remove_var(ROLE_RUNNER_ENABLE_ENV),
    }
    assert!(fired.is_empty(), "the idle judge must be refused by the judge budget of 1");
    assert_eq!(active_run_count(&set), 1);
}

// -- AC5: budget resolution --------------------------------------------------

#[test]
fn ac5_role_max_concurrent_parses_per_entry() {
    let block = serde_json::json!({
        "roleMaxConcurrent": {
            "judge": 2,
            " Doctor ": 4,
            "curator": 0,
            "champion": -1,
            "guide": "3",
            "auditor": 1.5,
            "not-a-role": 5,
            "": 9
        }
    });
    let parsed = parse_role_max_concurrent(&block);
    assert_eq!(
        parsed,
        BTreeMap::from([
            ("doctor".to_string(), 4),
            ("judge".to_string(), 2),
            ("not-a-role".to_string(), 5),
        ]),
        "valid entries kept (keys trimmed + lower-cased); zero, negative, non-integer and \
         blank-key entries dropped per entry"
    );
    assert!(parse_role_max_concurrent(&serde_json::json!({})).is_empty());
    assert!(parse_role_max_concurrent(&serde_json::json!({"roleMaxConcurrent": [1]})).is_empty());
}

#[test]
fn ac5_role_budget_resolution_defaults_and_clamps() {
    assert_eq!(default_role_max_concurrent(7), 3, "half the default ceiling");
    assert_eq!(default_role_max_concurrent(1), 1, "never zero");
    assert_eq!(default_role_max_concurrent(2), 1);

    let budgets = BTreeMap::from([
        ("judge".to_string(), 2),
        ("champion".to_string(), 50),
        ("not-a-role".to_string(), 1),
    ]);
    assert_eq!(resolve_role_max_concurrent(&budgets, "judge", 7), 2, "configured value");
    assert_eq!(
        resolve_role_max_concurrent(&budgets, "curator", 7),
        3,
        "absent ⇒ max(1, ceiling/2)"
    );
    assert_eq!(
        resolve_role_max_concurrent(&budgets, "champion", 7),
        7,
        "clamped to the ceiling"
    );
    assert_eq!(
        resolve_role_max_concurrent(&budgets, "doctor", 7),
        3,
        "an unknown role key does not affect known roles"
    );
    assert_eq!(resolve_role_max_concurrent(&BTreeMap::new(), "judge", 1), 1);
}

#[test]
fn ac5_role_max_concurrent_is_read_from_the_roots_config() {
    let root = workspace(r#"{"autonomous":{"roleRunner":{"roleMaxConcurrent":{"JUDGE":2}}}}"#);
    assert_eq!(
        read_role_max_concurrent(root.path()),
        BTreeMap::from([("judge".to_string(), 2)])
    );
    let absent = workspace(ENABLED);
    assert!(read_role_max_concurrent(absent.path()).is_empty());
}

// -- AC6: empty-queue gating ---------------------------------------------------

fn gate_outcome(role: &'static str, probe: QueueProbe) -> (RoleTickOutcome, usize) {
    let root = workspace(ENABLED);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut runner = FixedRunner(RoleTickOutcome::Success, Arc::clone(&calls));
    let outcome = run_gated(
        &mut runner,
        Some(&probe),
        root.path(),
        role,
        "/loom:x",
        Duration::from_secs(300),
        None,
    )
    .map_or(RoleTickOutcome::QueueEmpty, |run| run.outcome);
    (outcome, calls.load(Ordering::SeqCst))
}

#[test]
fn ac6_judge_with_an_empty_queue_spawns_nothing() {
    let (outcome, invoked) = gate_outcome("judge", Arc::new(|_, _| Ok(false)));
    assert_eq!(outcome, RoleTickOutcome::QueueEmpty);
    assert_eq!(invoked, 0, "no agent spawned for an empty queue");
    assert!(!outcome.is_success());
    assert_eq!(
        crate::role_tick_telemetry::classify(&outcome).0,
        crate::telemetry::RoleTickResult::SkippedQueueEmpty
    );
    assert!(!crate::telemetry::RoleTickResult::SkippedQueueEmpty.spawned());
}

#[test]
fn ac6_a_non_empty_queue_dispatches_and_a_listing_error_fails_open() {
    let (outcome, invoked) = gate_outcome("doctor", Arc::new(|_, _| Ok(true)));
    assert_eq!((outcome, invoked), (RoleTickOutcome::Success, 1));
    let (outcome, invoked) = gate_outcome("judge", Arc::new(|_, _| Err("gh: 502".to_string())));
    assert_eq!((outcome, invoked), (RoleTickOutcome::Success, 1), "listing error ⇒ dispatch");
}

#[test]
fn ac6_ungated_roles_ignore_the_queue_probe() {
    assert_eq!(work_queue_labels("judge"), Some(&["loom:review-requested"][..]));
    assert_eq!(work_queue_labels("doctor"), Some(&["loom:changes-requested"][..]));
    assert_eq!(work_queue_labels("champion"), Some(CHAMPION_QUEUE_LABELS));
    assert_eq!(work_queue_labels("guide"), Some(GUIDE_QUEUE_LABELS));
    for role in ["curator", "auditor", "hermit"] {
        assert_eq!(work_queue_labels(role), None, "{role} stays ungated");
        let (outcome, invoked) = gate_outcome(role, Arc::new(|_, _| Ok(false)));
        assert_eq!((outcome, invoked), (RoleTickOutcome::Success, 1), "{role} dispatched");
    }
}

// -- queue kind: a REST issues listing returns PRs too (#9929) -------------

/// A listing row, PR or issue, carrying `labels`.
fn row(number: u32, is_pr: bool, labels: &[&str]) -> crate::forge_listing::RestIssue {
    crate::forge_listing::RestIssue {
        number,
        title: None,
        labels: labels.iter().map(|l| (*l).to_string()).collect(),
        created_at: None,
        updated_at: None,
        closed_at: None,
        state: "open".to_string(),
        body: None,
        author: None,
        author_association: None,
        is_pull_request: is_pr,
        comments: Some(0),
        open_sub_issues: None,
        labels_at: None,
        draft: false,
    }
}

#[test]
fn queue_label_kinds_follow_the_pr_lifecycle_labels() {
    for label in ["loom:review-requested", "loom:changes-requested", "loom:pr"] {
        assert!(queue_label_holds_prs(label), "{label} is a PR queue");
    }
    for label in [
        "loom:issue",
        "loom:triage",
        "loom:curated",
        "loom:curating",
        "loom:building",
        "loom:blocked",
    ] {
        assert!(!queue_label_holds_prs(label), "{label} is an issue queue");
    }
}

/// Regression for #9929: the queue gate reads the REST issues listing, which
/// returns pull requests alongside issues. A row of the WRONG lifecycle must
/// never satisfy the gate — the same issue/PR conflation that let a pull
/// request be picked up as a curation candidate and labeled `loom:curating` /
/// `loom:curated`.
#[test]
fn queue_work_is_decided_on_rows_of_the_queues_own_kind() {
    // Judge's queue is PRs: a PR row counts, an ISSUE row carrying the same
    // label does not.
    assert!(queue_rows_have_work(
        "loom:review-requested",
        &[row(306, true, &["loom:review-requested"])]
    ));
    assert!(!queue_rows_have_work(
        "loom:review-requested",
        &[row(42, false, &["loom:review-requested"])]
    ));

    // An issue queue is the mirror: a PR row must not stand in for issue work.
    assert!(!queue_rows_have_work("loom:issue", &[row(306, true, &["loom:issue"])]));
    assert!(queue_rows_have_work("loom:issue", &[row(42, false, &["loom:issue"])]));

    // A mixed listing is satisfied by the row of the right kind, either way.
    let mixed = [
        row(42, false, &["loom:issue"]),
        row(306, true, &["loom:pr"]),
    ];
    assert!(queue_rows_have_work("loom:review-requested", &mixed));
    assert!(queue_rows_have_work("loom:issue", &mixed));

    // An empty listing is empty for every queue.
    assert!(!queue_rows_have_work("loom:review-requested", &[]));
    assert!(!queue_rows_have_work("loom:issue", &[]));
}

/// AC6: `QueueEmpty` never enters the #4349 fail/recover edge — a root that
/// was failing stays failing (no false "recovered"), and one that was not
/// does not become failing.
#[test]
#[serial(role_tick_ring)]
fn ac6_queue_empty_is_not_a_failure_and_leaves_the_fail_edge_alone() {
    let root = PathBuf::from("/tmp/loom-9391-queue-empty");
    assert_eq!(
        classify_root_tick_log(
            &RoleTickOutcome::QueueEmpty,
            Duration::ZERO,
            true,
            false,
            false,
            false
        ),
        RootTickLogAction::QueueEmpty
    );
    assert!(!RootTickLogAction::QueueEmpty.is_failing());
    let mut failing = HashMap::from([(root.clone(), true)]);
    let (mut a, mut b, mut c) = (HashMap::new(), HashMap::new(), HashMap::new());
    log_outcome_for_root_deduped(
        "judge",
        &root,
        &RoleTickOutcome::QueueEmpty,
        Duration::ZERO,
        &mut failing,
        &mut a,
        &mut b,
        &mut c,
    );
    assert_eq!(failing.get(&root), Some(&true), "fail state untouched");
    assert!(a.is_empty() && b.is_empty() && c.is_empty());
}

// -- AC7: completion bookkeeping -----------------------------------------------

struct ScriptedRunner(Arc<Mutex<VecDeque<RoleTickOutcome>>>);

impl RoleInvocationRunner for ScriptedRunner {
    fn invoke(&mut self, _role: &str, _prompt: &str) -> RoleTickOutcome {
        self.0
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(RoleTickOutcome::Success)
    }
}

/// AC7: a reaped run still drives the #4349 fail/recover edges — WARN once on
/// the fail edge, DEBUG on the repeat, one INFO on recovery.
#[test]
#[serial(role_tick_ring)]
fn ac7_reaped_runs_log_the_fail_and_recover_edges_once() {
    let rt = runtime();
    let _enter = rt.enter();
    let root = workspace(ENABLED);
    let script = Arc::new(Mutex::new(VecDeque::from([
        RoleTickOutcome::Failure("boom".into()),
        RoleTickOutcome::Failure("boom".into()),
        RoleTickOutcome::Success,
    ])));
    let factory: RunnerFactory = {
        let script = Arc::clone(&script);
        Arc::new(move |_| Box::new(ScriptedRunner(Arc::clone(&script))))
    };
    let mut d = dispatcher("curator", factory, admit_only("curator"));
    let in_progress = new_in_progress_guard();
    let mut levels = Vec::new();
    for _ in 0..3 {
        d.dispatch_tick(vec![root.path().to_path_buf()], &in_progress);
        let joined = join_one(&rt, &mut d);
        let records = crate::test_log_capture::capture_logs(|| d.handle_joined(joined));
        let edge: Vec<log::Level> = records
            .iter()
            .filter(|(_, m)| m.contains("tick failed") || m.contains("recovered"))
            .map(|(l, _)| *l)
            .collect();
        levels.push(edge);
    }
    assert_eq!(levels[0], vec![log::Level::Warn], "fail edge warns once");
    assert_eq!(levels[1], vec![log::Level::Debug], "repeat failure is DEBUG");
    // A fake run is implausibly fast, so recovery takes the #4034 WARN form of
    // the recovered line; what matters here is that it is logged exactly once.
    assert_eq!(levels[2].len(), 1, "recovery logs exactly once");
    assert!(!d.is_failing(root.path()));
}

struct CountingObserver(AtomicUsize);

impl PoolExhaustedObserver for CountingObserver {
    fn note_pool_exhausted(&self, _root: &Path, _role: &str) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// AC7: a reaped pool-exhausted run still feeds the #6614/#7607 brake.
#[test]
#[serial(role_tick_ring)]
fn ac7_reaped_pool_exhausted_run_feeds_the_observer() {
    let rt = runtime();
    let _enter = rt.enter();
    let root = workspace(ENABLED);
    let observer = Arc::new(CountingObserver(AtomicUsize::new(0)));
    let factory: RunnerFactory = Arc::new(|_| {
        Box::new(FixedRunner(
            RoleTickOutcome::claude_pool_exhausted(3, chrono::Utc::now()),
            Arc::new(AtomicUsize::new(0)),
        ))
    });
    let mut d = RoleDispatcher::with_decide(
        spec("curator"),
        Duration::from_secs(300),
        factory,
        queue_has_work(),
        Some(observer.clone() as Arc<dyn PoolExhaustedObserver>),
        admit_only("curator"),
    );
    let in_progress = new_in_progress_guard();
    d.dispatch_tick(vec![root.path().to_path_buf()], &in_progress);
    let joined = join_one(&rt, &mut d);
    d.handle_joined(joined);
    assert_eq!(observer.0.load(Ordering::SeqCst), 1);
}

struct PanickingRunner;

impl RoleInvocationRunner for PanickingRunner {
    fn invoke(&mut self, _role: &str, _prompt: &str) -> RoleTickOutcome {
        panic!("runner exploded (#9391 test)");
    }
}

/// AC7: a panicking run logs the root it was running, releases its guard, and
/// the next tick admits that root again (#6201).
#[test]
fn ac7_a_panicking_run_logs_its_root_and_the_loop_keeps_ticking() {
    let rt = runtime();
    let _enter = rt.enter();
    let root = workspace(ENABLED);
    let mut d =
        dispatcher("curator", Arc::new(|_| Box::new(PanickingRunner)), admit_only("curator"));
    let in_progress = new_in_progress_guard();
    d.dispatch_tick(vec![root.path().to_path_buf()], &in_progress);
    let joined = join_one(&rt, &mut d);
    assert!(joined.as_ref().is_err_and(JoinError::is_panic));
    let records = crate::test_log_capture::capture_logs(|| d.handle_joined(joined));
    let root_str = root.path().display().to_string();
    assert!(
        records.iter().any(|(l, m)| *l == log::Level::Error
            && m.contains("panicked")
            && m.contains(&root_str)),
        "panic log must name the root: {records:?}"
    );
    assert_eq!(active_run_count(&in_progress), 0, "guard released by the unwind");
    let again = d.dispatch_tick(vec![root.path().to_path_buf()], &in_progress);
    assert_eq!(again.spawned.len(), 1, "the root is admitted again next tick");
    let _ = join_one(&rt, &mut d);
}

// -- AC8: refusal log volume ---------------------------------------------------

fn refusal_tick(config: &str, roots: usize) -> (TickReport, Vec<(log::Level, String)>) {
    let rt = runtime();
    let _enter = rt.enter();
    let dirs: Vec<tempfile::TempDir> = (0..roots).map(|_| workspace(config)).collect();
    let paths: Vec<PathBuf> = dirs.iter().map(|t| t.path().to_path_buf()).collect();
    let gate = Gate::default();
    let mut d =
        dispatcher("judge", gated_factory(paths.clone(), gate.clone()), admit_only("judge"));
    let in_progress = new_in_progress_guard();
    let _open = OpenOnDrop(gate.clone());
    let mut report = TickReport::default();
    let records = crate::test_log_capture::capture_logs(|| {
        report = d.dispatch_tick(paths.clone(), &in_progress);
    });
    gate.open();
    while d.in_flight_len() > 0 {
        let _ = join_one(&rt, &mut d);
    }
    (report, records)
}

fn refusal_lines(records: &[(log::Level, String)]) -> Vec<&(log::Level, String)> {
    records
        .iter()
        .filter(|(l, m)| {
            *l >= log::Level::Warn
                && (m.contains("not admitted") || m.contains("stopped admitting"))
        })
        .collect()
}

#[test]
fn ac8_a_ceiling_refusal_logs_one_line_per_tick_not_one_per_root() {
    let cfg = r#"{"autonomous":{"roleRunner":{"enabled":true,"maxConcurrent":1}}}"#;
    let (report, records) = refusal_tick(cfg, 5);
    assert_eq!(report.spawned.len(), 1);
    assert_eq!(
        report.refusal,
        Some(LimitRefusal::Ceiling {
            active: 1,
            ceiling: 1
        })
    );
    assert_eq!(report.deferred, 4);
    let lines = refusal_lines(&records);
    assert_eq!(lines.len(), 1, "one aggregated line: {records:?}");
    assert!(lines[0].1.contains("4 root(s) deferred"), "{}", lines[0].1);
}

#[test]
fn ac8_a_role_budget_refusal_logs_one_line_per_tick() {
    let cfg = r#"{"autonomous":{"roleRunner":{"enabled":true,"roleMaxConcurrent":{"judge":2}}}}"#;
    let (report, records) = refusal_tick(cfg, 5);
    assert_eq!(report.spawned.len(), 2);
    assert_eq!(
        report.refusal,
        Some(LimitRefusal::RoleBudget {
            active: 2,
            budget: 2
        })
    );
    assert_eq!(report.deferred, 3);
    let lines = refusal_lines(&records);
    assert_eq!(lines.len(), 1, "one aggregated line: {records:?}");
    assert!(lines[0].1.contains("roleMaxConcurrent"), "{}", lines[0].1);
}

// -- Fairness: round-robin cursor and empty-queue resume -----------------------

/// Drive `ticks` ticks of `role` over `roots` fresh workspaces written with
/// `config`. Each tick's runs are held on that tick's gate until
/// `dispatch_tick` returns (see [`TickGate`]), then finish at once and are
/// joined before the next tick (as the loop's `select!` would reap them).
/// Returns how many runs each root got.
fn spawns_per_root(config: &str, roots: usize, ticks: usize) -> Vec<usize> {
    let rt = runtime();
    let _enter = rt.enter();
    let dirs: Vec<tempfile::TempDir> = (0..roots).map(|_| workspace(config)).collect();
    let paths: Vec<PathBuf> = dirs.iter().map(|t| t.path().to_path_buf()).collect();
    let tick_gate = TickGate::default();
    let mut d = dispatcher("judge", tick_gate.factory(), admit_only("judge"));
    let in_progress = new_in_progress_guard();
    let mut counts = vec![0usize; roots];
    for _ in 0..ticks {
        let gate = OpenOnDrop(tick_gate.current());
        let report = d.dispatch_tick(paths.clone(), &in_progress);
        // The walk is done: release this tick's runs, then reap them all
        // before a fresh gate is armed for the next tick.
        drop(gate);
        for root in &report.spawned {
            counts[paths.iter().position(|p| p == root).unwrap()] += 1;
        }
        while d.in_flight_len() > 0 {
            let _ = join_one(&rt, &mut d);
        }
        tick_gate.next();
    }
    counts
}

fn assert_fair(counts: &[usize], label: &str) {
    let (min, max) = (counts.iter().min().unwrap(), counts.iter().max().unwrap());
    assert!(*min >= 1, "{label}: every root must get a run, got {counts:?}");
    assert!(max - min <= 1, "{label}: runs must rotate evenly, got {counts:?}");
}

/// The Judge's repro on 98e313a7e: 4 roots, `roleMaxConcurrent.judge = 1`,
/// instant runs, 6 ticks gave `[6, 0, 0, 0]`. With the cursor every root runs
/// within `ceil(4 / 1) = 4` ticks and 6 ticks split `[2, 2, 1, 1]`.
#[test]
fn fairness_role_budget_rotates_through_every_root() {
    let cfg = r#"{"autonomous":{"roleRunner":{"enabled":true,"roleMaxConcurrent":{"judge":1}}}}"#;
    assert_fair(&spawns_per_root(cfg, 4, 4), "budget 1, 4 ticks");
    assert_eq!(spawns_per_root(cfg, 4, 6), vec![2, 2, 1, 1], "budget 1, 6 ticks");
    // Budget 2 over 5 roots: ceil(5 / 2) = 3 ticks reach everyone.
    let cfg2 = r#"{"autonomous":{"roleRunner":{"enabled":true,"roleMaxConcurrent":{"judge":2}}}}"#;
    assert_fair(&spawns_per_root(cfg2, 5, 3), "budget 2, 3 ticks");
}

/// The same rotation when the host ceiling (`maxConcurrent`) is what refuses.
#[test]
fn fairness_host_ceiling_rotates_through_every_root() {
    let cfg = r#"{"autonomous":{"roleRunner":{"enabled":true,"maxConcurrent":1}}}"#;
    assert_fair(&spawns_per_root(cfg, 4, 4), "ceiling 1, 4 ticks");
    assert_eq!(spawns_per_root(cfg, 4, 6), vec![2, 2, 1, 1], "ceiling 1, 6 ticks");
}

/// While the admitted run is still going, the next tick's walk starts just
/// after it, so the refusal falls on the root whose turn is next, and that
/// root is admitted first once the slot frees. If the cursor root leaves the
/// registry, the walk keeps its position rather than jumping to the head.
#[test]
fn fairness_cursor_survives_long_runs_and_registry_changes() {
    let rt = runtime();
    let _enter = rt.enter();
    let cfg = r#"{"autonomous":{"roleRunner":{"enabled":true,"roleMaxConcurrent":{"judge":1}}}}"#;
    let dirs: Vec<tempfile::TempDir> = (0..4).map(|_| workspace(cfg)).collect();
    let p: Vec<PathBuf> = dirs.iter().map(|t| t.path().to_path_buf()).collect();
    // Root 0's run is held across a whole second tick. Roots 1 and 2 are
    // each held only until their own tick's walk is done (see `TickGate`):
    // run instantly, either could free the budget slot mid-walk and let the
    // next root in.
    let gates: Vec<Gate> = (0..3).map(|_| Gate::default()).collect();
    let _open: Vec<OpenOnDrop> = gates.iter().cloned().map(OpenOnDrop).collect();
    let factory = gated_factory_per_root(p.iter().cloned().zip(gates.iter().cloned()).collect());
    let mut d = dispatcher("judge", factory, admit_only("judge"));
    let in_progress = new_in_progress_guard();

    assert_eq!(d.dispatch_tick(p.clone(), &in_progress).spawned, vec![p[0].clone()]);
    let blocked = d.dispatch_tick(p.clone(), &in_progress);
    assert!(blocked.spawned.is_empty(), "the budget is held by root 0");
    assert_eq!(blocked.deferred, 4, "walk began at root 1 and wrapped");
    gates[0].open();
    let _ = join_one(&rt, &mut d);
    let third = d.dispatch_tick(p.clone(), &in_progress);
    gates[1].open();
    assert_eq!(third.spawned, vec![p[1].clone()]);
    let _ = join_one(&rt, &mut d);

    // Root 1 (the cursor) is removed: the walk goes on with the root that
    // followed it, not back to the head.
    let shrunk = vec![p[0].clone(), p[2].clone(), p[3].clone()];
    let fourth = d.dispatch_tick(shrunk, &in_progress);
    gates[2].open();
    assert_eq!(fourth.spawned, vec![p[2].clone()]);
    let _ = join_one(&rt, &mut d);
}

/// Recommended fix: a root whose queue is empty, sitting at the cursor, must
/// not use up the tick. Its run returns `QueueEmpty` without spawning an
/// agent, and the reap resumes the walk so the root with work is admitted in
/// the same tick — before any second `dispatch_tick`.
#[test]
#[serial(role_tick_ring)]
fn fairness_an_empty_queue_at_the_cursor_does_not_block_a_root_with_work() {
    let rt = runtime();
    let _enter = rt.enter();
    let cfg = r#"{"autonomous":{"roleRunner":{"enabled":true,"roleMaxConcurrent":{"judge":1}}}}"#;
    let (empty, full) = (workspace(cfg), workspace(cfg));
    let empty_path = empty.path().to_path_buf();
    // Hold the empty root's probe (which runs inside its blocking task) until
    // the first-tick assertions are done. An instant probe could finish and
    // free the budget slot before the walk decides the full root, admitting
    // it too. Opened on drop so an assertion failure cannot hang the test.
    let gate = Gate::default();
    let _open = OpenOnDrop(gate.clone());
    let probe: QueueProbe = {
        let empty_path = empty_path.clone();
        let gate = gate.clone();
        Arc::new(move |root, _| {
            if root == empty_path.as_path() {
                gate.wait();
            }
            Ok(root != empty_path.as_path())
        })
    };
    let invoked = Arc::new(AtomicUsize::new(0));
    let factory: RunnerFactory = {
        let invoked = Arc::clone(&invoked);
        Arc::new(move |_| Box::new(FixedRunner(RoleTickOutcome::Success, Arc::clone(&invoked))))
    };
    let mut d = RoleDispatcher::with_decide(
        spec("judge"),
        Duration::from_secs(300),
        factory,
        probe,
        None,
        admit_only("judge"),
    );
    let in_progress = new_in_progress_guard();
    let roots = vec![empty_path.clone(), full.path().to_path_buf()];

    let tick = d.dispatch_tick(roots, &in_progress);
    assert_eq!(tick.spawned, vec![empty_path.clone()], "the empty root holds the cursor");
    assert_eq!(tick.deferred, 1, "the root with work is deferred by the budget");
    assert!(!d.resume_due(), "nothing has finished yet");
    gate.open();

    let joined = join_one(&rt, &mut d);
    assert_eq!(joined.as_ref().unwrap().1.outcome, RoleTickOutcome::QueueEmpty);
    d.handle_joined(joined);
    assert!(d.resume_due(), "a QueueEmpty reap makes the deferred roots resumable");
    let resumed = d
        .resume_after_queue_empty(&in_progress)
        .expect("resume ran");
    assert_eq!(resumed.spawned, vec![full.path().to_path_buf()], "admitted in the same tick");
    let (_, run) = join_one(&rt, &mut d).unwrap();
    assert_eq!(run.outcome, RoleTickOutcome::Success);
    assert_eq!(invoked.load(Ordering::SeqCst), 1, "only the root with work spawned an agent");
    assert!(d.resume_after_queue_empty(&in_progress).is_none(), "each root once per tick");
}

/// A run that did real work does not resume the walk: the budget still bounds
/// agent runs per interval, and a new tick discards what the last one left.
#[test]
#[serial(role_tick_ring)]
fn fairness_a_real_run_does_not_resume_and_a_new_tick_replaces_pending() {
    let rt = runtime();
    let _enter = rt.enter();
    let cfg = r#"{"autonomous":{"roleRunner":{"enabled":true,"roleMaxConcurrent":{"judge":1}}}}"#;
    let (a, b) = (workspace(cfg), workspace(cfg));
    // Hold each tick's run so its slot is still taken while the walk decides
    // the other root; an instant run could free the slot first and admit the
    // other root too. `a` is held through the first tick, `b` (first in the
    // second tick's walk, `[b, a]`) through the second.
    let (gate_a, gate_b) = (Gate::default(), Gate::default());
    let _open = (OpenOnDrop(gate_a.clone()), OpenOnDrop(gate_b.clone()));
    let factory = gated_factory_per_root(vec![
        (a.path().to_path_buf(), gate_a.clone()),
        (b.path().to_path_buf(), gate_b.clone()),
    ]);
    let mut d = dispatcher("judge", factory, admit_only("judge"));
    let in_progress = new_in_progress_guard();
    let roots = vec![a.path().to_path_buf(), b.path().to_path_buf()];
    let first = d.dispatch_tick(roots.clone(), &in_progress);
    gate_a.open();
    assert_eq!(first.deferred, 1);
    let joined = join_one(&rt, &mut d);
    d.handle_joined(joined);
    assert!(!d.resume_due(), "a Success run spent an agent — no resume");
    assert!(d.resume_after_queue_empty(&in_progress).is_none());
    let second = d.dispatch_tick(roots, &in_progress);
    gate_b.open();
    assert_eq!(second.spawned, vec![b.path().to_path_buf()]);
    let _ = join_one(&rt, &mut d);
}

// -- curator untriaged-count ordering (#9000) -------------------------------

fn curator_order(ledger: &'static triggers::TriggerLedger, paths: &[PathBuf]) -> Vec<PathBuf> {
    let factory: RunnerFactory = Arc::new(|_| {
        Box::new(FixedRunner(RoleTickOutcome::Success, Arc::new(AtomicUsize::new(0))))
    });
    let d = dispatcher("curator", factory, admit_only("curator"))
        .with_triggers(triggers::no_trigger_probe(), ledger);
    let mut order: VecDeque<(usize, PathBuf)> = paths.iter().cloned().enumerate().collect();
    d.order_by_untriaged(&mut order);
    order.into_iter().map(|(_, p)| p).collect()
}

#[test]
fn curator_visits_the_largest_untriaged_backlog_first() {
    let ledger: &'static triggers::TriggerLedger =
        Box::leak(Box::new(triggers::TriggerLedger::default()));
    let (a, b, c) = (PathBuf::from("/a"), PathBuf::from("/b"), PathBuf::from("/c"));
    let paths = vec![b.clone(), a.clone(), c.clone()];
    // Nothing observed: round-robin order is untouched.
    assert_eq!(curator_order(ledger, &paths), paths);
    ledger.record_untriaged(&a, 40);
    ledger.record_untriaged(&b, 0);
    // `c` is unobserved and keeps its slot; A (40) outranks B (0).
    assert_eq!(curator_order(ledger, &paths), vec![a, b, c]);
}

#[test]
fn curator_keeps_round_robin_for_unobserved_roots() {
    let ledger: &'static triggers::TriggerLedger =
        Box::leak(Box::new(triggers::TriggerLedger::default()));
    let (a, b) = (PathBuf::from("/a"), PathBuf::from("/b"));
    let paths = vec![a.clone(), b.clone()];
    // Only B is observed: unobserved A keeps its round-robin slot ahead of
    // B's backlog rather than being pushed behind it.
    ledger.record_untriaged(&b, 40);
    assert_eq!(curator_order(ledger, &paths), vec![a, b]);
}

/// #11905: an ordinary Doctor-cycle-capped PR (`loom:changes-requested` +
/// `loom:blocked`, a cap park record, no Champion hold record) no longer
/// sends the gate to Doctor's queue; a Champion hold on its round trip still
/// does, capped or not (its queue decides from the trusted marker).
#[test]
fn a_capped_pr_with_no_hold_record_skips_the_doctor_queue_read() {
    use crate::champion_hold::{CRITICAL_FILE_HOLD_REASON, DOCTOR_CYCLE_CAP_MARKER};
    let record = |reason: &str| {
        crate::park_record::render_park(&[], Some("x"), Some("2026-10-14T00:00:00Z"), Some(reason))
    };
    let with_body = |body: String| {
        let mut r = row(1, true, &["loom:changes-requested", "loom:blocked"]);
        r.body = Some(body);
        r
    };
    let label = "loom:changes-requested";
    let capped = with_body(record("doctor cycle exhausted"));
    assert_eq!(round_trip_role(label, std::slice::from_ref(&capped)), None);
    assert_eq!(
        round_trip_role(label, &[with_body(format!("x\n{DOCTOR_CYCLE_CAP_MARKER}"))]),
        None
    );
    let held = with_body(record(CRITICAL_FILE_HOLD_REASON));
    assert_eq!(
        round_trip_role(label, std::slice::from_ref(&held)),
        Some(crate::pr_planning::PrRole::Doctor)
    );
    let both =
        with_body(format!("{}\n{}", record(CRITICAL_FILE_HOLD_REASON), record("doctor cap")));
    assert_eq!(round_trip_role(label, &[both]), Some(crate::pr_planning::PrRole::Doctor));
    // No record at all: the label shape alone still asks (a hold whose body
    // record a human edited away).
    let bare = row(2, true, &["loom:changes-requested", "loom:blocked"]);
    assert_eq!(round_trip_role(label, &[bare]), Some(crate::pr_planning::PrRole::Doctor));
    // #17037: a park record newer than the hold supersedes it. Doctor's queue
    // never serves the PR, so it costs no queue read either.
    let superseded = with_body(format!(
        "{}\n{}",
        record(CRITICAL_FILE_HOLD_REASON),
        crate::park_record::render_park(
            &[],
            Some("human"),
            Some("2026-12-05T04:27:21Z"),
            Some("parked until after the Run 3 GDS")
        )
    ));
    assert_eq!(round_trip_role(label, std::slice::from_ref(&superseded)), None);
    assert_eq!(
        round_trip_role(label, &[capped, held]),
        Some(crate::pr_planning::PrRole::Doctor)
    );
}

thread_local! {
    /// The cursor tests' per-tick gate (each test runs on its own thread).
    /// Dispatchers capture it at construction, on the test thread.
    static CURSOR_TICK: TickGate = TickGate::default();
}

fn cursor_dispatcher(role: &'static str, state: &Path) -> RoleDispatcher {
    let factory = CURSOR_TICK.with(TickGate::factory);
    dispatcher(role, factory, admit_only(role)).with_cursor_dir(Some(state))
}

/// Run one tick of `d` and return the roots it spawned, reaping the runs.
///
/// Every run is held on the tick's gate until `dispatch_tick` has returned, so
/// no budget slot frees mid-walk and admits a second root (same race as
/// #12325; `roleMaxConcurrent` is 1 in [`CURSOR_CFG`]). The gate opens on
/// drop too, so a failed assertion cannot leave runs blocked.
fn cursor_tick(
    rt: &tokio::runtime::Runtime,
    d: &mut RoleDispatcher,
    p: &[PathBuf],
) -> Vec<PathBuf> {
    let gate = CURSOR_TICK.with(TickGate::current);
    let _open = OpenOnDrop(gate.clone());
    let spawned = d
        .dispatch_tick(p.to_vec(), &new_in_progress_guard())
        .spawned;
    gate.open();
    for _ in 0..spawned.len() {
        let _ = join_one(rt, d);
    }
    CURSOR_TICK.with(TickGate::next);
    spawned
}

const CURSOR_CFG: &str =
    r#"{"autonomous":{"roleRunner":{"enabled":true,"roleMaxConcurrent":{"judge":1,"guide":1}}}}"#;

/// #13682: a restart mid-rotation resumes after the last admitted root.
#[test]
fn cursor_persisted_across_restart_admits_tail_before_head_repeats() {
    let rt = runtime();
    let _enter = rt.enter();
    let dirs: Vec<tempfile::TempDir> = (0..4).map(|_| workspace(CURSOR_CFG)).collect();
    let p: Vec<PathBuf> = dirs.iter().map(|t| t.path().to_path_buf()).collect();
    let state = tempfile::tempdir().unwrap();
    let mut d = cursor_dispatcher("judge", state.path());
    assert_eq!(cursor_tick(&rt, &mut d, &p), vec![p[0].clone()]);
    assert_eq!(cursor_tick(&rt, &mut d, &p), vec![p[1].clone()]);
    drop(d);
    let mut d = cursor_dispatcher("judge", state.path());
    assert_eq!(cursor_tick(&rt, &mut d, &p), vec![p[2].clone()]);
    assert_eq!(cursor_tick(&rt, &mut d, &p), vec![p[3].clone()]);
    assert_eq!(cursor_tick(&rt, &mut d, &p), vec![p[0].clone()]);
}

#[test]
fn cursor_missing_or_corrupt_file_starts_at_head() {
    let rt = runtime();
    let _enter = rt.enter();
    let dirs: Vec<tempfile::TempDir> = (0..3).map(|_| workspace(CURSOR_CFG)).collect();
    let p: Vec<PathBuf> = dirs.iter().map(|t| t.path().to_path_buf()).collect();
    let state = tempfile::tempdir().unwrap();
    let mut d = cursor_dispatcher("judge", state.path());
    assert_eq!(cursor_tick(&rt, &mut d, &p), vec![p[0].clone()]);
    for junk in ["", "not json", "{\"root\": 5}", "{\"root\": \"\"}"] {
        std::fs::write(state.path().join("role-cursor-judge.json"), junk).unwrap();
        let mut d = cursor_dispatcher("judge", state.path());
        assert_eq!(cursor_tick(&rt, &mut d, &p), vec![p[0].clone()], "junk {junk:?}");
    }
}

#[test]
fn cursor_persisted_root_gone_from_registry_starts_at_head() {
    let rt = runtime();
    let _enter = rt.enter();
    let dirs: Vec<tempfile::TempDir> = (0..3).map(|_| workspace(CURSOR_CFG)).collect();
    let p: Vec<PathBuf> = dirs.iter().map(|t| t.path().to_path_buf()).collect();
    let state = tempfile::tempdir().unwrap();
    let mut d = cursor_dispatcher("judge", state.path());
    assert_eq!(cursor_tick(&rt, &mut d, &p), vec![p[0].clone()]);
    assert_eq!(cursor_tick(&rt, &mut d, &p), vec![p[1].clone()]);
    drop(d);
    let shrunk = vec![p[0].clone(), p[2].clone()];
    let mut d = cursor_dispatcher("judge", state.path());
    assert_eq!(cursor_tick(&rt, &mut d, &shrunk), vec![p[0].clone()]);
}

#[test]
fn cursor_is_per_role() {
    let rt = runtime();
    let _enter = rt.enter();
    let dirs: Vec<tempfile::TempDir> = (0..3).map(|_| workspace(CURSOR_CFG)).collect();
    let p: Vec<PathBuf> = dirs.iter().map(|t| t.path().to_path_buf()).collect();
    let state = tempfile::tempdir().unwrap();
    let mut guide = cursor_dispatcher("guide", state.path());
    assert_eq!(cursor_tick(&rt, &mut guide, &p), vec![p[0].clone()]);
    assert_eq!(cursor_tick(&rt, &mut guide, &p), vec![p[1].clone()]);
    let mut judge = cursor_dispatcher("judge", state.path());
    assert_eq!(cursor_tick(&rt, &mut judge, &p), vec![p[0].clone()]);
}

// -- #16651: daemon queue gate for champion and guide -----------------------

#[test]
fn champion_with_an_empty_queue_ends_queue_empty_and_spends_no_agent() {
    let (outcome, invoked) = gate_outcome("champion", Arc::new(|_, _| Ok(false)));
    assert_eq!(outcome, RoleTickOutcome::QueueEmpty);
    assert_eq!(invoked, 0, "no agent spawned for an empty champion queue");
    assert_eq!(
        crate::role_tick_telemetry::classify(&outcome).0,
        crate::telemetry::RoleTickResult::SkippedQueueEmpty
    );
    assert!(!crate::telemetry::RoleTickResult::SkippedQueueEmpty.spawned());
    let labels = work_queue_labels("champion").unwrap();
    assert!(labels.contains(&"loom:pr"));
    assert!(!labels.contains(&"loom:curated") && !labels.contains(&"loom:evaluating"));
}

#[test]
fn guide_with_an_empty_queue_ends_queue_empty_and_spends_no_agent() {
    let (outcome, invoked) = gate_outcome("guide", Arc::new(|_, _| Ok(false)));
    assert_eq!(outcome, RoleTickOutcome::QueueEmpty);
    assert_eq!(invoked, 0, "no agent spawned for an empty guide queue");
    assert_eq!(
        crate::role_tick_telemetry::classify(&outcome).0,
        crate::telemetry::RoleTickResult::SkippedQueueEmpty
    );
    assert!(!crate::telemetry::RoleTickResult::SkippedQueueEmpty.spawned());
}

// The rollout check on closed issues and Guide's stack-root and document passes
// have no open label to return from the queue probe.
#[test]
fn quiet_champion_and_guide_still_run_periodic_full_passes() {
    let rt = runtime();
    let _enter = rt.enter();
    for (role, events) in [("champion", false), ("guide", false), ("guide", true)] {
        let root = workspace(&format!(
            r#"{{"autonomous":{{"roleRunner":{{"enabled":true,"eventTriggers":{{"enabled":{events},"maxQuietSecs":60}}}}}}}}"#
        ));
        let calls = Arc::new(AtomicUsize::new(0));
        let invoked = Arc::clone(&calls);
        let ledger = Box::leak(Box::new(triggers::TriggerLedger::default()));
        let mut dispatcher = RoleDispatcher::with_decide(
            spec(role),
            Duration::from_secs(300),
            Arc::new(move |_| {
                Box::new(FixedRunner(RoleTickOutcome::Success, Arc::clone(&invoked)))
            }),
            Arc::new(|_, role| {
                let labels = work_queue_labels(role).unwrap();
                // These are the listing rows for an approved-but-unpromoted issue
                // and a stale claim. Only the full pass reads their verdict and
                // label history to distinguish them from ordinary targeted work.
                let mut approved = row(1, false, &["loom:curated"]);
                approved.comments = Some(1);
                let stale = row(2, false, &["loom:evaluating"]);
                Ok([("loom:curated", approved), ("loom:evaluating", stale)]
                    .into_iter()
                    .any(|(label, item)| {
                        labels.contains(&label) && queue_listing_has_work(role, label, &[item])
                    }))
            }),
            None,
            admit_only(role),
        )
        .with_triggers(Arc::new(|_, _| triggers::Observation::Fingerprint("quiet".into())), ledger);
        let mut tick = || {
            dispatcher.dispatch_tick(vec![root.path().to_owned()], &new_in_progress_guard());
            join_one(&rt, &mut dispatcher).unwrap().1.outcome
        };
        assert_eq!(tick(), RoleTickOutcome::Success, "first full pass for {role}");
        assert_eq!(tick(), RoleTickOutcome::QueueEmpty);
        ledger.record_success(root.path(), role, None, Instant::now() - Duration::from_secs(61));
        assert_eq!(tick(), RoleTickOutcome::Success, "quiet ceiling for {role}");
        assert_eq!(tick(), RoleTickOutcome::QueueEmpty);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}

#[test]
fn champion_and_guide_launch_when_work_exists_and_fail_open_on_probe_error() {
    for role in ["champion", "guide"] {
        let (outcome, invoked) = gate_outcome(role, Arc::new(|_, _| Ok(true)));
        assert_eq!((outcome, invoked), (RoleTickOutcome::Success, 1), "{role} launches with work");
        let (outcome, invoked) = gate_outcome(role, Arc::new(|_, _| Err("gh: 502".to_string())));
        assert_eq!(
            (outcome, invoked),
            (RoleTickOutcome::Success, 1),
            "{role} fails open on listing error"
        );
    }
}

#[test]
fn champion_queue_listing_filter_matches_every_queue_and_skips_handled_items() {
    // The non-item census serves blocked and legacy operator holds. A mergeable PR
    // still contributes to merge debt, but belongs to the separate item runner.
    let ready = row(1, true, &["loom:pr"]);
    assert!(!queue_listing_has_work("champion", "loom:pr", std::slice::from_ref(&ready)));
    assert_eq!(demand::count_axis_rows(demand::DebtAxis::Merge, &[ready]), 1);
    for hold in ["loom:blocked", "loom:operator"] {
        let held = row(2, true, &["loom:pr", hold]);
        assert!(queue_listing_has_work("champion", "loom:pr", std::slice::from_ref(&held)));
        assert_eq!(demand::count_axis_rows(demand::DebtAxis::Merge, &[held]), 0);
        assert!(!queue_listing_has_work(
            "champion",
            "loom:pr",
            &[row(3, true, &["loom:pr", hold, "loom:frozen"])]
        ));
    }
    assert!(!queue_listing_has_work(
        "champion",
        "loom:pr",
        &[row(4, true, &["loom:pr", "loom:frozen"])]
    ));
    assert!(!queue_listing_has_work("champion", "loom:pr", &[row(5, false, &["loom:pr"])]));

    // Priority 3: proposals — fresh proposal opens gate; curated, triaged, promoted or held stay shut.
    for proposal in ["loom:architect", "loom:hermit", "loom:auditor"] {
        assert!(
            queue_listing_has_work("champion", proposal, &[row(20, false, &[proposal])]),
            "{proposal}"
        );
        for excluded in [
            "loom:curated",
            "loom:triage",
            "loom:issue",
            "loom:building",
            "loom:evaluating",
            "loom:blocked",
            "loom:operator",
            "loom:frozen",
        ] {
            assert!(
                !queue_listing_has_work(
                    "champion",
                    proposal,
                    &[row(21, false, &[proposal, excluded])]
                ),
                "{proposal} + {excluded} stays shut"
            );
        }
    }

    // Priority 4: loom:epic — open epic opens gate; frozen or operator-held stays shut.
    assert!(queue_listing_has_work(
        "champion",
        "loom:epic",
        &[row(30, false, &["loom:epic"])]
    ));
    assert!(!queue_listing_has_work(
        "champion",
        "loom:epic",
        &[row(31, false, &["loom:epic", "loom:frozen"])]
    ));
    assert!(!queue_listing_has_work(
        "champion",
        "loom:epic",
        &[row(32, false, &["loom:epic", "loom:operator"])]
    ));

    // Priority 5: Doctor-cycle-capped PRs (`loom:blocked,loom:changes-requested`).
    let capped = "loom:blocked,loom:changes-requested";
    assert!(queue_label_holds_prs(capped));
    assert!(queue_listing_has_work(
        "champion",
        capped,
        &[row(50, true, &["loom:blocked", "loom:changes-requested"])]
    ));
    assert!(!queue_listing_has_work(
        "champion",
        capped,
        &[row(51, true, &["loom:changes-requested"])]
    ));
    assert!(!queue_listing_has_work(
        "champion",
        capped,
        &[row(
            52,
            true,
            &["loom:blocked", "loom:changes-requested", "loom:operator"]
        )]
    ));
    assert!(!queue_listing_has_work(
        "champion",
        capped,
        &[row(
            53,
            true,
            &["loom:blocked", "loom:changes-requested", "loom:frozen"]
        )]
    ));
    assert!(!queue_listing_has_work(
        "champion",
        capped,
        &[row(54, false, &["loom:blocked", "loom:changes-requested"])]
    ));
}

#[test]
fn guide_queue_listing_filter_covers_ready_building_blocked_issues_and_prs_and_epics() {
    // loom:issue — ready issue opens gate; frozen, operator-held or PR stays shut.
    assert!(queue_listing_has_work("guide", "loom:issue", &[row(1, false, &["loom:issue"])]));
    assert!(!queue_listing_has_work(
        "guide",
        "loom:issue",
        &[row(2, false, &["loom:issue", "loom:frozen"])]
    ));
    assert!(!queue_listing_has_work(
        "guide",
        "loom:issue",
        &[row(3, false, &["loom:issue", "loom:operator"])]
    ));
    assert!(!queue_listing_has_work("guide", "loom:issue", &[row(4, true, &["loom:issue"])]));

    // loom:building — open building issue opens gate; frozen or PR stays shut.
    assert!(queue_listing_has_work(
        "guide",
        "loom:building",
        &[row(10, false, &["loom:building"])]
    ));
    assert!(!queue_listing_has_work(
        "guide",
        "loom:building",
        &[row(11, false, &["loom:building", "loom:frozen"])]
    ));
    assert!(!queue_listing_has_work(
        "guide",
        "loom:building",
        &[row(12, true, &["loom:building"])]
    ));

    // loom:blocked — BOTH blocked issues and blocked PRs open gate (#8925);
    // frozen, operator-held, and standing Champion-held `loom:pr` PRs stay shut (#10937).
    assert!(queue_rows_have_work("loom:blocked", &[row(20, false, &["loom:blocked"])]));
    assert!(queue_rows_have_work("loom:blocked", &[row(21, true, &["loom:blocked"])]));
    assert!(queue_listing_has_work(
        "guide",
        "loom:blocked",
        &[row(20, false, &["loom:blocked"])]
    ));
    assert!(queue_listing_has_work(
        "guide",
        "loom:blocked",
        &[row(21, true, &["loom:blocked"])]
    ));
    assert!(!queue_listing_has_work(
        "guide",
        "loom:blocked",
        &[row(22, false, &["loom:blocked", "loom:frozen"])]
    ));
    assert!(!queue_listing_has_work(
        "guide",
        "loom:blocked",
        &[row(23, true, &["loom:blocked", "loom:operator"])]
    ));
    let mut champ_held = row(24, true, &["loom:pr", "loom:blocked"]);
    champ_held.body = Some(crate::park_record::render_park(
        &[],
        Some("champion"),
        Some("2026-12-03T00:00:00Z"),
        Some(crate::champion_hold::CRITICAL_FILE_HOLD_REASON),
    ));
    assert!(
        !queue_listing_has_work("guide", "loom:blocked", &[champ_held]),
        "standing Champion hold on loom:pr does not wake Guide (#10937)"
    );
}

#[test]
#[serial(role_tick_ring)]
fn champion_and_guide_empty_queue_tick_resumes_deferred_root_with_work() {
    let rt = runtime();
    let _enter = rt.enter();
    for role in ["champion", "guide"] {
        let cfg = format!(
            r#"{{"autonomous":{{"roleRunner":{{"enabled":true,"roleMaxConcurrent":{{"{role}":1}}}}}}}}"#
        );
        let (empty, full) = (workspace(&cfg), workspace(&cfg));
        let empty_path = empty.path().to_path_buf();
        for root in [empty.path(), full.path()] {
            triggers::global().record_success(root, role, None, Instant::now());
        }
        let gate = Gate::default();
        let _open = OpenOnDrop(gate.clone());
        let probe: QueueProbe = {
            let empty_path = empty_path.clone();
            let gate = gate.clone();
            Arc::new(move |root, _| {
                if root == empty_path.as_path() {
                    gate.wait();
                }
                Ok(root != empty_path.as_path())
            })
        };
        let invoked = Arc::new(AtomicUsize::new(0));
        let factory: RunnerFactory = {
            let invoked = Arc::clone(&invoked);
            Arc::new(move |_| Box::new(FixedRunner(RoleTickOutcome::Success, Arc::clone(&invoked))))
        };
        let mut d = RoleDispatcher::with_decide(
            spec(role),
            Duration::from_secs(300),
            factory,
            probe,
            None,
            admit_only(role),
        );
        let in_progress = new_in_progress_guard();
        let tick =
            d.dispatch_tick(vec![empty_path.clone(), full.path().to_path_buf()], &in_progress);
        assert_eq!(tick.spawned, vec![empty_path.clone()], "{role}: empty root admitted first");
        assert_eq!(tick.deferred, 1, "{role}: full root deferred");
        gate.open();

        let joined = join_one(&rt, &mut d);
        assert_eq!(joined.as_ref().unwrap().1.outcome, RoleTickOutcome::QueueEmpty);
        d.handle_joined(joined);
        let resumed = d
            .resume_after_queue_empty(&in_progress)
            .expect("empty queue resumes deferred root");
        assert_eq!(resumed.spawned, vec![full.path().to_path_buf()]);
        let (_, run) = join_one(&rt, &mut d).unwrap();
        assert_eq!(run.outcome, RoleTickOutcome::Success);
        assert_eq!(invoked.load(Ordering::SeqCst), 1, "{role}: only non-empty root spent an agent");
    }
}

/// Serve one or two pages per label from files in the test workspace.
#[cfg(unix)]
fn install_queue_forge(root: &Path) -> crate::env_test_support::EnvGuard {
    let gh = root.join("fake-gh.sh");
    crate::exec_test_support::write_executable(
        &gh,
        r#"#!/bin/sh
for url in "$@"; do
    case "$url" in
        repos/*/issues\?*) break ;;
        repos/*/pulls\?*)
            echo "$url" >> "${0%/*}/open-pr-listings"
            printf 'HTTP/2.0 200 OK\r\n\r\n[]'
            exit 0 ;;
    esac
done
label=${url#*labels=}
label=${label%%&*}
file="${0%/*}/$label"
printf 'HTTP/2.0 200 OK\r\n'
case "$url" in
    *'&page=2') file="$file.page2" ;;
    *) if [ -f "$file.page2.json" ]; then
           printf 'Link: <https://api.github.com/%s&page=2>; rel="next"\r\n' "$url"
       fi ;;
esac
printf '\r\n'
if [ -f "$file.json" ]; then cat "$file.json"; else printf '[]'; fi
"#,
    );
    let repo = format!("example/gate-16651-{}", uuid::Uuid::new_v4());
    crate::env_test_support::EnvGuard::set("LOOM_GH_BIN", gh)
        .and_set("LOOM_REPO", Some(repo.as_ref()))
}

#[cfg(unix)]
#[test]
#[serial(loom_config_env)]
fn ratification_lists_open_prs_once_per_champion_interval_even_when_its_queue_is_empty() {
    let rt = runtime();
    let _enter = rt.enter();
    let root = workspace(
        r#"{
        "autonomous": {"roleRunner": {"enabled": true}},
        "ratificationLane": {
            "enabled": true,
            "ee": {"repo":"example/pins", "path":"ee.md", "commit":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},
            "market": {"repo":"example/pins", "path":"market.md", "commit":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}
        }
    }"#,
    );
    let root = root.path();
    let _env = install_queue_forge(root);
    let origin = format!("https://github.com/{}", std::env::var("LOOM_REPO").unwrap());
    for args in [&["init", "-q"][..], &["remote", "add", "origin", &origin]] {
        assert!(std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .unwrap()
            .success());
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let invoked = Arc::clone(&calls);
    let mut dispatcher = RoleDispatcher::with_decide(
        spec("champion"),
        Duration::from_secs(300),
        Arc::new(move |_| Box::new(FixedRunner(RoleTickOutcome::Success, Arc::clone(&invoked)))),
        forge_queue_probe(),
        None,
        admit_only("champion"),
    );
    for (expected_outcome, expected_listings) in [
        (RoleTickOutcome::Success, 1),
        (RoleTickOutcome::QueueEmpty, 2),
    ] {
        dispatcher.dispatch_tick(vec![root.to_owned()], &new_in_progress_guard());
        assert_eq!(join_one(&rt, &mut dispatcher).unwrap().1.outcome, expected_outcome);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "only the full pass invokes Champion");
        let listings = std::fs::read_to_string(root.join("open-pr-listings")).unwrap();
        assert_eq!(listings.lines().count(), expected_listings);
    }
}

#[cfg(unix)]
#[test]
#[serial(loom_config_env)]
fn forge_queue_probe_gates_champion_and_guide_end_to_end() {
    let tmp = workspace(ENABLED);
    let root = tmp.path();
    let _env = install_queue_forge(root);
    let set_fixture = |label: &str, body: &str| {
        std::fs::write(root.join(format!("{label}.json")), body).unwrap();
    };
    let probe = forge_queue_probe();

    assert_eq!(probe(root, "champion"), Ok(false));
    assert_eq!(probe(root, "guide"), Ok(false));

    for hold in ["loom:blocked", "loom:needs-capability"] {
        set_fixture(
            "loom:epic",
            &serde_json::json!([{
                "number": 9, "state": "open", "labels": [{"name": "loom:epic"}, {"name": hold}]
            }])
            .to_string(),
        );
        assert_eq!(probe(root, "champion"), Ok(false), "Champion skips {hold} epics");
        assert_eq!(probe(root, "guide"), Ok(true), "Guide tracks {hold} epics");
    }
    set_fixture("loom:epic", r#"[{"number":9,"state":"open","labels":[{"name":"loom:epic"}]}]"#);
    assert_eq!(probe(root, "champion"), Ok(true), "Champion evaluates an unheld epic");
    set_fixture("loom:epic", "[]");

    let promoted = r#"[{"number":10,"state":"open","labels":[{"name":"loom:curated"},{"name":"loom:issue"}]}]"#;
    set_fixture("loom:curated", promoted);
    set_fixture("loom:issue", promoted);
    assert_eq!(probe(root, "champion"), Ok(false), "already promoted");
    assert_eq!(probe(root, "guide"), Ok(true), "ready issue");
    set_fixture("loom:issue", "[]");

    set_fixture(
        "loom:curated",
        r#"[{"number":11,"state":"open","comments":0,"labels":[{"name":"loom:curated"}]}]"#,
    );
    assert_eq!(probe(root, "champion"), Ok(false), "ordinary promotion");
    set_fixture("loom:curated", "[]");
    set_fixture(
        "loom:evaluating",
        r#"[{"number":14,"state":"open","labels":[{"name":"loom:evaluating"}]}]"#,
    );
    assert_eq!(probe(root, "champion"), Ok(false), "fresh claim");
    set_fixture("loom:evaluating", "[]");

    set_fixture(
        "loom:pr",
        r#"[{"number":12,"state":"open","pull_request":{},"labels":[{"name":"loom:pr"}]}]"#,
    );
    assert_eq!(probe(root, "champion"), Ok(false), "ordinary merge work is item-targeted");
    set_fixture(
        "loom:pr",
        r#"[{"number":12,"state":"open","pull_request":{},"labels":[{"name":"loom:pr"},{"name":"loom:blocked"}]}]"#,
    );
    assert_eq!(probe(root, "champion"), Ok(true), "a held PR wakes the census");

    set_fixture(
        "loom:blocked",
        r#"[{"number":13,"state":"open","pull_request":{},"labels":[{"name":"loom:blocked"}]}]"#,
    );
    assert_eq!(probe(root, "guide"), Ok(true), "blocked PR opens gate for guide (#8925)");
}

#[cfg(unix)]
#[test]
#[serial(loom_config_env)]
fn forge_queue_probe_finds_eligible_work_after_a_frozen_page() {
    use serde_json::json;

    let probe = forge_queue_probe();
    for (role, label) in [
        ("guide", "loom:issue"),
        ("guide", "loom:building"),
        ("guide", "loom:blocked"),
        ("guide", "loom:epic"),
        ("champion", "loom:epic"),
        ("champion", "loom:blocked,loom:changes-requested"),
    ] {
        let tmp = workspace(ENABLED);
        let root = tmp.path();
        let _env = install_queue_forge(root);
        let mut eligible = json!({
            "number": 101, "state": "open",
            "labels": label.split(',').map(|name| json!({"name": name})).collect::<Vec<_>>(),
        });
        if queue_label_holds_prs(label) {
            eligible["pull_request"] = json!({});
        }
        let frozen: Vec<_> = (1..=100)
            .map(|number| {
                let mut row = eligible.clone();
                row["number"] = json!(number);
                row["labels"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name":"loom:frozen"}));
                row
            })
            .collect();
        std::fs::write(root.join(format!("{label}.json")), json!(frozen).to_string()).unwrap();
        std::fs::write(root.join(format!("{label}.page2.json")), json!([eligible]).to_string())
            .unwrap();
        assert_eq!(probe(root, role), Ok(true), "{role} finds {label} work on page two");
    }
}

#[cfg(unix)]
#[test]
#[serial(loom_config_env)]
fn post_run_merge_probe_counts_unheld_prs_on_later_pages() {
    use serde_json::json;

    let tmp = workspace(ENABLED);
    let root = tmp.path();
    let _env = install_queue_forge(root);
    let held: Vec<_> = (1..=100)
        .map(|number| {
            json!({
                "number": number, "state": "open", "pull_request": {},
                "labels": [{"name": "loom:pr"}, {"name": "loom:blocked"}]
            })
        })
        .collect();
    std::fs::write(root.join("loom:pr.json"), json!(held).to_string()).unwrap();
    std::fs::write(
        root.join("loom:pr.page2.json"),
        r#"[{"number":101,"state":"open","pull_request":{},"labels":[{"name":"loom:pr"}]}]"#,
    )
    .unwrap();
    let ledger = demand::DemandLedger::default();
    demand::record_merge_debt(&demand::forge_merge_probe(), &ledger, root);
    assert_eq!(
        ledger
            .repo_debt(root, Duration::from_secs(60))
            .merge
            .unwrap()
            .total,
        1
    );
}

// -- #17552: an interval tick owes its usage before its root closes ------------

/// The interval caller's cases, on the fixtures the idle caller's use
/// (`role_runner/tests/usage_owed.rs`).
mod usage_owed {
    use super::*;
    use crate::role_runner::tests::usage_owed as owed;
    use crate::telemetry::trace::SpanName;

    /// The reported loss, on the interval path: the dispatch task's
    /// invocation (`run_gated`) returns with the run and the root closed, and
    /// the daemon stops before the task's close-of-tick emit.
    #[test]
    #[serial]
    fn an_interval_tick_stopped_before_its_close_pass_gets_one_run_interrupted_marker() {
        owed::a_stop_before_the_close_pass_leaves_one_run_interrupted_marker(
            "doctor",
            |runner, root| {
                run_gated(
                    runner,
                    Some(&queue_has_work()),
                    root,
                    "doctor",
                    "/loom:doctor",
                    Duration::from_secs(300),
                    None,
                )
            },
        );
    }

    /// The whole interval tick, through the dispatcher's own task: its
    /// invocation owes the usage before the root closes, its close-of-tick
    /// emit pays with the one usage span it measured, and the journal retires
    /// with nothing for the next daemon to mark.
    #[test]
    #[serial]
    #[serial(role_tick_ring)]
    fn an_interval_tick_owes_its_usage_and_its_close_pass_pays() {
        let rt = runtime();
        let _enter = rt.enter();
        let workspace = owed::TracedWorkspace::new();
        let root = workspace.root();
        let factory: RunnerFactory = Arc::new(|root| {
            Box::new(owed::LaunchedRunner::new(&root, RoleTickOutcome::Success).with_transcript())
        });
        let mut d = dispatcher("doctor", factory, admit_only("doctor"));
        let in_progress = new_in_progress_guard();

        let report = d.dispatch_tick(vec![root.clone()], &in_progress);

        assert_eq!(report.spawned.len(), 1, "the tick was admitted");
        let (_, run) = join_one(&rt, &mut d).expect("the run's task did not panic");
        assert_eq!(run.outcome, RoleTickOutcome::Success);
        let journal = owed::only_journal(&root);
        assert!(
            owed::owed_before_root_closed(&journal, &owed::closed_root(&journal)),
            "the interval tick owed its usage before its root closed"
        );
        let (attempt, exported) = owed::closed_then_backfilled(&root);
        let usage = exported.named(&attempt, SpanName::RuntimeUsage);
        assert_eq!(usage.len(), 1, "one usage span for the one model: {usage:?}");
        assert_eq!(usage[0].attributes["loom.tokens.input"], "900");
        assert_eq!(usage[0].attributes["loom.tokens.output"], "120");
        assert!(exported.missing_reasons(&attempt).is_empty());
    }
}
