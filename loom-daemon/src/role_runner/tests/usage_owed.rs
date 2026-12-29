//! An ordinary role tick owes its usage before its root closes (#17552).
//!
//! The ratification lane's sessions have owed theirs since #15911. An idle,
//! interval or roll-resume tick closed its `loom.runtime.run` span and its
//! `loom.role_attempt` root with nothing owed, so a daemon that stopped
//! before the tick's close pass left a journal backfill exported and retired
//! with no usage record of either kind.
//!
//! Nothing here notes a debt or journals one: each test goes through a
//! caller's own entry point, down to the real
//! `lifecycle::role_invocation_classified`, and reads what that left. The
//! interval and roll-resume callers have their cases beside their other
//! tests (`concurrent_dispatch`, `roll_resume`), on this module's fixtures.

use super::*;
use crate::observability::lifecycle::{self, RoleTrace};
use crate::observability::runtime_usage::missing::UsageMissing;
use crate::telemetry::trace::journal::Journal;
use crate::telemetry::trace::store::TraceStore;
use crate::telemetry::trace::{SpanName, SpanRecord, SpanStatus, TraceAttributes, TraceContext};
use crate::telemetry::{TelemetryEnvelope, TelemetryRecord};

// -- fixtures -----------------------------------------------------------------

/// A workspace with tracing on, and everything a tick's close pass and a
/// backfill pass read pointed inside it: a private Claude projects dir, the
/// role-tick journal at its default path, and an empty auto-update state dir
/// (no pause manifest of the host's).
pub(in crate::role_runner) struct TracedWorkspace {
    dir: tempfile::TempDir,
    _env: crate::env_test_support::EnvGuard,
}

impl TracedWorkspace {
    pub(in crate::role_runner) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        fs::create_dir_all(root.join(".loom")).unwrap();
        fs::write(
            root.join(".loom/config.json"),
            r#"{"autonomous":{"roleRunner":{"enabled":true}},"observability":{"enabled":true,"exporter":"otlp","endpoint":"http://127.0.0.1:4318"}}"#,
        )
        .unwrap();
        let _env = stage_backfill_env(dir.path());
        Self { dir, _env }
    }

    pub(in crate::role_runner) fn root(&self) -> PathBuf {
        self.dir.path().join("repo")
    }
}

/// Point a close pass's and a backfill's reads at `dir` (see
/// [`TracedWorkspace`]), for a test that builds its own root.
pub(in crate::role_runner) fn stage_backfill_env(dir: &Path) -> crate::env_test_support::EnvGuard {
    let (config, state) = (dir.join("claude-config"), dir.join("auto-update-state"));
    fs::create_dir_all(&config).unwrap();
    fs::create_dir_all(&state).unwrap();
    crate::env_test_support::EnvGuard::set("CLAUDE_CONFIG_DIR", &config)
        .and_set(crate::sweep_outcomes::ROLE_TICK_TELEMETRY_JOURNAL_PATH_ENV, None)
        .and_set(crate::auto_update::AUTO_UPDATE_STATE_DIR_ENV, Some(state.as_os_str()))
}

/// An ordinary tick's runner from the traced invocation down: `invoke` is the
/// `lifecycle::role_invocation_classified` call
/// `ScriptRoleInvocationRunner::invoke` makes, around a launch that opens the
/// root where the real one does, runs a real child and journals the
/// `loom.runtime.run` span its wrapper would. The outcome is scripted.
pub(in crate::role_runner) struct LaunchedRunner {
    root: PathBuf,
    outcome: RoleTickOutcome,
    /// Whether the session leaves a Claude transcript holding one model's
    /// tokens, for the close pass to measure.
    transcript: bool,
    pub(in crate::role_runner) trace: Option<RoleTrace>,
}

impl LaunchedRunner {
    pub(in crate::role_runner) fn new(root: &Path, outcome: RoleTickOutcome) -> Self {
        Self {
            root: root.to_path_buf(),
            outcome,
            transcript: false,
            trace: None,
        }
    }

