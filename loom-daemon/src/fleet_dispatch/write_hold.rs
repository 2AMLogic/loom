//! The captain's fleet-wide hold on content-creating writes (#17575, slice 2
//! of #17573).
//!
//! Every step's claim begins with a content-creating write: the lease
//! comment. When GitHub refuses that write under a secondary limit ("You
//! have exceeded a secondary rate limit and have been temporarily blocked
//! from content creation"), the writer identity as a whole is blocked, so
//! every host's claim would be refused the same way — and each attempt is
//! the repeated write GitHub's guidance says prolongs the block
//! (2026-12-21: 92 attempts in 30 minutes, nothing dispatched).
//!
//! The first host to see the refusal reports it (`/v1/refuse` with
//! `content_creation_blocked`, [`CAUSE`]); the captain then holds **every**
//! host's claim until `Retry-After` (or the configured default) passes,
//! lets **one** probe write through, and lifts the hold once that probe's
//! write lands. A probe refused the same way re-arms the hold; a probe that
//! never settles within [`PROBE_DEADLINE`] clears it (nothing was learned,
//! and a forge still blocked is reported again by the first claim).
//!
//! Pure, like [`super::filing_slot`]: one in-memory state on the server's
//! monotonic clock ([`Mono`]), and soft — a restart forgets it.
//!
//! Every transition comes back as an [`Event`] for the captain's span
//! (`loom.fleet_dispatch.call`, endpoint `write-hold`): the hold's start and
//! its cause (`content_creation_blocked`, with its length), its end
//! (`hold_ended`, when the probe is admitted), and the probe's outcome
//! (`probe_ok` / `probe_lost`, with how long the hold stood).

use std::time::Duration;

use super::table::{ExpiredAssignment, Mono};

/// The hold when the refusal named no `Retry-After`.
pub const DEFAULT_HOLD: Duration = Duration::from_secs(60);
/// The longest hold one report arms, whatever `Retry-After` said.
pub const MAX_HOLD: Duration = Duration::from_secs(15 * 60);
/// How long a claim refused behind an in-flight probe is told to wait.
pub const PROBE_WAIT_S: u64 = 5;
/// How long the captain waits for the probe's answer before giving up on it.
pub const PROBE_DEADLINE: Duration = Duration::from_secs(120);

/// `Event::reason` of a hold started, extended or re-armed: the refusal
/// token that caused it.
pub const CAUSE: &str = crate::writer_limit::CONTENT_BLOCK_OUTCOME;
/// `Event::reason` of a hold whose time passed, admitting the probe.
pub const HOLD_ENDED: &str = "hold_ended";
/// `Event::reason` of a probe whose write landed.
pub const PROBE_OK: &str = "probe_ok";
/// `Event::reason` of a probe that never settled.
pub const PROBE_LOST: &str = "probe_lost";

/// What a claim faces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// No hold stands.
    Open,
    /// The hold stands; `retry_after_s` is its remaining time.
    Held { retry_after_s: u64 },
    /// The hold's time passed and no probe is in flight: this claim is the
    /// one probe write, once the table grants it
    /// ([`WriteHold::probe_started`]).
    Probe,
    /// A probe is in flight: every other claim waits a short while.
    Wait { retry_after_s: u64 },
}

/// One transition of the hold, for the captain's span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// [`CAUSE`], [`HOLD_ENDED`], [`PROBE_OK`] or [`PROBE_LOST`].
    pub reason: &'static str,
    /// The host whose call made this transition.
    pub host: String,
    /// On [`CAUSE`], how long the hold now lasts; afterwards, how long it
    /// has stood.
    pub hold_ms: u64,
    /// On [`CAUSE`], the hold's remaining seconds.
    pub retry_after_s: Option<u64>,
    /// The probe's assignment, on a probe's events.
    pub assignment_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Held {
    since: Mono,
    until: Mono,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Probe {
    assignment_id: String,
    host: String,
    since: Mono,
}

/// The hold.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct WriteHold {
    default_hold: Duration,
    held: Option<Held>,
    probe: Option<Probe>,
}

impl WriteHold {
    /// A hold with no hold standing, arming `default_hold` when a report
    /// names no `Retry-After`.
    #[must_use]
    pub fn new(default_hold: Duration) -> Self {
        Self {
            default_hold: clamp(default_hold),
            held: None,
            probe: None,
        }
    }

