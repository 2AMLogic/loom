//! #10640: a failed `loom.role_attempt` says why — class, exit code and a
//! one-line status message — and no longer repeats `failure` as its
//! admission reason.
#![allow(clippy::unwrap_used)]

use super::super::{admission_attributes, attributes, Journal, SpanName, SpanStatus};
use super::*;
use crate::ram_peaks::{MemoryEvents, ScopeMemory};
use crate::telemetry::trace::TraceContext;
use chrono::Utc;

fn failure() -> RoleFailure {
    RoleFailure::new("exit-1", Some(1), "role child exited with code 1")
}

#[test]
fn a_failure_reports_its_note_or_the_explicit_fallback() {
    let outcome = RoleTickOutcome::Failure("free-form".into());
    assert_eq!(for_outcome(&outcome, Some(failure())), Some(failure()));
    let fallback = for_outcome(&outcome, None).unwrap();
    assert_eq!(fallback.class(), UNCLASSIFIED);
    assert_eq!(fallback.class(), "unclassified:after-launch");
    assert_eq!(fallback.exit_code(), None);
    assert!(!fallback.message().is_empty());
}

#[test]
fn only_a_failure_reports_one() {
    for outcome in [
        RoleTickOutcome::Success,
        RoleTickOutcome::QueueEmpty,
        RoleTickOutcome::NoTokenPool,
        RoleTickOutcome::LoadSkipped {
            load_per_core: 4.2,
            detail: "deferred".into(),
        },
    ] {
        assert_eq!(for_outcome(&outcome, Some(failure())), None, "{outcome:?}");
    }
}

#[test]
fn the_message_is_one_bounded_line() {
    let failure = RoleFailure::new("x", None, &format!("  a\nb\tc{}  ", "é".repeat(300)));
    assert!(failure.message().starts_with("a b c"));
    assert!(failure.message().len() <= 256);
    assert!(!failure.message().chars().any(char::is_control));
}

#[test]
fn the_attributes_carry_the_class_the_code_and_the_message() {
    let attrs = failure().attributes();
    assert_eq!(attrs[FAILURE_CLASS], "exit-1");
    assert_eq!(attrs[EXIT_CODE], "1");
    assert_eq!(attrs[STATUS_MESSAGE], "role child exited with code 1");
    let no_code = RoleFailure::new("timeout-ceiling", None, "ran past the timeout").attributes();
    assert!(!no_code.contains_key(EXIT_CODE), "no exit code is absent, never 0");
}

/// #16273: a `memory-ceiling` failure carries the scope's peak and limit
/// beside the class, under the `scope.memory` record's own keys; without a
/// limit the limit attribute is absent, never 0. Every other class carries
/// neither.
#[test]
fn a_memory_ceiling_failure_carries_the_scope_peak_and_limit() {
    let memory = ScopeMemory {
        peak_bytes: 8 * 1024 * 1024 * 1024,
        limit_bytes: Some(8 * 1024 * 1024 * 1024),
        events: MemoryEvents {
            max: 3,
            oom_kill: 1,
        },
    };
    let at_ceiling = RoleFailure::memory_ceiling(&memory, Some(137));
    assert_eq!(at_ceiling.class(), MEMORY_CEILING_CLASS);
    assert_eq!(at_ceiling.class(), step::MEMORY_CEILING.class);
    assert_eq!(at_ceiling.exit_code(), Some(137));
    assert_eq!(at_ceiling.scope(), Some((memory.peak_bytes, memory.limit_bytes)));
    assert_eq!(
        at_ceiling.message(),
        "agent was killed at its scope's memory ceiling (MemoryMax=8589934592, peak=8589934592 bytes)"
    );
    let attrs = at_ceiling.attributes();
    assert_eq!(attrs[FAILURE_CLASS], "memory-ceiling");
    assert_eq!(attrs[EXIT_CODE], "137");
    assert_eq!(attrs[SCOPE_PEAK_BYTES], "8589934592");
    assert_eq!(attrs[SCOPE_LIMIT_BYTES], "8589934592");
    let uncapped = RoleFailure::memory_ceiling(
        &ScopeMemory {
            limit_bytes: None,
            ..memory
        },
        None,
    )
    .attributes();
    assert!(!uncapped.contains_key(SCOPE_LIMIT_BYTES));
    assert!(!uncapped.contains_key(EXIT_CODE));
    assert!(!failure().attributes().contains_key(SCOPE_PEAK_BYTES));
}

