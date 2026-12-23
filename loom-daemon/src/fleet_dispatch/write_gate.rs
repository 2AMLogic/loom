//! The one gate every content-creating permit passes (#17578, slice 3 of
//! #17573): the fleet-wide hold (#17575), then the writer identity's budget
//! ([`super::write_budget`]).
//!
//! A permit is taken before the write is made, so the gate answers a
//! question, [`WriteGate::permit`], and spends nothing: a claim asks it
//! before the table grants, and a `write-permit` call before it answers, and
//! only a write that is really going ahead calls [`WriteGate::take`]. On one
//! clock reading under one lock the two agree.
//!
//! The hold comes first, since it is GitHub's own answer: while it stands
//! nothing is granted, whatever the budget holds; once its time passed, the
//! next write is the one probe ([`Permit::Probe`]), budget permitting. The
//! budget comes second, and only an open hold reaches it. With pacing off
//! ([`Pacing::Off`], #17602) the budget never refuses — the hold alone gates,
//! a probe needs no permit, and nothing is ever [`Permit::Queued`] — and a
//! reload of the pacing, off or finite, leaves the hold as it stands.
//!
//! Pure like its two halves: the captain keeps one behind one mutex.

use std::time::Duration;

use super::table::Mono;
use super::write_budget::{Class, Decision, Pacing, WriteBudget};
use super::write_hold::{self, WriteHold};

/// What a content-creating write faces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permit {
    /// The hold is open and the identity has a permit: the write may go.
    Open,
    /// The hold's time passed: this write is the one probe, and the identity
    /// has a permit for it. [`WriteGate::probe_started`] once it goes ahead.
    Probe,
    /// The hold stands, or a probe is in flight. `retry_after_s` is when to
    /// ask again.
    Held { retry_after_s: u64 },
    /// The hold is open but the identity's budget has no permit.
    /// `retry_after_s` is when one will be.
    Queued { retry_after_s: u64 },
}

/// The gate: the hold and the budget, answered in that order.
#[derive(Debug, PartialEq, Eq)]
pub struct WriteGate {
    hold: WriteHold,
    budget: WriteBudget,
}

impl WriteGate {
    /// A gate with no hold standing, arming `default_hold` when a report
    /// names no `Retry-After`, under `pacing` (a rate, or
    /// [`Pacing::Off`]).
    #[must_use]
    pub fn new(default_hold: Duration, pacing: impl Into<Pacing>) -> Self {
        Self {
            hold: WriteHold::new(default_hold),
            budget: WriteBudget::new(pacing),
        }
    }

    /// The configured pacing (#17602).
    #[must_use]
    pub const fn pacing(&self) -> Pacing {
        self.budget.pacing()
    }

    /// The fleet store's pacing, from now ([`WriteBudget::set_pacing`]). The
    /// hold is not the pacing's and does not move.
    pub fn set_pacing(&mut self, now: Mono, pacing: impl Into<Pacing>) {
        self.budget.set_pacing(now, pacing);
    }

    /// A hold with no hold standing, arming `default_hold` when a report
    /// names no `Retry-After` ([`WriteHold::new`]).
    pub fn set_default_hold(&mut self, default_hold: Duration) {
        self.hold = WriteHold::new(default_hold);
    }

    /// What a `class` write by `writer` faces at `now`, and the event a
    /// probe that never settled made by lapsing. Nothing is spent.
    pub fn permit(
        &mut self,
        now: Mono,
        writer: &str,
        class: Class,
    ) -> (Permit, Option<write_hold::Event>) {
        let (gate, lapsed) = self.hold.gate(now);
        let permit = match gate {
            write_hold::Gate::Open => match self.budget.check(now, writer, class) {
                Decision::Granted => Permit::Open,
                Decision::Queued { retry_after_s } => Permit::Queued { retry_after_s },
            },
            write_hold::Gate::Probe => match self.budget.check(now, writer, class) {
                Decision::Granted => Permit::Probe,
                Decision::Queued { retry_after_s } => Permit::Queued { retry_after_s },
            },
            write_hold::Gate::Held { retry_after_s } | write_hold::Gate::Wait { retry_after_s } => {
                Permit::Held { retry_after_s }
            }
        };
        (permit, lapsed)
    }

