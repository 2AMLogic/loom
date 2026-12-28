//! The captain's ledger of fleet-wide role passes (#18026).
//!
//! Champion's and Guide's interval passes are not about one item, so the
//! assignment table cannot keep two hosts from making the same one. This
//! ledger keeps, per `(repo, role)`, the queue fingerprint of the last
//! successful pass on any host and the passes in flight now. A host asks
//! before it starts a pass ([`PassLedger::begin`]) and reports how it ended
//! ([`PassLedger::end`]). Pure, on the server's injected monotonic clock
//! ([`Mono`]), like [`super::filing_slot`].
//!
//! - **Unchanged.** A successful pass saw the same fingerprint less than
//!   [`RERUN_AFTER`] ago. After that the queue gets a pass again, for the
//!   work its rows do not show (rollout checks, batch-wide repairs).
//! - **In flight.** Another host is making a pass for the same fingerprint.
//!   A host that never reports loses its entry at [`IN_FLIGHT_TTL`].
//! - **A changed queue** matches neither, so it is granted at once.
//! - **Only a successful pass counts.** A failed one only leaves the flight.
//! - **One per host.** A host runs one pass of a role per repo at a time, so
//!   its own earlier entry is dead (a restart) and never refuses it.
//! - **Soft state.** Nothing is persisted. A captain restart costs one more
//!   pass per queue.

use std::collections::{hash_map, HashMap};
use std::time::Duration;

use super::table::Mono;

/// How long a successful pass stands for an unchanged queue.
pub const RERUN_AFTER: Duration = Duration::from_secs(6 * 60 * 60);
/// How long an unreported pass keeps others out: the role timeout (30
/// minutes) plus headroom for the launch and the report.
pub const IN_FLIGHT_TTL: Duration = Duration::from_secs(35 * 60);
/// The longest `repo`, `role` or `fingerprint` the server accepts.
pub const MAX_FIELD_LEN: usize = 200;

/// The answer to a pass request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BeginDecision {
    /// Make the pass, and report it with [`PassLedger::end`].
    Run,
    /// `passed_by` already made a successful pass of this queue.
    Unchanged {
        passed_by: String,
        retry_after_s: u64,
    },
    /// `held_by` is making a pass of this queue now.
    InFlight { held_by: String, retry_after_s: u64 },
}

#[derive(Debug, Clone)]
struct Completed {
    fingerprint: String,
    host: String,
    at: Mono,
}

#[derive(Debug, Clone)]
struct Running {
    fingerprint: String,
    host: String,
    expires: Mono,
}

#[derive(Debug, Clone, Default)]
struct Entry {
    completed: Option<Completed>,
    running: Vec<Running>,
}

/// The ledger.
#[derive(Debug, Clone, Default)]
pub struct PassLedger {
    entries: HashMap<(String, String), Entry>,
}

impl PassLedger {
    /// An empty ledger.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `host` asks to make `role`'s pass of `repo`'s queue `fingerprint`.
    pub fn begin(
        &mut self,
        now: Mono,
        host: &str,
        repo: &str,
        role: &str,
        fingerprint: &str,
    ) -> BeginDecision {
        let entry = self
            .entries
            .entry((repo.to_string(), role.to_string()))
            .or_default();
        entry.running.retain(|r| r.expires > now && r.host != host);
        if let Some(done) = &entry.completed {
            let until = done.at.plus(RERUN_AFTER);
            if done.fingerprint == fingerprint && now < until {
                return BeginDecision::Unchanged {
                    passed_by: done.host.clone(),
                    retry_after_s: now.secs_until(until, 1),
                };
            }
        }
        if let Some(other) = entry.running.iter().find(|r| r.fingerprint == fingerprint) {
            return BeginDecision::InFlight {
                held_by: other.host.clone(),
                retry_after_s: now.secs_until(other.expires, 1),
            };
        }
        entry.running.push(Running {
            fingerprint: fingerprint.to_string(),
            host: host.to_string(),
            expires: now.plus(IN_FLIGHT_TTL),
        });
        BeginDecision::Run
    }

