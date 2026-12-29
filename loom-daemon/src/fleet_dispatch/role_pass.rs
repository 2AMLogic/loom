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
//! - **The first grant holds** until its report or expiry, also against its
//!   own host: two checkouts of one repo there are two live requesters.
//! - **The later grant's result stands.** A pass that ends after a later one
//!   succeeded does not replace it.
//! - **Repo names** compare without case, as in [`super::queue`].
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
    /// The grant's order; `0` when the ledger no longer had it.
    seq: u64,
}

#[derive(Debug, Clone)]
struct Running {
    fingerprint: String,
    host: String,
    expires: Mono,
    seq: u64,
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
    /// Grants made so far.
    granted: u64,
}

fn key(repo: &str, role: &str) -> (String, String) {
    (repo.to_ascii_lowercase(), role.to_string())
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
        let entry = self.entries.entry(key(repo, role)).or_default();
        entry.running.retain(|r| r.expires > now);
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
        self.granted += 1;
        entry.running.push(Running {
            seq: self.granted,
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
        let entry = match self.entries.entry(key(repo, role)) {
            hash_map::Entry::Occupied(entry) => entry.into_mut(),
            hash_map::Entry::Vacant(entry) if ok => entry.insert(Entry::default()),
            hash_map::Entry::Vacant(_) => return false,
        };
        let ended = entry
            .running
            .iter()
            .position(|r| r.host == host && r.fingerprint == fingerprint)
            .map(|i| entry.running.remove(i).seq);
        let seq = ended.unwrap_or(0);
        let superseded = entry
            .completed
            .as_ref()
            .is_some_and(|done| done.seq > seq && now < done.at.plus(RERUN_AFTER));
        if ok && !superseded {
            entry.completed = Some(Completed {
                fingerprint: fingerprint.to_string(),
                host: host.to_string(),
                at: now,
                seq,
            });
        }
        ended.is_some()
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
    fn a_second_request_from_one_host_does_not_discard_its_live_grant() {
        let mut l = PassLedger::new();
        begin(&mut l, 0, "a", "q1");
        assert!(matches!(begin(&mut l, 1, "a", "q1"), BeginDecision::InFlight { .. }));
        assert!(matches!(begin(&mut l, 2, "b", "q1"), BeginDecision::InFlight { .. }));
        assert!(end(&mut l, 3, "a", "q1", true), "the first grant is still known");
    }

    #[test]
    fn an_older_pass_finishing_late_keeps_the_newer_success() {
        let mut l = PassLedger::new();
        begin(&mut l, 0, "a", "q1");
        begin(&mut l, 1, "b", "q2");
        end(&mut l, 2, "b", "q2", true);
        assert!(end(&mut l, 3, "a", "q1", true));
        assert!(matches!(begin(&mut l, 4, "c", "q2"), BeginDecision::Unchanged { .. }));
        // Also when the ledger no longer had the older pass.
        assert!(!end(&mut l, 5, "a", "q0", true));
        assert!(matches!(begin(&mut l, 6, "c", "q2"), BeginDecision::Unchanged { .. }));
        // A success that is no longer current gives way to any later report.
        let stale = 2 + RERUN_AFTER.as_secs();
        assert!(!end(&mut l, stale, "a", "q0", true));
        assert!(matches!(begin(&mut l, stale, "c", "q0"), BeginDecision::Unchanged { .. }));
    }

    #[test]
    fn repo_names_compare_without_case() {
        let mut l = PassLedger::new();
        l.begin(at(0), "a", "Owner/Repo", "champion", "q1");
        assert!(l.end(at(1), "a", "owner/repo", "champion", "q1", true));
        assert!(matches!(
            l.begin(at(2), "b", "OWNER/REPO", "champion", "q1"),
            BeginDecision::Unchanged { .. }
        ));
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
