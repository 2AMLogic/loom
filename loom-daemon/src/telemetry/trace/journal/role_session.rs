//! The runtime session identity a role attempt launched with, on its
//! `loom.role_attempt` and `loom.runtime.run` spans (#16652).
//!
//! Mirror of [`super::role_model`]: when a `loom.runtime.run` child carries
//! `loom.runtime.session_id` and `loom.runtime.session_store`, closing its
//! parent `loom.role_attempt` (via [`super::Journal::finish`] or
//! [`super::Journal::finish_abandoned`]) copies the agreed identity onto the
//! attempt under the same two keys. An attempt with no `loom.runtime.run`
//! child attaches the identity directly at close from its own launch evidence.
//!
//! Metadata only: `loom.runtime.session_id` is the runtime's own session key
//! (Claude UUID, Codex rollout session id, OpenCode `session.id`) and
//! `loom.runtime.session_store` is a closed, path-free store label
//! (`claude-projects`, `claude-seat:<name>`, `codex-profile:<name>`,
//! `codex-sessions`, `opencode-db:<ver>`, `opencode-seat:<name>`,
//! `opencode-db`, `opencode-db:ephemeral`). Neither carries filesystem paths
//! or transcript content, and an attempt that never reached a session leaves
//! both attributes unset rather than empty-string.

use std::collections::{BTreeMap, BTreeSet};

use super::Entry;
use crate::telemetry::trace::{SpanId, SpanName, SpanRecord, TraceAttributes};

/// `loom.runtime.session_id`: the runtime's own session identifier.
pub const SESSION_ID: &str = "loom.runtime.session_id";
/// `loom.runtime.session_store`: path-free identifier of the store holding the
/// session's transcript/rollout/DB slice.
pub const SESSION_STORE: &str = "loom.runtime.session_store";
/// Exported span attributes owned by this module (admitted by the daemon
/// allowlist and the gateway collector's span `keep_keys`).
pub const KEYS: [&str; 2] = [SESSION_ID, SESSION_STORE];

/// Confirmed runtime session identity for one launch.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RuntimeSession {
    pub session_id: String,
    pub session_store: String,
}

impl RuntimeSession {
    /// Construct a validated identity. Returns `None` when either value is
    /// empty, oversize, contains whitespace/control characters, or looks like a
    /// path.
    #[must_use]
    pub fn new(session_id: impl Into<String>, session_store: impl Into<String>) -> Option<Self> {
        let session_id = session_id.into();
        let session_store = session_store.into();
        let session_id = session_id.trim();
        let session_store = session_store.trim();
        (valid_token(session_id) && valid_token(session_store)).then(|| Self {
            session_id: session_id.to_owned(),
            session_store: session_store.to_owned(),
        })
    }

    /// Stamp both attributes onto `attributes`.
    pub fn stamp(&self, attributes: &mut TraceAttributes) {
        if valid_token(&self.session_id) && valid_token(&self.session_store) {
            attributes.insert(SESSION_ID.to_owned(), self.session_id.clone());
            attributes.insert(SESSION_STORE.to_owned(), self.session_store.clone());
        }
    }
}

/// Conservative metadata token guard: non-empty, <= 128 bytes, no whitespace,
/// no control characters, and no path separators.
#[must_use]
pub fn valid_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '/' || c == '\\')
}

/// The one `(session_id, session_store)` pair `runs` agree on. `None` when
/// none named a session, or when runs disagree (two launches with different
/// sessions under one attempt); a `Started` entry that has not yet stamped a
/// session does not contradict its `Completed` entry that does.
#[must_use]
pub fn agreed_session<'a>(
    runs: impl IntoIterator<Item = &'a SpanRecord>,
) -> Option<RuntimeSession> {
    let sessions: BTreeSet<RuntimeSession> = runs
        .into_iter()
        .filter_map(|run| {
            let id = run.attributes.get(SESSION_ID)?;
            let store = run.attributes.get(SESSION_STORE)?;
            RuntimeSession::new(id, store)
        })
        .collect();
    match (sessions.iter().next(), sessions.len()) {
        (Some(session), 1) => Some(session.clone()),
        _ => None,
    }
}