    /// `host`'s pass ended. A successful one (`ok`) stands for its queue,
    /// also when its entry is gone (expired, or the captain restarted).
    /// Returns whether the ledger still had the pass in flight.
    pub fn end(
        &mut self,
        now: Mono,
        host: &str,
        repo: &str,
        role: &str,
        fingerprint: &str,
        ok: bool,
    ) -> bool {
        let entry = match self.entries.entry((repo.to_string(), role.to_string())) {
            hash_map::Entry::Occupied(entry) => entry.into_mut(),
            hash_map::Entry::Vacant(entry) if ok => entry.insert(Entry::default()),
            hash_map::Entry::Vacant(_) => return false,
        };
        let before = entry.running.len();
        entry
            .running
            .retain(|r| !(r.host == host && r.fingerprint == fingerprint));
        let known = entry.running.len() < before;
        if ok {
            entry.completed = Some(Completed {
                fingerprint: fingerprint.to_string(),
                host: host.to_string(),
                at: now,
            });
        }
        known
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> Mono {
        Mono(Duration::from_secs(secs))
    }

    fn begin(l: &mut PassLedger, now: u64, host: &str, fp: &str) -> BeginDecision {
        l.begin(at(now), host, "o/r", "champion", fp)
    }

    fn end(l: &mut PassLedger, now: u64, host: &str, fp: &str, ok: bool) -> bool {
        l.end(at(now), host, "o/r", "champion", fp, ok)
    }

    #[test]
    fn an_unchanged_queue_gets_one_pass_until_the_long_interval() {
        let mut l = PassLedger::new();
        assert_eq!(begin(&mut l, 0, "a", "q1"), BeginDecision::Run);
        assert!(end(&mut l, 100, "a", "q1", true));
        let again = BeginDecision::Unchanged {
            passed_by: "a".into(),
            retry_after_s: 1,
        };
        let due = 100 + RERUN_AFTER.as_secs();
        assert_eq!(begin(&mut l, due - 1, "b", "q1"), again);
        assert!(matches!(begin(&mut l, due - 1, "a", "q1"), BeginDecision::Unchanged { .. }));
        assert_eq!(begin(&mut l, due, "b", "q1"), BeginDecision::Run);
    }

    #[test]
    fn a_changed_queue_is_granted_at_once() {
        let mut l = PassLedger::new();
        begin(&mut l, 0, "a", "q1");
        // While q1 is in flight, and after it completed.
        assert_eq!(begin(&mut l, 1, "b", "q2"), BeginDecision::Run);
        end(&mut l, 2, "a", "q1", true);
        assert_eq!(begin(&mut l, 3, "c", "q3"), BeginDecision::Run);
    }

    #[test]
    fn a_pass_in_flight_refuses_others_until_it_expires() {
        let mut l = PassLedger::new();
        begin(&mut l, 0, "a", "q1");
        assert!(matches!(
            begin(&mut l, 1, "b", "q1"),
            BeginDecision::InFlight { held_by, .. } if held_by == "a"
        ));
        assert_eq!(begin(&mut l, IN_FLIGHT_TTL.as_secs(), "b", "q1"), BeginDecision::Run);
    }

    #[test]
    fn a_failed_pass_does_not_stand_for_the_queue() {
        let mut l = PassLedger::new();
        begin(&mut l, 0, "a", "q1");
        assert!(end(&mut l, 1, "a", "q1", false));
        assert_eq!(begin(&mut l, 2, "b", "q1"), BeginDecision::Run);
    }

    #[test]
    fn a_failed_report_for_an_unknown_queue_creates_no_entry() {
        let mut l = PassLedger::new();
        assert!(!end(&mut l, 0, "a", "q1", false));
        assert!(l.entries.is_empty());
    }

    #[test]
    fn a_hosts_own_dead_pass_never_refuses_it() {
        let mut l = PassLedger::new();
        begin(&mut l, 0, "a", "q1");
        assert_eq!(begin(&mut l, 1, "a", "q1"), BeginDecision::Run);
    }

    #[test]
    fn repos_and_roles_are_apart_and_a_late_success_still_counts() {
        let mut l = PassLedger::new();
        assert!(!end(&mut l, 0, "a", "q1", true), "no entry: a restarted captain");
        assert!(matches!(begin(&mut l, 1, "b", "q1"), BeginDecision::Unchanged { .. }));
        assert_eq!(l.begin(at(1), "b", "o/r", "guide", "q1"), BeginDecision::Run);
        assert_eq!(l.begin(at(1), "b", "o/s", "champion", "q1"), BeginDecision::Run);
    }
}