    pub(in crate::role_runner) fn with_transcript(mut self) -> Self {
        self.transcript = true;
        self
    }
}

impl RoleInvocationRunner for LaunchedRunner {
    fn invoke(&mut self, role: &str, _prompt: &str) -> RoleTickOutcome {
        let (root, scripted, transcript) =
            (self.root.clone(), self.outcome.clone(), self.transcript);
        let (outcome, trace, _) = lifecycle::role_invocation_classified(&root, role, || {
            launch(&root);
            if transcript {
                land_transcript(&root, role);
            }
            scripted
        });
        self.trace = trace;
        outcome
    }

    fn resolved_launch(&self) -> Option<crate::role_tick_telemetry::ResolvedLaunch> {
        self.trace
            .as_ref()
            .map(|_| crate::role_tick_telemetry::ResolvedLaunch::new("claude-sonnet-5", "high"))
    }

    fn trace_context(&self) -> Option<RoleTrace> {
        self.trace.clone()
    }
}

/// Stand-in for `role_runner::launch`: note the runtime and open the root at
/// the launch, spawn a real child, and journal its `loom.runtime.run` span,
/// closed when the child exits.
fn launch(root: &Path) {
    let mut command = Command::new("true");
    lifecycle::role_runtime::note_launch(&command, Some("claude"));
    let execution = lifecycle::role_command(&mut command).expect("tracing is on for the root");
    let path = TraceStore::new(root).path(root, &execution);
    let saved = TraceStore::load(&path).unwrap();
    let journal = Journal::for_context(&path);
    let at = chrono::Utc::now();
    let mut scope = TraceAttributes::new();
    scope.insert("loom.runtime".into(), "claude".into());
    let run = journal
        .start(
            saved.context.child_at(SpanName::RuntimeRun.as_str(), at),
            Some(&saved.context),
            SpanName::RuntimeRun,
            at,
            scope,
        )
        .unwrap();
    let mut child = command.spawn().unwrap();
    lifecycle::role_child_spawned(child.id());
    child.wait().unwrap();
    journal
        .finish(&run, chrono::Utc::now(), SpanStatus::Ok, TraceAttributes::new())
        .unwrap();
    lifecycle::role_child_exited("success");
}

/// The transcript a `/loom:<role>` Claude session leaves in the tick's
/// window: one assistant turn, 900 tokens in and 120 out.
fn land_transcript(root: &Path, role: &str) {
    let project = crate::transcript_tokens::claude_projects_dir()
        .expect("CLAUDE_CONFIG_DIR names the staged projects dir")
        .join(crate::transcript_tokens::project_slug(root));
    fs::create_dir_all(&project).unwrap();
    let at = chrono::Utc::now().to_rfc3339();
    let head = serde_json::json!({
        "type": "user",
        "timestamp": at,
        "message": {"role": "user", "content": format!(
            "<command-message>loom:{role}</command-message>\n\
             <command-name>/loom:{role}</command-name>\n<command-args></command-args>"
        )},
    });
    let turn = serde_json::json!({
        "type": "assistant",
        "timestamp": at,
        "message": {
            "model": "claude-sonnet-5",
            "usage": {"input_tokens": 900, "output_tokens": 120},
        },
    });
    fs::write(project.join(format!("{role}-tick-session.jsonl")), format!("{head}\n{turn}\n"))
        .unwrap();
}

/// The one trace journal under `root`: a fresh workspace that ran one tick.
pub(in crate::role_runner) fn only_journal(root: &Path) -> Journal {
    let dir = TraceStore::new(root)
        .path(root, "")
        .parent()
        .unwrap()
        .to_path_buf();
    let mut journals: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect();
    assert_eq!(journals.len(), 1, "one tick, one journal: {journals:?}");
    Journal::from_path(journals.remove(0))
}

/// The tick's `loom.role_attempt` root, as its journal closed it.
pub(in crate::role_runner) fn closed_root(journal: &Journal) -> SpanRecord {
    journal
        .completed()
        .unwrap()
        .into_iter()
        .find(|span| span.name == SpanName::RoleAttempt && span.parent_span_id.is_none())
        .expect("the tick's loom.role_attempt root is closed")
}