    /// Spend the permit [`Self::permit`] found for `writer`'s `class` write
    /// at `now`. `Granted` whenever it is called on the reading `permit` was
    /// asked on, and always when pacing is off; a call on a later reading may
    /// find the identity out.
    pub fn take(&mut self, now: Mono, writer: &str, class: Class) -> Decision {
        self.budget.take(now, writer, class)
    }

    /// The permits `writer` has in hand at `now` ([`WriteBudget::level`]);
    /// `None` when pacing is off.
    #[must_use]
    pub fn level(&mut self, now: Mono, writer: &str) -> Option<u64> {
        self.budget.level(now, writer)
    }

    /// The write the gate offered as the probe was granted as
    /// `assignment_id` (a claim's, or a permit's id): every other write now
    /// waits for its answer.
    pub fn probe_started(
        &mut self,
        now: Mono,
        host: &str,
        assignment_id: &str,
    ) -> write_hold::Event {
        self.hold.probe_started(now, host, assignment_id)
    }

    /// A granted write refused ([`WriteHold::refused`]).
    pub fn refused(
        &mut self,
        now: Mono,
        host: &str,
        assignment_id: &str,
        blocked: bool,
        retry_after_s: Option<u64>,
    ) -> Option<write_hold::Event> {
        self.hold
            .refused(now, host, assignment_id, blocked, retry_after_s)
    }

    /// A granted write landed ([`WriteHold::released`]).
    pub fn released(
        &mut self,
        now: Mono,
        host: &str,
        assignment_id: &str,
    ) -> Option<write_hold::Event> {
        self.hold.released(now, host, assignment_id)
    }