/// The pre-#10640 `failure` literal only repeated `loom.result`; the other
/// reasons, which do say something, are unchanged.
#[test]
fn a_failed_attempt_no_longer_repeats_failure_as_its_admission_reason() {
    let failed = admission_attributes(&RoleTickOutcome::Failure("exit 1".into()));
    assert!(!failed.contains_key("loom.admission.reason"), "{failed:?}");
    let deferred = admission_attributes(&RoleTickOutcome::LoadSkipped {
        load_per_core: 4.2,
        detail: "deferred".into(),
    });
    assert_eq!(deferred["loom.admission.reason"], "load-ceiling");
}

#[test]
fn failure_attributes_survive_the_span_allowlist() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&dir.path().join("root.json"));
    let root = TraceContext::root(true);
    let active = journal
        .start(
            root.child(),
            Some(&root),
            SpanName::RoleAttempt,
            Utc::now(),
            attributes(&[("loom.role", "judge")]),
        )
        .unwrap();
    journal
        .finish(&active, Utc::now(), SpanStatus::Error, failure().attributes())
        .unwrap();
    let mut spans = Vec::new();
    journal
        .drain(|record| {
            spans.push(record);
            Ok(())
        })
        .unwrap();
    assert_eq!(spans.len(), 1);
    for (key, value) in failure().attributes() {
        assert_eq!(spans[0].attributes.get(&key), Some(&value), "allowlist dropped {key}");
    }
}

const COLLECTOR_CONFIG: &str =
    include_str!("../../../../../defaults/observability/collector/config.yaml");

/// The gateway Collector's span `keep_keys` (the same parse the ops contract
/// test uses).
fn span_keep_keys() -> std::collections::BTreeSet<String> {
    let mut current = String::new();
    let mut keys = std::collections::BTreeSet::new();
    for line in COLLECTOR_CONFIG.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("- context:") {
            current = rest.trim().to_string();
        }
        if current == "span" && trimmed.contains("keep_keys(") {
            keys.extend(trimmed.split('"').skip(1).step_by(2).map(str::to_string));
        }
    }
    keys
}

#[test]
fn gateway_collector_keeps_every_role_failure_attribute() {
    let keep = span_keep_keys();
    for key in ROLE_FAILURE_ATTRIBUTE_KEYS {
        assert!(keep.contains(*key), "collector span keep_keys lacks {key}");
    }
}

/// #12028: `role_tick.outcome` is a log record; the same key must survive the
/// gateway's log `keep_keys`.
#[test]
fn gateway_collector_keeps_the_failure_class_on_log_records() {
    let mut in_log = false;
    let mut kept = false;
    for line in COLLECTOR_CONFIG.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("- context:") {
            in_log = rest.trim() == "log";
        }
        if in_log && trimmed.contains("keep_keys(") {
            kept |= trimmed.contains(&format!("\"{FAILURE_CLASS}\""));
        }
    }
    assert!(kept, "collector log keep_keys lacks {FAILURE_CLASS}");
}

#[test]
fn every_pre_launch_site_has_its_own_bounded_non_fallback_class() {
    let mut seen = std::collections::BTreeSet::new();
    for site in pre_launch::ALL {
        assert!(!site.class.starts_with("unclassified"), "{}", site.class);
        assert!(
            site.class
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'-'),
            "{} is not kebab-case",
            site.class
        );
        assert!(seen.insert(site.class), "duplicate class {}", site.class);
        let failure = RoleFailure::new(site.class, None, site.message);
        assert!(failure.message().len() <= 256);
        assert!(!failure.message().chars().any(char::is_control));
    }
}