/// The context of the marker a tick under `root` owes: the
/// `loom.runtime.usage_missing` span the close pass would write, whose id
/// derives from the root alone.
fn marker_of(root: &SpanRecord) -> TraceContext {
    let trace = RoleTrace {
        context: root.context.clone(),
        execution: root.attributes["loom.sweep_id"].clone(),
        started_at: root.started_at,
        failure: None,
        judge: None,
    };
    crate::role_tick_telemetry::usage::missing_span(
        &trace,
        "",
        root.ended_at,
        None,
        UsageMissing::RunInterrupted,
    )
    .context
}

/// Whether the tick under `root` journalled the usage it owes **before** its
/// root closed. The journal is append-only, so the order of its lines is the
/// order of the writes: the marker's open entry, this process its owner and
/// `run_interrupted` its reason, ahead of the root's completion. A close pass
/// that later paid the debt does not remove that line.
pub(in crate::role_runner) fn owed_before_root_closed(
    journal: &Journal,
    root: &SpanRecord,
) -> bool {
    let marker = marker_of(root);
    let lines: Vec<serde_json::Value> = fs::read_to_string(journal.path())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let record = |line: &serde_json::Value, event: &str, at: &[&str]| -> Option<SpanRecord> {
        (line["event"] == event).then_some(())?;
        let span = at.iter().fold(&line["span"], |value, key| &value[*key]);
        serde_json::from_value(span.clone()).ok()
    };
    let owed = lines.iter().position(|line| {
        line["span"]["owner_pid"] == std::process::id()
            && record(line, "Started", &["record"]).is_some_and(|span| {
                span.context == marker
                    && span.name == SpanName::RuntimeUsageMissing
                    && span.parent_span_id.as_ref() == Some(&root.context.span_id)
                    && span.attributes["loom.usage.missing_reason"] == "run_interrupted"
            })
    });
    let closed = lines.iter().position(|line| {
        record(line, "Completed", &[]).is_some_and(|span| span.context == root.context)
    });
    matches!((owed, closed), (Some(owed), Some(closed)) if owed < closed)
}

/// The daemon that owed `root`'s tick its usage exits: what its stop leaves,
/// seen from the daemon that starts next.
pub(in crate::role_runner) fn owner_gone(journal: &Journal, root: &SpanRecord) {
    let mut child = Command::new("true").spawn().unwrap();
    let gone = child.id();
    child.wait().unwrap();
    let marker = marker_of(root);
    journal.set_owner(&marker, gone).unwrap();
    journal.set_supervisor(&marker, gone).unwrap();
}

/// The export queue a backfill pass offers to: what reaches the store.
#[derive(Default)]
pub(in crate::role_runner) struct Exported(Mutex<Vec<SpanRecord>>);

impl crate::observability::queue::QueueSink for Exported {
    fn offer(&self, _: TelemetryEnvelope) {}

    fn offer_durable(&self, envelope: TelemetryEnvelope) -> std::io::Result<()> {
        if let TelemetryRecord::Span(span) = envelope.record {
            self.0.lock().unwrap().push(span);
        }
        Ok(())
    }
}

impl Exported {
    /// Every exported span of `name` on `root`'s trace.
    pub(in crate::role_runner) fn named(
        &self,
        root: &SpanRecord,
        name: SpanName,
    ) -> Vec<SpanRecord> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|span| span.context.trace_id == root.context.trace_id && span.name == name)
            .cloned()
            .collect()
    }

    /// The `loom.usage.missing_reason` of each `usage_missing` span exported
    /// on `root`'s trace.
    pub(in crate::role_runner) fn missing_reasons(&self, root: &SpanRecord) -> Vec<String> {
        self.named(root, SpanName::RuntimeUsageMissing)
            .iter()
            .map(|span| span.attributes["loom.usage.missing_reason"].clone())
            .collect()
    }
}