    /// The gate a claim faces at `now`, and the event a probe that never
    /// settled made by lapsing ([`PROBE_DEADLINE`]).
    pub fn gate(&mut self, now: Mono) -> (Gate, Option<Event>) {
        let lapsed = self.expire_probe(now);
        let gate = match self.held {
            None => Gate::Open,
            Some(h) if h.until > now => Gate::Held {
                retry_after_s: now.secs_until(h.until, 1),
            },
            Some(_) if self.probe.is_none() => Gate::Probe,
            Some(_) => Gate::Wait {
                retry_after_s: PROBE_WAIT_S,
            },
        };
        (gate, lapsed)
    }

    /// The claim the gate offered as the probe was granted as
    /// `assignment_id`: every other claim now waits for its answer.
    pub fn probe_started(&mut self, now: Mono, host: &str, assignment_id: &str) -> Event {
        self.probe = Some(Probe {
            assignment_id: assignment_id.to_string(),
            host: host.to_string(),
            since: now,
        });
        Event {
            reason: HOLD_ENDED,
            host: host.to_string(),
            hold_ms: self.stood_ms(now),
            retry_after_s: None,
            assignment_id: Some(assignment_id.to_string()),
        }
    }

    /// A granted step refused. `blocked`: GitHub refused its write as
    /// content creation ([`CAUSE`]), which arms or extends the hold — from
    /// the probe too, whose refusal re-arms it. A probe that refused for any
    /// other reason still proves its write landed, so the hold clears.
    pub fn refused(
        &mut self,
        now: Mono,
        host: &str,
        assignment_id: &str,
        blocked: bool,
        retry_after_s: Option<u64>,
    ) -> Option<Event> {
        if blocked {
            // A newer report supersedes any probe in flight.
            self.probe = None;
            return Some(self.arm(now, host, retry_after_s));
        }
        // Only the probe's own answer touches the probe: another step's
        // ordinary refusal must not let a second probe through.
        self.released(now, host, assignment_id)
    }

    /// A granted step ended: its write landed. The probe's end lifts the
    /// hold; any other release changes nothing.
    pub fn released(&mut self, now: Mono, host: &str, assignment_id: &str) -> Option<Event> {
        if !self.is_probe(assignment_id) {
            return None;
        }
        self.probe = None;
        Some(self.clear(now, host, assignment_id, PROBE_OK))
    }

    /// An assignment row expired: its host never answered for it. The
    /// probe's expiry lifts the hold like a release would — its write may
    /// well have landed, and a forge still blocked is reported again.
    pub fn expired(&mut self, now: Mono, row: &ExpiredAssignment) -> Option<Event> {
        let host = row.host.as_deref().unwrap_or("-");
        self.released(now, host, &row.assignment_id)
    }

    fn is_probe(&self, assignment_id: &str) -> bool {
        self.probe
            .as_ref()
            .is_some_and(|p| p.assignment_id == assignment_id)
    }

    fn arm(&mut self, now: Mono, host: &str, retry_after_s: Option<u64>) -> Event {
        let hold = clamp(Duration::from_secs(retry_after_s.unwrap_or(self.default_hold.as_secs())));
        let until = now.plus(hold);
        // A hold still standing keeps its start and only moves its end.
        let since = self.held.filter(|h| h.until > now).map_or(now, |h| h.since);
        self.held = Some(Held { since, until });
        Event {
            reason: CAUSE,
            host: host.to_string(),
            hold_ms: millis(hold),
            retry_after_s: Some(now.secs_until(until, 1)),
            assignment_id: None,
        }
    }

    fn clear(&mut self, now: Mono, host: &str, assignment_id: &str, reason: &'static str) -> Event {
        let event = Event {
            reason,
            host: host.to_string(),
            hold_ms: self.stood_ms(now),
            retry_after_s: None,
            assignment_id: Some(assignment_id.to_string()),
        };
        self.held = None;
        event
    }

    fn expire_probe(&mut self, now: Mono) -> Option<Event> {
        let probe = self.probe.as_ref()?;
        if now.0.saturating_sub(probe.since.0) < PROBE_DEADLINE {
            return None;
        }
        let probe = self.probe.take()?;
        Some(self.clear(now, &probe.host, &probe.assignment_id, PROBE_LOST))
    }

