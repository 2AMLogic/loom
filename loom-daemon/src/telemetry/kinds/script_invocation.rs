//! `script.invocation` (#17622): one run of a shipped operator script that
//! has no in-repo caller.
//!
//! # Why this kind exists
//!
//! A few scripts under `defaults/scripts/` are kept as operator-manual
//! surfaces. Their names ship into consumer repos, so "nothing in this repo
//! calls it" cannot justify removing one, and every earlier keep/remove
//! decision (#4826, #5277, #6651) was made without knowing whether anyone runs
//! them. This record is that missing fact: the script ran, on this host, at
//! this time.
//!
//! # Facts only, and nothing about the run
//!
//! The record names the script from a closed set ([`RECORDED_SCRIPTS`]) and
//! carries the start time, a per-run id and the recording build. It carries
//! **no** argument, environment value, working directory, repository or user:
//! none of those is needed to count use, and each can hold something private.
//! The closed set is what keeps a caller from writing anything else into the
//! `script` field.
//!
//! # How it travels
//!
//! The script reaches `loom-daemon script-invocation record`, a one-shot
//! process with no handle on the export queue. It appends the record to a
//! host-local journal ([`crate::script_invocation`]) and makes no network
//! call. A running daemon with export enabled offers unexported journal lines
//! to the queue on its backfill pass; with export off (the default) the
//! journal is the only copy and nothing leaves the host.
//!
//! **OTLP only.** The scalars ride as `loom.script.*` attributes
//! ([`SCRIPT_INVOCATION_LOG_ATTRIBUTE_KEYS`], which the collector's log
//! `keep_keys` must list; contract-tested). The body is the record's JSON.
//! **Provenance is required.**

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::telemetry::provenance::Provenance;

/// The scripts whose runs are recorded, by shipped basename. A name outside
/// this set is refused at record time and dropped at export time.
///
/// Scoped by #17622 to the four no-caller operator scripts. The stubs that
/// run on every sweep are deliberately absent: their volume is orders of
/// magnitude higher and whether they can retire is a separate question
/// (`loom-tools` Phase 4, #12708).
pub const RECORDED_SCRIPTS: &[&str] = &[
    "check-shutdown.sh",
    "validate-roles.sh",
    "verify-token-precedence.sh",
    "check-onidle-status.sh",
];

/// Whether `script` is one of [`RECORDED_SCRIPTS`].
#[must_use]
pub fn is_recorded_script(script: &str) -> bool {
    RECORDED_SCRIPTS.contains(&script)
}

/// Every log attribute key this kind exports besides `loom.kind` and
/// `loom.record_id` (already kept). The collector's `transform/privacy` log
/// `keep_keys` must list each.
pub const SCRIPT_INVOCATION_LOG_ATTRIBUTE_KEYS: &[&str] =
    &["loom.script.name", "loom.script.invocation_id"];

/// The `script.invocation` record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptInvocationRecord {
    /// A random id for this run. Two runs of one script in the same instant
    /// stay two records, and a journal line offered twice is one invocation.
    pub invocation_id: String,
    /// The script's shipped basename, one of [`RECORDED_SCRIPTS`].
    pub script: String,
    /// When the script started: the record time.
    pub at: DateTime<Utc>,
    /// The build of the `loom-daemon` that recorded the run.
    pub loom: Provenance,
}

impl ScriptInvocationRecord {
    /// A record for a run of `script` starting at `at`, or `None` when
    /// `script` is not one of [`RECORDED_SCRIPTS`].
    #[must_use]
    pub fn new(script: &str, at: DateTime<Utc>) -> Option<Self> {
        is_recorded_script(script).then(|| Self {
            invocation_id: uuid::Uuid::new_v4().to_string(),
            script: script.to_string(),
            at,
            loom: Provenance::current(),
        })
    }

    /// Whether the record may be exported: a recorded script, a well-formed
    /// per-run id and valid provenance. A journal line is host-local input, so
    /// this is checked again when it is read back.
    #[must_use]
    pub fn is_exportable(&self) -> bool {
        is_recorded_script(&self.script)
            && uuid::Uuid::parse_str(&self.invocation_id).is_ok()
            && self.loom.is_valid()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_a_recorded_script_makes_a_record() {
        let at = Utc::now();
        for script in RECORDED_SCRIPTS {
            let r = ScriptInvocationRecord::new(script, at).unwrap();
            assert_eq!(r.script, *script);
            assert_eq!(r.at, at);
            assert!(r.is_exportable());
        }
        for other in [
            "",
            "worktree.sh",
            "./check-shutdown.sh",
            "/tmp/check-shutdown.sh",
            "check-shutdown.sh --secret",
            "CHECK-SHUTDOWN.SH",
        ] {
            assert!(ScriptInvocationRecord::new(other, at).is_none(), "{other:?} is refused");
        }
    }

    #[test]
    fn two_runs_in_one_instant_are_two_records() {
        let at = Utc::now();
        let a = ScriptInvocationRecord::new("check-shutdown.sh", at).unwrap();
        let b = ScriptInvocationRecord::new("check-shutdown.sh", at).unwrap();
        assert_ne!(a.invocation_id, b.invocation_id);
    }

    #[test]
    fn a_tampered_journal_line_is_not_exportable() {
        let good = ScriptInvocationRecord::new("validate-roles.sh", Utc::now()).unwrap();
        let mut renamed = good.clone();
        renamed.script = "/home/someone/private.sh".into();
        assert!(!renamed.is_exportable());
        let mut free_text = good.clone();
        free_text.invocation_id = "not an id; arbitrary text".into();
        assert!(!free_text.is_exportable());
        let mut unpinned = good;
        unpinned.loom.version = String::new();
        assert!(!unpinned.is_exportable());
    }

    /// The record's whole wire shape: a field added here is a field a reader
    /// of the journal and the sink both see, so it is pinned.
    #[test]
    fn the_wire_shape_is_exactly_four_fields() {
        let r = ScriptInvocationRecord::new("check-onidle-status.sh", Utc::now()).unwrap();
        let value = serde_json::to_value(&r).unwrap();
        let mut keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["at", "invocation_id", "loom", "script"]);
    }
}