/// One real backfill pass over `root`, as the daemon runs it: recovery, the
/// drain into the export queue, retirement.
pub(in crate::role_runner) fn backfill(root: &Path, exported: &Exported) {
    lifecycle::backfill(root, exported);
}

/// The restart the issue reports, through one caller's entry point. `invoke`
/// runs a spawned tick as far as that caller does before its close pass —
/// the run closed, the root closed — and the daemon stops there. The journal
/// is kept while the daemon that owes it lives; the next daemon's backfill
/// writes the run's one `run_interrupted` word on the tick's root and only
/// then retires it; a further pass adds nothing.
pub(in crate::role_runner) fn a_stop_before_the_close_pass_leaves_one_run_interrupted_marker(
    role: &'static str,
    invoke: impl FnOnce(&mut LaunchedRunner, &Path) -> Option<invocation::InvocationOutcome>,
) {
    let workspace = TracedWorkspace::new();
    let root = workspace.root();
    let mut runner =
        LaunchedRunner::new(&root, RoleTickOutcome::Failure("timed out".into())).with_transcript();

    let invocation = invoke(&mut runner, &root).expect("the tick was invoked");
    // The daemon stops here: nothing closes this tick's telemetry.
    let trace = invocation
        .trace
        .expect("a launched tick hands back its trace");
    drop(runner);

    let journal = only_journal(&root);
    let attempt = closed_root(&journal);
    assert_eq!(attempt.context, trace.context);
    assert!(journal.active().unwrap().is_empty(), "the run and the root are closed");
    let owed = journal.owed().unwrap();
    assert_eq!(owed.len(), 1, "the {role} tick owes its usage: {owed:?}");
    assert_eq!(owed[0].owner_pid, std::process::id());
    assert_eq!(owed[0].record.parent_span_id.as_ref(), Some(&trace.context.span_id));
    assert!(owed_before_root_closed(&journal, &attempt), "owed before the root closed");

    // The daemon that owes it is alive: the run and its root are exported,
    // the journal stays, and nobody writes the word for it.
    let exported = Exported::default();
    backfill(&root, &exported);
    assert_eq!(exported.named(&attempt, SpanName::RuntimeRun).len(), 1, "the run is exported");
    assert_eq!(exported.named(&attempt, SpanName::RoleAttempt).len(), 1);
    assert!(journal.path().exists(), "an owing journal does not retire");
    assert_eq!(journal.owed().unwrap().len(), 1, "a live daemon's debt is untouched");
    assert!(exported.missing_reasons(&attempt).is_empty());

    // It is gone: the next daemon's backfill pays, exports and retires.
    owner_gone(&journal, &attempt);
    backfill(&root, &exported);
    let missing = exported.named(&attempt, SpanName::RuntimeUsageMissing);
    assert_eq!(missing.len(), 1, "one word for the run: {missing:?}");
    assert_eq!(missing[0].attributes["loom.usage.missing_reason"], "run_interrupted");
    assert_eq!(missing[0].parent_span_id.as_ref(), Some(&trace.context.span_id));
    assert_eq!(missing[0].attributes["loom.role"], role);
    assert_eq!(missing[0].attributes["loom.sweep_id"], trace.execution);
    assert!(!journal.path().exists(), "paid, drained, retired");

    backfill(&root, &exported);
    assert_eq!(exported.missing_reasons(&attempt), ["run_interrupted"], "no second marker");
    // Nothing read the transcript the session left, and nothing claims to have.
    assert!(exported.named(&attempt, SpanName::RuntimeUsage).is_empty());
    assert_eq!(exported.named(&attempt, SpanName::RuntimeRun).len(), 1);
}