/// #12480: the step classes are a closed, bounded, distinct vocabulary, and
/// the class (not the exit code) is what `role_tick.outcome` exports.
#[test]
fn every_step_class_is_bounded_distinct_and_non_fallback() {
    let mut seen = std::collections::BTreeSet::new();
    for site in step::ALL {
        assert!(!site.class.starts_with("unclassified"), "{}", site.class);
        assert!(
            site.class
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'-'),
            "{} is not kebab-case",
            site.class
        );
        assert!(seen.insert(site.class), "duplicate class {}", site.class);
        assert!(pre_launch::ALL.iter().all(|p| p.class != site.class));
        let failure = site.failure(Some(3));
        assert_eq!(failure.class(), site.class);
        assert!(failure.message().len() <= 256);
        assert!(!failure.message().chars().any(char::is_control));
    }
}

#[test]
fn a_tick_refused_before_launch_returns_the_class_its_site_noted() {
    let dir = tempfile::tempdir().unwrap();
    let (outcome, trace, unlaunched) =
        super::super::role_invocation_classified(dir.path(), "judge", || {
            pre_launch::note(pre_launch::WRITE_SCOPE_REFUSED);
            RoleTickOutcome::Failure("write scope refused".into())
        });
    assert!(matches!(outcome, RoleTickOutcome::Failure(_)));
    assert!(trace.is_none(), "a pre-launch refusal journals no span");
    assert_eq!(unlaunched.as_ref().map(RoleFailure::class), Some("write-scope-refused"));

    let (_, _, unnoted) = super::super::role_invocation_classified(dir.path(), "judge", || {
        RoleTickOutcome::Failure("no site noted".into())
    });
    assert_eq!(unnoted.as_ref().map(RoleFailure::class), Some(UNCLASSIFIED_PRE_LAUNCH));

    let (_, _, skip) = super::super::role_invocation_classified(dir.path(), "judge", || {
        pre_launch::note(pre_launch::WRITE_SCOPE_REFUSED);
        RoleTickOutcome::QueueEmpty
    });
    assert_eq!(skip, None, "a skip carries no failure class");
}

mod role_invocation_close {
    use super::super::super::{
        role_child_exited, role_child_spawned, role_command, role_invocation, RoleTrace,
    };
    use super::*;
    use crate::telemetry::trace::{store::TraceStore, SpanRecord};
    use std::path::Path;
    use std::process::Command;

