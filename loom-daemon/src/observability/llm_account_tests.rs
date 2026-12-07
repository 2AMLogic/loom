use super::*;
use crate::telemetry::trace::{journal::Journal, store::TraceStore, SpanStatus, TraceContext};

fn stamped(runtime: &str, account: Option<&str>) -> TraceAttributes {
    let mut a = TraceAttributes::new();
    stamp(&mut a, runtime, account);
    a
}

#[test]
fn every_pooled_runtime_names_its_seat() {
    for runtime in ["claude", "codex", "pi", "opencode", "kimi", "agy"] {
        assert_eq!(stamped(runtime, Some("agent-2"))[KEY], "agent-2", "{runtime}");
    }
}

#[test]
fn only_codex_carries_the_alias_beside_it() {
    let codex = stamped("codex", Some("agent-2"));
    assert_eq!(codex[CODEX_KEY], "agent-2");
    assert_eq!(codex[KEY], codex[CODEX_KEY]);
    for runtime in ["claude", "pi", "opencode", "aider", ""] {
        let attrs = stamped(runtime, Some("agent-2"));
        assert_eq!(attrs[KEY], "agent-2", "{runtime}");
        assert!(!attrs.contains_key(CODEX_KEY), "{runtime}");
    }
}

#[test]
fn an_invalid_or_empty_account_omits_both_keys() {
    for runtime in ["claude", "codex", "opencode"] {
        for account in [
            None,
            Some(""),
            Some("a b"),
            Some("/home/u/.codex"),
            Some("x;rm"),
            Some(&"a".repeat(129)[..]),
        ] {
            let attrs = stamped(runtime, account);
            assert!(attrs.is_empty(), "{runtime} {account:?}");
        }
    }
}

#[test]
fn the_keys_are_in_the_export_allowlist() {
    for key in [KEY, CODEX_KEY, CACHE_AFFINITY_HIT_KEY] {
        assert!(crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS.contains(&key), "{key}");
    }
    // And both survive the span journal's content filter.
    use crate::telemetry::trace::{journal::Journal, SpanName};
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&dir.path().join("root.json"));
    let root = TraceContext::root(true);
    let mut a = TraceAttributes::new();
    stamp(&mut a, "codex", Some("agent-2"));
    let active = journal
        .start(root.child(), Some(&root), SpanName::RuntimeRun, chrono::Utc::now(), a)
        .unwrap();
    journal
        .finish(&active, chrono::Utc::now(), SpanStatus::Ok, TraceAttributes::new())
        .unwrap();
    let mut spans = Vec::new();
    journal
        .drain(|record| {
            spans.push(record);
            Ok(())
        })
        .unwrap();
    assert_eq!(spans[0].attributes[KEY], "agent-2");
    assert_eq!(spans[0].attributes[CODEX_KEY], "agent-2");
}

#[test]
fn usage_inherits_only_an_agreed_seat() {
    for runtime in ["claude", "codex"] {
        let a = stamped(runtime, Some("agent-2"));
        let b = stamped(runtime, Some("agent-3"));
        let none = TraceAttributes::new();

        let mut usage = TraceAttributes::new();
        stamp_agreed(&mut usage, [&a, &a]);
        assert_eq!(usage[KEY], "agent-2", "{runtime}");
        assert_eq!(usage.contains_key(CODEX_KEY), runtime == "codex", "{runtime}");

        for disagreeing in [vec![&a, &b], vec![&a, &none], vec![&none, &a]] {
            let mut usage = TraceAttributes::new();
            stamp_agreed(&mut usage, disagreeing);
            assert!(usage.is_empty(), "{runtime}");
        }
        let mut usage = TraceAttributes::new();
        stamp_agreed(&mut usage, std::iter::empty());
        stamp_agreed(&mut usage, [&none]);
        assert!(usage.is_empty(), "{runtime}");
        assert_eq!(agreed([&a, &a]).as_deref(), Some("agent-2"), "{runtime}");
        assert_eq!(agreed([&a, &b]), None, "{runtime}");
    }
}

/// A run recorded before #15418 carries only the Codex alias. Usage over such
/// runs keeps exactly what they agree on and never invents the neutral key.
#[test]
fn usage_reads_each_key_on_its_own_terms() {
    let mut legacy = TraceAttributes::new();
    legacy.insert(CODEX_KEY.into(), "agent-2".into());
    let mut usage = TraceAttributes::new();
    stamp_agreed(&mut usage, [&legacy, &legacy]);
    assert_eq!(usage[CODEX_KEY], "agent-2");
    assert!(!usage.contains_key(KEY), "an unrecorded seat is never fabricated");

    let current = stamped("codex", Some("agent-2"));
    let mut usage = TraceAttributes::new();
    stamp_agreed(&mut usage, [&legacy, &current]);
    assert_eq!(usage[CODEX_KEY], "agent-2");
    assert!(!usage.contains_key(KEY), "only one launch names it");
}