/// Close a tick that ran to its close pass, then let the daemon that ran it
/// exit and the next one backfill, twice. Returns what was exported: the
/// journal owed nothing after the close pass, so it drained and retired and
/// recovery had no word of its own to add.
pub(in crate::role_runner) fn closed_then_backfilled(root: &Path) -> (SpanRecord, Exported) {
    let journal = only_journal(root);
    let attempt = closed_root(&journal);
    assert!(journal.owed().unwrap().is_empty(), "the close pass left nothing owed");
    owner_gone(&journal, &attempt);
    let exported = Exported::default();
    backfill(root, &exported);
    assert!(!journal.path().exists(), "nothing owed: drained and retired");
    backfill(root, &exported);
    assert!(
        !exported
            .missing_reasons(&attempt)
            .contains(&"run_interrupted".to_string()),
        "a tick whose close pass ran is never marked interrupted"
    );
    (attempt, exported)
}

/// One of each outcome a runner can hand back. The match below is total, so a
/// new variant does not compile until it is listed here.
fn every_outcome() -> Vec<RoleTickOutcome> {
    let outcomes = vec![
        RoleTickOutcome::Success,
        RoleTickOutcome::Failure("exit 1".into()),
        RoleTickOutcome::LoadSkipped {
            load_per_core: 4.2,
            detail: "timed out under load".into(),
        },
        RoleTickOutcome::RuntimeRejected(crate::runtime_admission::RuntimeRejection {
            role: "hermit".into(),
            runtime: "codex".into(),
            source: crate::runtime_admission::RuntimeSource::RoleConfig,
            unmet_capabilities: vec!["isolation".into()],
            reason: "unmet".into(),
            exhausted_summary_line: None,
        }),
        RoleTickOutcome::NoTokenPool,
        RoleTickOutcome::PoolExhausted {
            total: 20,
            next_clear_at: chrono::Utc::now() + chrono::Duration::minutes(15),
            pool: CredentialPool::ClaudeTokens,
            hold: PoolHold::SelfHealing,
        },
        RoleTickOutcome::ModelRuntimeMismatch(ModelRuntimeMismatch {
            role: "hermit".into(),
            runtime: "codex".into(),
            model: "opus".into(),
            model_source: "default".into(),
            reason: "family conflict".into(),
        }),
        RoleTickOutcome::QueueEmpty,
        RoleTickOutcome::QueueUnchanged(crate::role_runner::fleet_pass::PassSkip::Completed),
    ];
    for outcome in &outcomes {
        match outcome {
            RoleTickOutcome::Success
            | RoleTickOutcome::Failure(_)
            | RoleTickOutcome::LoadSkipped { .. }
            | RoleTickOutcome::RuntimeRejected(_)
            | RoleTickOutcome::NoTokenPool
            | RoleTickOutcome::PoolExhausted { .. }
            | RoleTickOutcome::ModelRuntimeMismatch(_)
            | RoleTickOutcome::QueueEmpty
            | RoleTickOutcome::QueueUnchanged(_) => {}
        }
    }
    outcomes
}

// -- the idle caller ----------------------------------------------------------

/// The reported loss, on the idle path: `run_idle_invocation`'s invocation
/// (`invoke_with_collision_probe`) returns with the run and the root closed,
/// and the daemon stops before `close_role_tick`.
#[test]
#[serial]
fn an_idle_tick_stopped_before_its_close_pass_gets_one_run_interrupted_marker() {
    a_stop_before_the_close_pass_leaves_one_run_interrupted_marker("hermit", |runner, root| {
        Some(invoke_with_collision_probe(
            runner,
            root,
            "hermit",
            "/loom:hermit",
            HERMIT_INTERVAL,
        ))
    });
}