    fn traced_root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".loom")).unwrap();
        std::fs::write(
            dir.path().join(".loom/config.json"),
            r#"{"observability":{"enabled":true,"exporter":"otlp","endpoint":"http://127.0.0.1:4318"}}"#,
        )
        .unwrap();
        dir
    }

    /// Stand-in for `role_runner::launch`: open the span at the launch and
    /// spawn a real child.
    fn launch(result: &str) {
        let mut command = Command::new("true");
        role_command(&mut command);
        let mut child = command.spawn().unwrap();
        role_child_spawned(child.id());
        child.wait().unwrap();
        role_child_exited(result);
    }

    fn root_span(root: &Path, trace: &RoleTrace) -> SpanRecord {
        let store = TraceStore::new(root);
        let journal = Journal::for_context(&store.path(root, &trace.execution));
        let mut spans = Vec::new();
        journal
            .drain(|s| {
                spans.push(s);
                Ok(())
            })
            .unwrap();
        spans
            .into_iter()
            .find(|s| s.context == trace.context)
            .unwrap()
    }

    #[test]
    #[serial_test::serial] // `loom.repo` resolution reads the process-global `LOOM_REPO`
    fn a_launched_tick_that_failed_closes_with_its_noted_cause() {
        let dir = traced_root();
        let (_, trace) = role_invocation(dir.path(), "judge", || {
            launch("failure");
            note_role_failure(failure());
            RoleTickOutcome::Failure("`spawn-codex.sh` exited with exit status: 1: tail".into())
        });
        let trace = trace.unwrap();
        assert_eq!(trace.failure, Some(failure()), "the trace carries the failure cause");
        let span = root_span(dir.path(), &trace);
        assert_eq!(span.status, SpanStatus::Error);
        assert_eq!(span.attributes["loom.result"], "failure");
        assert_eq!(span.attributes[FAILURE_CLASS], "exit-1");
        assert_eq!(span.attributes[EXIT_CODE], "1");
        assert_eq!(span.attributes[STATUS_MESSAGE], "role child exited with code 1");
        assert!(!span.attributes.contains_key("loom.admission.reason"));
        assert!(
            span.attributes.values().all(|v| !v.contains("spawn-codex")),
            "the outcome's free-form text stays off the span"
        );
    }

    #[test]
    #[serial_test::serial]
    fn an_unnoted_failure_closes_as_explicitly_unclassified() {
        let dir = traced_root();
        let (_, trace) = role_invocation(dir.path(), "champion", || {
            launch("failure");
            RoleTickOutcome::Failure("boom".into())
        });
        let span = root_span(dir.path(), &trace.unwrap());
        assert_eq!(span.attributes[FAILURE_CLASS], UNCLASSIFIED);
        assert!(!span.attributes.contains_key(EXIT_CODE));
    }

    /// A note left on the thread by an earlier tick never describes this one.
    #[test]
    #[serial_test::serial]
    fn a_stale_note_never_reaches_a_later_tick() {
        let dir = traced_root();
        note_role_failure(failure());
        let (_, trace) = role_invocation(dir.path(), "judge", || {
            launch("failure");
            RoleTickOutcome::Failure("boom".into())
        });
        let trace = trace.unwrap();
        assert_eq!(trace.failure.as_ref().map(RoleFailure::class), Some(UNCLASSIFIED));
        note_role_failure(failure());
        let (_, trace) = role_invocation(dir.path(), "judge", || {
            launch("success");
            RoleTickOutcome::Success
        });
        let trace = trace.unwrap();
        assert_eq!(trace.failure, None);
        let span = root_span(dir.path(), &trace);
        assert!(!span.attributes.contains_key(FAILURE_CLASS));
        assert!(!span.attributes.contains_key(STATUS_MESSAGE));
    }
}

/// #12481: `unclassified:pre-launch` is an alarm fallback, so every
/// `return RoleTickOutcome::Failure(..)` in the launch path must have noted a
/// class (`pre_launch::note` before a spawn, `hold.failure` after) shortly
/// before it. A source scan, since the sites are spread over a spawn path that
/// cannot be driven end to end here.
#[test]
fn every_failure_return_in_the_launch_path_notes_a_class() {
    const WINDOW: usize = 30;
    for (file, source) in [
        ("role_runner/launch.rs", include_str!("../../../role_runner/launch.rs")),
        ("role_runner/invocation.rs", include_str!("../../../role_runner/invocation.rs")),
    ] {
        let lines: Vec<&str> = source.lines().collect();
        let mut sites = 0;
        for (i, line) in lines.iter().enumerate() {
            if !line.contains("return RoleTickOutcome::Failure(") {
                continue;
            }
            sites += 1;
            let noted = lines[i.saturating_sub(WINDOW)..i]
                .iter()
                .any(|l| l.contains("pre_launch::note(") || l.contains("hold.failure("));
            assert!(noted, "{file}:{}: a Failure return notes no failure class", i + 1);
        }
        assert!(sites > 0, "{file}: the scan found no Failure return; update this test");
    }
}

/// #12481: a launched tick the version roll stopped is an interruption, so its
/// `role_tick.outcome` class is `roll-interrupted` (not the pre-launch
/// fallback), even when a site had noted a class for the stop's consequences.
#[test]
fn a_roll_stopped_failure_reports_roll_interrupted() {
    let failed = RoleTickOutcome::Failure("exited with signal 15".into());
    assert_eq!(for_roll_stopped(&failed).unwrap().class(), ROLL_INTERRUPTED);
    assert_eq!(for_roll_stopped(&failed).unwrap().class(), "roll-interrupted");
    assert_eq!(for_roll_stopped(&RoleTickOutcome::Success), None);
}