#[test]
fn usage_inherits_cache_affinity_hit_only_when_launches_agree() {
    let mut hit = stamped("claude", Some("agent-2"));
    stamp_cache_affinity_hit(&mut hit, Some(true));
    let mut miss = stamped("claude", Some("agent-2"));
    stamp_cache_affinity_hit(&mut miss, Some(false));
    let absent = stamped("claude", Some("agent-2"));

    let mut agreed_hit = TraceAttributes::new();
    stamp_agreed(&mut agreed_hit, [&hit, &hit]);
    assert_eq!(agreed_hit.get(CACHE_AFFINITY_HIT_KEY).map(String::as_str), Some("true"));

    let mut agreed_miss = TraceAttributes::new();
    stamp_agreed(&mut agreed_miss, [&miss, &miss]);
    assert_eq!(agreed_miss.get(CACHE_AFFINITY_HIT_KEY).map(String::as_str), Some("false"));

    for disagreeing in [
        vec![&hit, &miss],
        vec![&miss, &hit],
        vec![&hit, &absent],
        vec![&absent, &miss],
    ] {
        let mut usage = TraceAttributes::new();
        stamp_agreed(&mut usage, disagreeing);
        assert_eq!(usage.get(KEY).map(String::as_str), Some("agent-2"));
        assert!(
            !usage.contains_key(CACHE_AFFINITY_HIT_KEY),
            "disagreeing or partial launches must omit {CACHE_AFFINITY_HIT_KEY}: {usage:?}"
        );
    }
}

/// The process environment `record_drawn_seat` re-enters a launch through:
/// the same two variables `Span::command` hands a child.
fn launched(root: &Path, execution: &str) -> (Journal, TraceContext, TraceContext) {
    let store = TraceStore::new(root);
    let saved = store.load_or_create(root, execution).unwrap();
    let journal = Journal::for_context(&store.path(root, execution));
    (journal, saved.context.clone(), saved.context.child())
}

#[test]
#[serial_test::serial]
fn a_drawn_seat_reaches_the_open_run_span_of_the_launch() {
    use crate::telemetry::trace::SpanName;
    for (runtime, aliased) in [("claude", false), ("codex", true)] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (journal, sweep, run) = launched(root, "sweep-draw");
        let opened = journal
            .start(
                run.clone(),
                Some(&sweep),
                SpanName::RuntimeRun,
                chrono::Utc::now(),
                attributes(&[("loom.runtime", runtime)]),
            )
            .unwrap();
        let _env = crate::env_test_support::EnvGuard::set(
            crate::telemetry::trace::store::CONTEXT_FILE_ENV,
            store_path(root, "sweep-draw"),
        )
        .and_set(
            crate::telemetry::trace::store::TRACEPARENT_ENV,
            Some(std::ffi::OsStr::new(&run.traceparent())),
        );
        record_drawn_seat(root, runtime, "agent-2");

        let active = journal.active().unwrap();
        let span = active.iter().find(|s| s.record.context == run).unwrap();
        assert_eq!(span.record.attributes[KEY], "agent-2", "{runtime}");
        assert_eq!(span.record.attributes.contains_key(CODEX_KEY), aliased, "{runtime}");
        // The re-appended entry is the same open span, not a second one.
        assert_eq!(active.len(), 1);
        assert_eq!(span.owner_pid, opened.owner_pid);

        journal
            .finish(span, chrono::Utc::now(), SpanStatus::Ok, TraceAttributes::new())
            .unwrap();
        let completed = journal.completed().unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].attributes[KEY], "agent-2", "{runtime}");
        assert!(journal.active().unwrap().is_empty());
    }
}

/// A completed span is final, an invalid name is nothing to record, and a
/// process that inherited no launch context records nothing anywhere.
#[test]
#[serial_test::serial]
fn a_drawn_seat_never_rewrites_a_closed_span_or_escapes_without_a_launch() {
    use crate::telemetry::trace::SpanName;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (journal, sweep, run) = launched(root, "sweep-closed");
    let opened = journal
        .start(
            run.clone(),
            Some(&sweep),
            SpanName::RuntimeRun,
            chrono::Utc::now(),
            TraceAttributes::new(),
        )
        .unwrap();
    journal
        .finish(&opened, chrono::Utc::now(), SpanStatus::Ok, TraceAttributes::new())
        .unwrap();
    let _env = crate::env_test_support::EnvGuard::set(
        crate::telemetry::trace::store::CONTEXT_FILE_ENV,
        store_path(root, "sweep-closed"),
    )
    .and_set(
        crate::telemetry::trace::store::TRACEPARENT_ENV,
        Some(std::ffi::OsStr::new(&run.traceparent())),
    );
    record_drawn_seat(root, "claude", "agent-2");
    record_drawn_seat(root, "claude", "not a name");
    let completed = journal.completed().unwrap();
    assert_eq!(completed.len(), 1);
    assert!(!completed[0].attributes.contains_key(KEY));

    // No inherited launch context: the ambient environment decides nothing.
    let _no_context = crate::env_test_support::EnvGuard::clear(&[
        crate::telemetry::trace::store::CONTEXT_FILE_ENV,
        crate::telemetry::trace::store::TRACEPARENT_ENV,
    ]);
    let (journal, sweep, run) = launched(root, "sweep-ambient");
    journal
        .start(
            run.clone(),
            Some(&sweep),
            SpanName::RuntimeRun,
            chrono::Utc::now(),
            TraceAttributes::new(),
        )
        .unwrap();
    record_drawn_seat(root, "claude", "agent-2");
    assert!(!journal.active().unwrap()[0]
        .record
        .attributes
        .contains_key(KEY));
}

fn attributes(values: &[(&str, &str)]) -> TraceAttributes {
    values
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn store_path(root: &Path, execution: &str) -> std::path::PathBuf {
    TraceStore::new(root).path(root, execution)
}