/// The normal close, measured: the whole idle tick owes its usage before its
/// root closes, and its close pass pays with the one `loom.runtime.usage`
/// span carrying the session's tokens. The journal then retires, and the
/// next daemon adds no marker.
#[test]
#[serial]
fn an_idle_tick_pays_its_debt_with_the_usage_it_measured() {
    let workspace = TracedWorkspace::new();
    let root = workspace.root();
    let mut runner = LaunchedRunner::new(&root, RoleTickOutcome::Success).with_transcript();

    run_idle_invocation(&mut runner, &root, "hermit", "/loom:hermit", HERMIT_INTERVAL);

    let journal = only_journal(&root);
    assert!(
        owed_before_root_closed(&journal, &closed_root(&journal)),
        "the idle tick owed its usage before its root closed"
    );
    let (attempt, exported) = closed_then_backfilled(&root);
    let usage = exported.named(&attempt, SpanName::RuntimeUsage);
    assert_eq!(usage.len(), 1, "one usage span for the one model: {usage:?}");
    assert_eq!(usage[0].parent_span_id.as_ref(), Some(&attempt.context.span_id));
    assert_eq!(usage[0].attributes["loom.model"], "claude-sonnet-5");
    assert_eq!(usage[0].attributes["loom.tokens.input"], "900");
    assert_eq!(usage[0].attributes["loom.tokens.output"], "120");
    assert!(exported.missing_reasons(&attempt).is_empty(), "measured, so nothing is missing");
}

/// The normal close, unreadable: the session left nothing to attribute, so
/// the close pass pays the debt with its own `usage_missing` span and its own
/// reason — the marker's span id, completed once, never `run_interrupted`.
#[test]
#[serial]
fn an_idle_tick_pays_its_debt_with_why_its_usage_is_missing() {
    let workspace = TracedWorkspace::new();
    let root = workspace.root();
    let mut runner = LaunchedRunner::new(&root, RoleTickOutcome::Success);

    run_idle_invocation(&mut runner, &root, "hermit", "/loom:hermit", HERMIT_INTERVAL);

    let journal = only_journal(&root);
    assert!(owed_before_root_closed(&journal, &closed_root(&journal)));
    let (attempt, exported) = closed_then_backfilled(&root);
    assert_eq!(
        exported.missing_reasons(&attempt),
        ["no_attributable_usage"],
        "one usage_missing span, with the close pass's reason"
    );
    let missing = exported.named(&attempt, SpanName::RuntimeUsageMissing);
    assert_eq!(missing[0].parent_span_id.as_ref(), Some(&attempt.context.span_id));
    assert!(exported.named(&attempt, SpanName::RuntimeUsage).is_empty());
}

/// No debt is one a live daemon cannot pay. The close pass reads usage only
/// for an outcome that launched a session (`RoleTickResult::spawned`) and
/// writes neither span for any other, so a launched tick is owed its usage
/// exactly when its outcome is one the close pass pays. Production launches
/// close with `Success`, `Failure` or `LoadSkipped` only; this hands a
/// launched tick every outcome there is, and each one's journal owes nothing
/// after its close pass and retires.
#[test]
#[serial]
fn a_launched_tick_owes_its_usage_only_for_an_outcome_its_close_pass_pays() {
    for outcome in every_outcome() {
        let label = format!("{outcome:?}");
        let spawned = crate::role_tick_telemetry::classify(&outcome).0.spawned();
        let a_launch_returns_it = matches!(
            outcome,
            RoleTickOutcome::Success
                | RoleTickOutcome::Failure(_)
                | RoleTickOutcome::LoadSkipped { .. }
        );
        assert!(
            spawned || !a_launch_returns_it,
            "{label}: a launch's outcome has its usage read"
        );
        let workspace = TracedWorkspace::new();
        let root = workspace.root();
        let mut runner = LaunchedRunner::new(&root, outcome);

        run_idle_invocation(&mut runner, &root, "hermit", "/loom:hermit", HERMIT_INTERVAL);

        assert!(runner.trace.is_some(), "{label}: the tick launched");
        let journal = only_journal(&root);
        assert_eq!(
            owed_before_root_closed(&journal, &closed_root(&journal)),
            spawned,
            "{label}: owed exactly when the close pass reads usage"
        );
        let (attempt, exported) = closed_then_backfilled(&root);
        let records = exported.named(&attempt, SpanName::RuntimeUsage).len()
            + exported
                .named(&attempt, SpanName::RuntimeUsageMissing)
                .len();
        assert_eq!(records, usize::from(spawned), "{label}: one usage record, or none owed");
    }
}