#[test]
#[serial_test::serial]
fn claude_and_codex_runtime_run_errors_carry_failure_class_and_status_message() {
    use super::super::{
        attributes, role_child_exited_with_evidence, role_child_spawned, role_command,
        role_invocation, role_session::LaunchSessionEvidence, Journal, RoleSlot, ROLE_CONTEXT,
    };
    use crate::telemetry::trace::{store::TraceStore, SpanName, SpanStatus};
    use std::process::Command;

    const STARTED: &str = "# LOOM_CLI_START runtime=x\nPRIVATE_DIAGNOSTIC\n";
    const TRANSIENT: &str = "# LOOM_CLI_START runtime=x\nExecution error\nPRIVATE_DIAGNOSTIC\n";
    for (runtime, result, region, code, expected_class) in [
        // #17686: the launch's own section and exit code name the class.
        ("claude", "failure", Some(TRANSIENT), Some(1), "execution-error"),
        ("codex", "failure", Some(TRANSIENT), Some(1), "execution-error"),
        ("claude", "failure", Some(STARTED), Some(1), "exit-1"),
        ("codex", "failure", Some(STARTED), Some(3), "exit-3"),
        ("claude", "failure", None, Some(1), "exit-1"),
        ("claude", "failure", Some(TRANSIENT), None, "execution-error"),
        // Neither to read: the explicit fallback.
        ("claude", "failure", None, None, UNCLASSIFIED),
        ("codex", "failure", None, None, UNCLASSIFIED),
        // An observed signal needs neither, and neither renames it.
        ("claude", "signal", None, None, "killed-by-signal"),
        ("codex", "signal", Some(TRANSIENT), None, "killed-by-signal"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".loom")).unwrap();
        std::fs::write(
            dir.path().join(".loom/config.json"),
            r#"{"observability":{"enabled":true,"exporter":"otlp","endpoint":"http://127.0.0.1:4318"}}"#,
        )
        .unwrap();

        let (_, trace) = role_invocation(dir.path(), "judge", || {
            let mut cmd = Command::new("true");
            role_command(&mut cmd);
            role_child_spawned(std::process::id());
            ROLE_CONTEXT.with(|slot| {
                let slot = slot.borrow();
                let Some(RoleSlot::Open(attempt)) = slot.as_ref() else {
                    panic!("attempt open");
                };
                let _run = attempt
                    .child(SpanName::RuntimeRun, attributes(&[("loom.runtime", runtime)]))
                    .unwrap();
            });
            let evidence = LaunchSessionEvidence {
                runtime: Some(runtime),
                log_region: region,
                exit_code: code,
                ..Default::default()
            };
            role_child_exited_with_evidence(result, None, Some(&evidence));
            RoleTickOutcome::Failure("boom".into())
        });
        let trace = trace.unwrap();
        let store = TraceStore::new(dir.path());
        let journal = Journal::for_context(&store.path(dir.path(), &trace.execution));
        let mut spans = Vec::new();
        journal
            .drain(|s| {
                spans.push(s);
                Ok(())
            })
            .unwrap();
        let run = spans
            .into_iter()
            .find(|s| s.name == SpanName::RuntimeRun)
            .unwrap_or_else(|| panic!("expected RuntimeRun span for {runtime}/{result}"));
        assert_eq!(run.status, SpanStatus::Error, "{runtime}/{result}");
        assert_eq!(
            run.attributes.get(FAILURE_CLASS).map(String::as_str),
            Some(expected_class),
            "{runtime}/{result} missing failure_class: {:?}",
            run.attributes
        );
        assert!(
            run.attributes
                .get(STATUS_MESSAGE)
                .is_some_and(|m| m.contains(expected_class)),
            "{runtime}/{result} missing status_message: {:?}",
            run.attributes
        );
        assert!(
            run.attributes
                .values()
                .all(|v| !v.contains("PRIVATE_DIAGNOSTIC")),
            "{runtime}/{result} put log text on the span: {:?}",
            run.attributes
        );
    }
}
