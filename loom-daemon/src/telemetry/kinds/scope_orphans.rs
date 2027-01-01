//! A bounded companion to the `host.health` gauges (#18128). The two records
//! share a host and emission instant, but are acknowledged independently.

use crate::agent_scopes::MAX_AGENT_SCOPES;
use crate::telemetry::{AgentScopeSummary, HostHealthRecord, TelemetryEnvelope, TelemetryRecord};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeOrphansRecord {
    pub captured_at: DateTime<Utc>,
    /// Count before the census cap.
    pub total: u32,
    /// Count after the cap, including live agents.
    pub listed: usize,
    pub orphans: Vec<AgentScopeSummary>,
}

impl HostHealthRecord {
    fn listed_agent_scopes(&self) -> &[AgentScopeSummary] {
        &self.agent_scopes[..self.agent_scopes.len().min(MAX_AGENT_SCOPES)]
    }

    /// The snapshot and both orphan gauges must agree even on replay.
    pub(crate) fn orphan_scopes(&self) -> impl Iterator<Item = &AgentScopeSummary> {
        self.listed_agent_scopes().iter().filter(|s| !s.agent_alive)
    }
}

/// Split before queue admission so a log retry cannot replay accepted
/// metrics. Fixture replay uses the same projection as the live collector.
pub(crate) fn scope_snapshot(envelope: &TelemetryEnvelope) -> Option<TelemetryEnvelope> {
    let TelemetryRecord::HostHealth(r) = &envelope.record else {
        return None;
    };
    let record = ScopeOrphansRecord {
        captured_at: r.captured_at,
        total: r.agent_scopes_total?,
        listed: r.listed_agent_scopes().len(),
        orphans: r.orphan_scopes().cloned().collect(),
    };
    let mut snapshot =
        TelemetryEnvelope::new(&envelope.host_id, TelemetryRecord::ScopeOrphans(record));
    snapshot.emitted_at = envelope.emitted_at;
    Some(snapshot)
}