/// Per span that has `loom.runtime.run` spans directly under it, their
/// [`agreed_session`], keyed by that parent's span id. Mirrors
/// [`super::role_model::by_parent`].
pub(super) fn by_parent(entries: &[Entry]) -> BTreeMap<String, RuntimeSession> {
    let mut runs: BTreeMap<&str, Vec<&SpanRecord>> = BTreeMap::new();
    for record in entries.iter().filter_map(|entry| match entry {
        Entry::Started(active) => Some(&active.record),
        Entry::Completed(record) => Some(record),
        Entry::Owner { .. } | Entry::Supervisor { .. } => None,
    }) {
        if record.name == SpanName::RuntimeRun {
            if let Some(parent) = record.parent_span_id.as_ref().map(SpanId::as_str) {
                runs.entry(parent).or_default().push(record);
            }
        }
    }
    runs.into_iter()
        .filter_map(|(parent, runs)| Some((parent.to_owned(), agreed_session(runs)?)))
        .collect()
}

/// Every parent span id that has at least one `loom.runtime.run` child in
/// `entries` (active or completed). Used at attempt close so an attempt with
/// run children takes its session exclusively from them via [`by_parent`],
/// while an attempt with no run child can attach its launch evidence directly.
pub(super) fn parents_with_runs(entries: &[Entry]) -> BTreeSet<String> {
    entries
        .iter()
        .filter_map(|entry| match entry {
            Entry::Started(active) => Some(&active.record),
            Entry::Completed(record) => Some(record),
            Entry::Owner { .. } | Entry::Supervisor { .. } => None,
        })
        .filter(|record| record.name == SpanName::RuntimeRun)
        .filter_map(|record| {
            record
                .parent_span_id
                .as_ref()
                .map(|id| id.as_str().to_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::trace::{journal::Journal, SpanStatus, TraceContext};
    use chrono::Utc;

    fn open_span(
        journal: &Journal,
        parent: Option<&TraceContext>,
        name: SpanName,
        attrs: TraceAttributes,
    ) -> super::super::ActiveSpan {
        let context = parent.map_or_else(
            || TraceContext::derived("test", &["role-session-test", "root"]),
            TraceContext::child,
        );
        journal
            .start(context, parent, name, Utc::now(), attrs)
            .unwrap()
    }

    #[test]
    fn runtime_session_rejects_empty_and_path_values() {
        assert!(RuntimeSession::new("", "claude-projects").is_none());
        assert!(RuntimeSession::new("   ", "claude-projects").is_none());
        assert!(RuntimeSession::new("abc123", "").is_none());
        assert!(RuntimeSession::new("abc123", "/home/ubuntu/.claude/projects").is_none());
        assert!(RuntimeSession::new("../escape", "claude-projects").is_none());
        assert!(RuntimeSession::new("id\nnewline", "claude-projects").is_none());
        let ok = RuntimeSession::new("ses_abc123", "opencode-db:1.18.31").unwrap();
        assert_eq!(ok.session_id, "ses_abc123");
        assert_eq!(ok.session_store, "opencode-db:1.18.31");
    }

    #[test]
    fn attempt_copies_agreed_session_from_direct_runtime_run_child() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::for_context(&dir.path().join("ctx.json"));
        let attempt = open_span(&journal, None, SpanName::RoleAttempt, TraceAttributes::new());
        let run = open_span(
            &journal,
            Some(&attempt.record.context),
            SpanName::RuntimeRun,
            TraceAttributes::new(),
        );
        let mut run_close = TraceAttributes::new();
        RuntimeSession::new("ses_123", "opencode-db:1.18.31")
            .unwrap()
            .stamp(&mut run_close);
        journal
            .finish(&run, Utc::now(), SpanStatus::Ok, run_close)
            .unwrap();
        journal
            .finish(&attempt, Utc::now(), SpanStatus::Ok, TraceAttributes::new())
            .unwrap();

        let completed = journal.completed().unwrap();
        let attempt_rec = completed
            .iter()
            .find(|s| s.name == SpanName::RoleAttempt)
            .unwrap();
        assert_eq!(attempt_rec.attributes.get(SESSION_ID).map(String::as_str), Some("ses_123"));
        assert_eq!(
            attempt_rec
                .attributes
                .get(SESSION_STORE)
                .map(String::as_str),
            Some("opencode-db:1.18.31")
        );
    }

    #[test]
    fn disagreeing_runtime_run_children_leave_attempt_session_unset() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::for_context(&dir.path().join("ctx.json"));
        let attempt = open_span(&journal, None, SpanName::RoleAttempt, TraceAttributes::new());
        for id in ["ses_first", "ses_second"] {
            let run = open_span(
                &journal,
                Some(&attempt.record.context),
                SpanName::RuntimeRun,
                TraceAttributes::new(),
            );
            let mut close = TraceAttributes::new();
            RuntimeSession::new(id, "opencode-db:1.18.31")
                .unwrap()
                .stamp(&mut close);
            journal
                .finish(&run, Utc::now(), SpanStatus::Ok, close)
                .unwrap();
        }
        journal
            .finish(&attempt, Utc::now(), SpanStatus::Ok, TraceAttributes::new())
            .unwrap();

        let completed = journal.completed().unwrap();
        let attempt_rec = completed
            .iter()
            .find(|s| s.name == SpanName::RoleAttempt)
            .unwrap();
        assert!(!attempt_rec.attributes.contains_key(SESSION_ID));
        assert!(!attempt_rec.attributes.contains_key(SESSION_STORE));
    }

    #[test]
    fn run_without_session_leaves_attempt_unset_and_never_empty() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::for_context(&dir.path().join("ctx.json"));
        let attempt = open_span(&journal, None, SpanName::RoleAttempt, TraceAttributes::new());
        let run = open_span(
            &journal,
            Some(&attempt.record.context),
            SpanName::RuntimeRun,
            TraceAttributes::new(),
        );
        journal
            .finish(&run, Utc::now(), SpanStatus::Error, TraceAttributes::new())
            .unwrap();
        journal
            .finish(&attempt, Utc::now(), SpanStatus::Error, TraceAttributes::new())
            .unwrap();

        let completed = journal.completed().unwrap();
        for span in &completed {
            assert!(!span.attributes.contains_key(SESSION_ID));
            assert!(!span.attributes.contains_key(SESSION_STORE));
        }
    }

    #[test]
    fn finish_abandoned_copies_session_from_direct_runtime_run_child() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::for_context(&dir.path().join("ctx.json"));
        let attempt = open_span(&journal, None, SpanName::RoleAttempt, TraceAttributes::new());
        let mut run_attrs = TraceAttributes::new();
        RuntimeSession::new("019b1234-5678-7000-8000-000000000001", "codex-profile:agent-5")
            .unwrap()
            .stamp(&mut run_attrs);
        let _run =
            open_span(&journal, Some(&attempt.record.context), SpanName::RuntimeRun, run_attrs);
        journal
            .finish_abandoned(|_| true, TraceAttributes::new())
            .unwrap();

        let completed = journal.completed().unwrap();
        let attempt_rec = completed
            .iter()
            .find(|s| s.name == SpanName::RoleAttempt)
            .unwrap();
        assert_eq!(
            attempt_rec.attributes.get(SESSION_ID).map(String::as_str),
            Some("019b1234-5678-7000-8000-000000000001")
        );
        assert_eq!(
            attempt_rec
                .attributes
                .get(SESSION_STORE)
                .map(String::as_str),
            Some("codex-profile:agent-5")
        );
    }
}