    fn stood_ms(&self, now: Mono) -> u64 {
        self.held
            .map(|h| millis(now.0.saturating_sub(h.since.0)))
            .unwrap_or(0)
    }
}

fn clamp(hold: Duration) -> Duration {
    hold.clamp(Duration::from_secs(1), MAX_HOLD)
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> Mono {
        Mono(Duration::from_secs(secs))
    }

    fn blocked(hold: &mut WriteHold, now: u64, host: &str, id: &str, retry: Option<u64>) -> Event {
        hold.refused(at(now), host, id, true, retry).unwrap()
    }

    /// The incident, in miniature: one host's refusal holds the fleet for
    /// the default, one probe goes through, its write lifts the hold.
    #[test]
    fn one_hosts_refusal_holds_the_fleet_until_one_probe_lands() {
        let mut h = WriteHold::new(DEFAULT_HOLD);
        assert_eq!(h.gate(at(0)), (Gate::Open, None));
        let e = blocked(&mut h, 100, "worker-a", "a-1", None);
        assert_eq!((e.reason, e.host.as_str(), e.hold_ms), (CAUSE, "worker-a", 60_000));
        assert_eq!(e.retry_after_s, Some(60));
        assert_eq!(h.gate(at(100)).0, Gate::Held { retry_after_s: 60 });
        assert_eq!(h.gate(at(130)).0, Gate::Held { retry_after_s: 30 });
        // A second host's refusal behind the hold does not shorten it.
        let e = blocked(&mut h, 140, "worker-b", "b-1", None);
        assert_eq!(e.retry_after_s, Some(60), "a later report re-arms from now");
        assert_eq!(h.gate(at(150)).0, Gate::Held { retry_after_s: 50 });
        // The time passes: the next claim is the probe.
        assert_eq!(h.gate(at(200)).0, Gate::Probe);
        assert_eq!(h.gate(at(201)).0, Gate::Probe, "nothing marked it yet");
        let e = h.probe_started(at(202), "worker-b", "b-2");
        assert_eq!((e.reason, e.retry_after_s), (HOLD_ENDED, None));
        assert_eq!(e.assignment_id.as_deref(), Some("b-2"));
        assert_eq!(
            h.gate(at(203)).0,
            Gate::Wait {
                retry_after_s: PROBE_WAIT_S
            }
        );
        // Another host's refusal behind the probe still arms the hold.
        assert_eq!(h.released(at(204), "worker-a", "a-9"), None, "not the probe");
        let e = h.released(at(210), "worker-b", "b-2").unwrap();
        assert_eq!(e.reason, PROBE_OK);
        assert_eq!(e.hold_ms, 110_000, "how long the hold stood, probe included");
        assert_eq!(h.gate(at(211)), (Gate::Open, None));
    }

    #[test]
    fn a_refused_probe_rearms_and_a_lost_probe_clears() {
        let mut h = WriteHold::new(DEFAULT_HOLD);
        blocked(&mut h, 0, "worker-a", "a-1", Some(30));
        assert_eq!(h.gate(at(29)).0, Gate::Held { retry_after_s: 1 });
        assert_eq!(h.gate(at(30)).0, Gate::Probe);
        h.probe_started(at(31), "worker-b", "b-1");
        // The probe's write is refused the same way: a new hold from now,
        // from the refusal's own Retry-After.
        let e = h
            .refused(at(33), "worker-b", "b-1", true, Some(120))
            .unwrap();
        assert_eq!(e.reason, CAUSE);
        assert_eq!(e.hold_ms, 120_000);
        assert_eq!(h.gate(at(34)), (Gate::Held { retry_after_s: 119 }, None));
        // A probe whose host never answers lapses, and the hold with it.
        assert_eq!(h.gate(at(154)).0, Gate::Probe);
        h.probe_started(at(155), "worker-c", "c-1");
        let before = at(155).0 + PROBE_DEADLINE - Duration::from_secs(1);
        assert_eq!(
            h.gate(Mono(before)),
            (
                Gate::Wait {
                    retry_after_s: PROBE_WAIT_S
                },
                None
            )
        );
        let (gate, e) = h.gate(Mono(at(155).0 + PROBE_DEADLINE));
        assert_eq!(gate, Gate::Open);
        assert_eq!(e.map(|e| (e.reason, e.assignment_id)), Some((PROBE_LOST, Some("c-1".into()))));
        assert_eq!(h, WriteHold::new(DEFAULT_HOLD));
    }

    /// The probe's write landing is what lifts the hold, whatever else its
    /// step went on to do; a release or a refusal of any other step changes
    /// nothing, and an expiry of the probe's row counts as its answer.
    #[test]
    fn only_the_probes_answer_ends_the_hold() {
        let mut h = WriteHold::new(DEFAULT_HOLD);
        blocked(&mut h, 0, "worker-a", "a-1", None);
        assert_eq!(h.refused(at(5), "worker-a", "a-1", false, None), None);
        h.probe_started(at(60), "worker-b", "b-1");
        // Another step's ordinary refusal leaves the probe in flight.
        assert_eq!(h.refused(at(65), "worker-a", "a-9", false, None), None);
        assert!(matches!(h.gate(at(66)).0, Gate::Wait { .. }));
        assert_eq!(
            h.refused(at(70), "worker-b", "b-1", false, None)
                .unwrap()
                .reason,
            PROBE_OK
        );
        assert_eq!(h.gate(at(71)).0, Gate::Open);

        blocked(&mut h, 100, "worker-a", "a-2", None);
        h.probe_started(at(160), "worker-c", "c-1");
        assert_eq!(h.released(at(170), "worker-a", "a-9"), None);
        let e = h.released(at(175), "worker-c", "c-1").unwrap();
        assert_eq!((e.reason, e.host.as_str()), (PROBE_OK, "worker-c"));
        assert_eq!(h.gate(at(176)).0, Gate::Open);

        blocked(&mut h, 200, "worker-a", "a-3", None);
        h.probe_started(at(260), "worker-d", "d-1");
        let other = ExpiredAssignment {
            host: Some("worker-a".into()),
            repo: "acme/w".into(),
            item: 7,
            step: "builder".into(),
            assignment_id: "a-9".into(),
            merge_slot_holder: None,
        };
        assert_eq!(h.expired(at(265), &other), None, "not the probe");
        let probe = ExpiredAssignment {
            assignment_id: "d-1".into(),
            host: Some("worker-d".into()),
            ..other
        };
        assert_eq!(h.expired(at(270), &probe).unwrap().reason, PROBE_OK);
        assert_eq!(h.gate(at(271)).0, Gate::Open);
    }

    #[test]
    fn a_report_from_a_stale_probe_is_its_answer_however_late() {
        let mut h = WriteHold::new(DEFAULT_HOLD);
        blocked(&mut h, 0, "worker-a", "a-1", None);
        h.probe_started(at(60), "worker-b", "b-1");
        // Past the deadline, before any claim lapsed it.
        let e = h
            .refused(at(60 + 200), "worker-b", "b-1", true, None)
            .unwrap();
        assert_eq!(e.reason, CAUSE, "a late block is still a block");
        assert_eq!(h.gate(at(261)), (Gate::Held { retry_after_s: 59 }, None));
        h.probe_started(at(321), "worker-c", "c-1");
        let e = h.released(at(321 + 200), "worker-c", "c-1").unwrap();
        assert_eq!(e.reason, PROBE_OK, "a late landing still lifts it");
    }

    #[test]
    fn the_hold_is_clamped_and_the_default_applies() {
        let mut h = WriteHold::new(Duration::ZERO);
        assert_eq!(h.default_hold, Duration::from_secs(1));
        let e = blocked(&mut h, 0, "a", "x", Some(86_400));
        assert_eq!(e.hold_ms, 900_000, "capped at MAX_HOLD");
        let e = blocked(&mut h, 1, "a", "y", Some(0));
        assert_eq!(e.hold_ms, 1_000, "a zero Retry-After still holds a second");
        let mut h = WriteHold::new(Duration::from_secs(600));
        let e = h.refused(at(0), "a", "z", true, None).unwrap();
        assert_eq!(e.retry_after_s, Some(600), "no Retry-After: the configured default");
        assert_eq!(h.default_hold, Duration::from_secs(600));
    }
}
