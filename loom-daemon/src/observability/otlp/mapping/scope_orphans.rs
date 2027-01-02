//! One JSON body per measured census. Only the common `loom.kind` and
//! `loom.record_id` attributes are needed by the Collector.

use crate::agent_scopes::MAX_AGENT_SCOPES;
use crate::telemetry::kinds::scope_orphans::ScopeOrphansRecord;
use serde_json::json;

/// Project just the safe census fields, including on replay. Never turn a
/// malformed or oversized snapshot into apparent evidence of an empty host.
pub(super) fn body(r: &ScopeOrphansRecord) -> Option<String> {
    if r.listed > MAX_AGENT_SCOPES || r.listed > r.total as usize || r.orphans.len() > r.listed {
        return None;
    }
    let mut orphans = Vec::with_capacity(r.orphans.len());
    for s in &r.orphans {
        if s.agent_alive
            || s.scope.len() > 255
            || !s.scope.starts_with(crate::ram_peaks::AGENT_SCOPE_PREFIX)
            || !s.scope.ends_with(".scope")
            || !s
                .scope
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b":_-.@\\".contains(&b))
        {
            return None;
        }
        // A comm can be set by the process. Keep short names only, never a
        // path or an argument list masquerading as a process name.
        let comm = s.oldest_comm.as_deref().filter(|name| {
            !name.is_empty()
                && name.len() <= 15
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.:+-@".contains(&b))
        });
        let mut row = json!({
            "scope": s.scope,
            "age_sec": s.age_sec,
            "oldest_pid": s.oldest_pid,
            "oldest_comm": comm,
            "oldest_age_sec": s.oldest_age_sec,
            "cpu_usec": s.cpu_usec,
            "transcript_age_sec": s.transcript_age_sec,
        });
        row.as_object_mut()?.retain(|_, v| !v.is_null());
        orphans.push(row);
    }
    Some(
        json!({
            "captured_at": r.captured_at,
            "total": r.total,
            "listed": r.listed,
            "truncated": r.listed < r.total as usize,
            "orphans": orphans,
        })
        .to_string(),
    )
}