    /// An assignment row expired ([`WriteHold::expired`]).
    pub fn expired(
        &mut self,
        now: Mono,
        row: &super::table::ExpiredAssignment,
    ) -> Option<write_hold::Event> {
        self.hold.expired(now, row)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::fleet_dispatch::write_budget::Rate;
    use crate::fleet_dispatch::write_hold::DEFAULT_HOLD;

    fn at(secs: u64) -> Mono {
        Mono(Duration::from_secs(secs))
    }

    /// The hold comes first: while it stands nothing is granted, whatever
    /// the budget holds; a refusal's `Retry-After` is what the caller waits.
    #[test]
    fn the_hold_gates_the_budget() {
        let mut g = WriteGate::new(DEFAULT_HOLD, Rate::default());
        assert_eq!(g.permit(at(0), "app-1", Class::Verdict), (Permit::Open, None));
        let _ = g
            .refused(at(1), "worker-a", "a-1", true, Some(120))
            .unwrap();
        assert_eq!(
            g.permit(at(2), "app-1", Class::Verdict),
            (Permit::Held { retry_after_s: 119 }, None)
        );
        assert_eq!(
            g.permit(at(2), "app-1", Class::Proposal),
            (Permit::Held { retry_after_s: 119 }, None),
            "the budget is never reached"
        );
        assert_eq!(g.level(at(2), "app-1"), Some(60), "and nothing was spent");
        // The time passed: the next write is the probe.
        assert_eq!(g.permit(at(121), "app-1", Class::Verdict), (Permit::Probe, None));
        let e = g.probe_started(at(121), "worker-b", "w-1");
        assert_eq!((e.reason, e.assignment_id.as_deref()), (write_hold::HOLD_ENDED, Some("w-1")));
        assert_eq!(
            g.permit(at(122), "app-1", Class::Verdict),
            (
                Permit::Held {
                    retry_after_s: write_hold::PROBE_WAIT_S
                },
                None
            )
        );
        let e = g.released(at(130), "worker-b", "w-1").unwrap();
        assert_eq!(e.reason, write_hold::PROBE_OK);
        assert_eq!(g.permit(at(131), "app-1", Class::Verdict), (Permit::Open, None));
    }

    /// The budget comes second, and only an open hold reaches it: the burst
    /// spent, a verdict is queued with the wait for its next permit, and a
    /// proposal sooner.
    #[test]
    fn an_open_hold_falls_to_the_budget() {
        let mut g = WriteGate::new(DEFAULT_HOLD, Rate::new(48));
        for _ in 0..6 {
            assert_eq!(g.permit(at(0), "app-1", Class::Verdict).0, Permit::Open);
            assert_eq!(g.take(at(0), "app-1", Class::Verdict), Decision::Granted);
        }
        assert_eq!(
            g.permit(at(0), "app-1", Class::Proposal),
            (Permit::Queued { retry_after_s: 75 }, None)
        );
        assert_eq!(g.permit(at(0), "app-1", Class::Verdict), (Permit::Open, None));
        assert_eq!(g.take(at(0), "app-1", Class::Verdict), Decision::Granted);
        assert_eq!(g.level(at(0), "app-1"), Some(5), "only the take spent a permit");
        // Another identity is not out.
        assert_eq!(g.permit(at(0), "app-2", Class::Proposal).0, Permit::Open);
    }

    /// A probe still needs a permit: with the identity out, the probe waits
    /// for the budget and no probe is started.
    #[test]
    fn a_probe_needs_a_permit_too() {
        let mut g = WriteGate::new(DEFAULT_HOLD, Rate::new(48));
        for _ in 0..12 {
            assert_eq!(g.take(at(0), "app-1", Class::Verdict), Decision::Granted);
        }
        let _ = g.refused(at(1), "worker-a", "a-1", true, None).unwrap();
        // The hold's minute refilled most of one permit: the probe waits
        // for the rest.
        assert_eq!(
            g.permit(at(61), "app-1", Class::Verdict),
            (Permit::Queued { retry_after_s: 15 }, None)
        );
        assert_eq!(
            g.permit(at(76), "app-1", Class::Verdict),
            (Permit::Probe, None),
            "one permit refilled"
        );
        assert_eq!(g.take(at(76), "app-1", Class::Verdict), Decision::Granted);
    }

    /// With pacing off (#17602) the hold is the only gate: every write the
    /// hold admits is granted and spends nothing, nothing is ever queued, a
    /// probe needs no permit, and a reload to a finite rate or back to off
    /// leaves the hold as it stands.
    #[test]
    fn with_pacing_off_the_hold_alone_gates_and_survives_a_reload() {
        let mut g = WriteGate::new(DEFAULT_HOLD, Pacing::Off);
        for _ in 0..1_000 {
            assert_eq!(g.take(at(0), "app-1", Class::Proposal), Decision::Granted);
        }
        assert_eq!(g.level(at(0), "app-1"), None, "nothing is counted");
        assert_eq!(g.permit(at(0), "app-1", Class::Proposal), (Permit::Open, None));
        let _ = g
            .refused(at(1), "worker-a", "a-1", true, Some(120))
            .unwrap();
        // Finite or off, a reload is the budget's: the hold stands.
        g.set_pacing(at(2), Rate::new(48));
        assert_eq!(
            g.permit(at(2), "app-1", Class::Verdict),
            (Permit::Held { retry_after_s: 119 }, None)
        );
        g.set_pacing(at(3), Pacing::Off);
        assert_eq!(
            g.permit(at(3), "app-1", Class::Proposal),
            (Permit::Held { retry_after_s: 118 }, None)
        );
        // The time passed: the next write is the probe, with no permit needed.
        assert_eq!(g.permit(at(121), "app-1", Class::Proposal), (Permit::Probe, None));
        let e = g.probe_started(at(121), "worker-b", "w-1");
        assert_eq!((e.reason, e.assignment_id.as_deref()), (write_hold::HOLD_ENDED, Some("w-1")));
        assert_eq!(
            g.permit(at(122), "app-1", Class::Verdict),
            (
                Permit::Held {
                    retry_after_s: write_hold::PROBE_WAIT_S
                },
                None
            )
        );
        let e = g.released(at(130), "worker-b", "w-1").unwrap();
        assert_eq!(e.reason, write_hold::PROBE_OK);
        assert_eq!(g.permit(at(131), "app-1", Class::Verdict), (Permit::Open, None));
    }
}
