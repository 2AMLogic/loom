//! The captain's exchange of scoped API-key observations (#16596, part of
//! #16563): where a host that learned a shared API key is exhausted or
//! rate-limited publishes it, and where the next host choosing a key reads
//! it before it launches.
//!
//! [`Exchange`] keeps **one record per scope** — `(provider, account,
//! optional model class)` — the last accepted observation, a failure or an
//! explicit recovery alike ([`proto::ReportedObservation`]). Pure and in
//! memory, on a `now` given in Unix seconds: the server's clock
//! ([`super::server::Clock`]) measures uptime, and these deadlines are
//! wall-clock instants. Nothing is persisted; a restarted captain starts
//! empty, and a reader that cannot read falls back to its local marks, which
//! is today's behaviour.
//!
//! # Order, not arrival
//!
//! The observations of one scope are ordered by what they claim, never by
//! when they arrive, so a retry or a delayed delivery keeps its original
//! place: by `(observed_at, resets_at or 0, kind)`. Z.ai retains a failure
//! until a newer one covers both its observation time and its deadline,
//! or a recovery proves it over. For other providers, greatest wins.
//!
//! - A recovery carries no reset, so **at equal `observed_at` a failure
//!   outranks a recovery**: evidence that contradicts itself within one
//!   second never opens a key. The deadline passes, or any later success
//!   clears it.
//! - Two failures at equal `observed_at` compare by deadline, the later
//!   winning: the same-second escalation the local pool allows
//!   (`bad_marks::escalate_bad_until_for_class`), never a shortening.
//! - An equal key is a duplicate: nothing changes, whichever host sent it.
//!
//! Hence the invariants the issue states: a replay carries its original
//! `observed_at` and deadline, so it neither extends a deadline nor outranks
//! what superseded it; a failure older than a recovery cannot resurrect it;
//! a recovery older than a failure cannot clear it.
//!
//! # Time bounds
//!
//! - A failure must reset after `now` — lapsed evidence holds nothing — and
//!   within [`MAX_RESET_HORIZON_SECS`].
//! - `observed_at` may lead the captain's clock by at most
//!   [`MAX_CLOCK_SKEW_SECS`] and lag it by at most [`MAX_OBSERVATION_AGE_SECS`]:
//!   an older observation is not accepted, however it arrives.
//! - A failure stays visible until its reset, even if the reset is weeks
//!   away. Every record also preserves ordering for [`MAX_OBSERVATION_AGE_SECS`]
//!   after its `observed_at`. If a failure expires sooner, readers stop
//!   seeing it at the reset, but its record still rejects older replays.
//!
//! # Bounds
//!
//! At most [`proto::MAX_OBSERVATIONS_PER_REPORT`] observations in a report
//! and [`MAX_RECORDS`] records. A record is never displaced to make room —
//! that would let a flood clear live marks: when the exchange is full, an
//! observation of a scope it does not hold is discarded, while a scope it
//! holds can still be updated, so a recovery is never refused for lack of
//! room.

use std::collections::BTreeMap;

use super::proto::{KeyMarkKind, KeyObservation, ReportedObservation, MAX_OBSERVATIONS_PER_REPORT};
use crate::api_keys_pool::bad_marks::normalize_model_class;
use crate::api_keys_pool::paths::{validate_account, validate_provider};
use crate::tokens_pool::health::MAX_EXHAUSTION_RESET_HORIZON_SECS;

/// The most scopes the exchange keeps a record for. A fleet holds a
/// handful of providers, each with a few dozen accounts and classes; the
/// bound exists so a buggy or hostile peer cannot grow the captain's memory
/// or the read's answer without limit, like `MAX_FLEET_HOLDS`.
pub const MAX_RECORDS: usize = 512;

/// How far behind the captain's clock an observation may be and still be
/// accepted, and how long a recovery is kept (#16596): a day covers a
/// delayed retry and a host that was offline when a peer saw the key
/// recover, without letting an old observation replay as if fresh.
pub const MAX_OBSERVATION_AGE_SECS: u64 = 24 * 60 * 60;

/// How far ahead of the captain's clock an observation's `observed_at` may
/// be. Hosts order their observations by their own clocks, so a host whose
/// clock is further off is refused rather than allowed to outrank the fleet.
pub const MAX_CLOCK_SKEW_SECS: u64 = 60;

/// The farthest a failure's `resets_at` may lie ahead: the same horizon a
/// Codex hold may carry, beyond which a deadline is a misparse.
pub const MAX_RESET_HORIZON_SECS: u64 = MAX_EXHAUSTION_RESET_HORIZON_SECS;

/// Why a report was refused whole. A refusal is a fault in the payload, so
/// it is an answer the reporter can act on, never a per-observation discard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// More observations than [`proto::MAX_OBSERVATIONS_PER_REPORT`].
    TooMany,
    /// `observations[i]`'s provider is not a provider label.
    Provider(usize),
    /// `observations[i]`'s account is not a registered account's label.
    Account(usize),
    /// `observations[i]` names a model class that is not a model id.
    Scope(usize),
    /// `observations[i]` is a failure without `resets_at`.
    ResetMissing(usize),
    /// `observations[i]` is a recovery that carries `resets_at`.
    ResetOnRecovery(usize),
}

impl Rejection {
    /// The captain's `400` message. It names the field and its rule, never
    /// the offending value: a label is where a pasted key would land.
    #[must_use]
    pub fn message(self) -> String {
        let at = |i: usize| format!("observations[{i}]");
        match self {
            Self::TooMany => {
                format!("a report carries at most {MAX_OBSERVATIONS_PER_REPORT} observations")
            }
            Self::Provider(i) => format!(
                "{}.provider must be a pool provider label (lowercase [a-z0-9][a-z0-9_-]*, \
                 1-64 characters)",
                at(i)
            ),
            Self::Account(i) => format!(
                "{}.account must be a registered account's label (lowercase \
                 [a-z0-9][a-z0-9_-]*, 1-64 characters)",
                at(i)
            ),
            Self::Scope(i) => format!(
                "{}.model_class must be a model id such as glm-5.3-flash (lowercase, no \
                 spaces); omit it for an account-wide observation",
                at(i)
            ),
            Self::ResetMissing(i) => format!(
                "{}.resets_at is required on a failure: the absolute Unix second the key is \
                 selectable again",
                at(i)
            ),
            Self::ResetOnRecovery(i) => {
                format!("{}.resets_at is not carried on a recovery", at(i))
            }
        }
    }
}

/// What one report left behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Outcome {
    /// The observations that became their scope's record.
    pub accepted: u32,
    /// The observations dropped on their own: superseded or a duplicate,
    /// lapsed, outside the time bounds, or of a scope the full exchange did
    /// not hold. Nothing changed for them.
    pub discarded: u32,
}

impl Outcome {
    /// The counts as the wire's `u32` pair.
    #[must_use]
    pub const fn counts(self) -> (u32, u32) {
        (self.accepted, self.discarded)
    }
}

/// A scope: one pooled key, optionally narrowed to one model class. The
/// map key, so a read is sorted by provider, account and class.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Scope {
    provider: String,
    account: String,
    model_class: Option<String>,
}

/// The exchange: every scope's last accepted observation.
#[derive(Debug, Default)]
pub struct Exchange {
    records: BTreeMap<Scope, ScopeHistory>,
}

#[derive(Debug)]
struct ScopeHistory {
    latest: ReportedObservation,
    zai: Option<ZaiHistory>,
}

/// Keep only overlapping holds that can survive different recoveries.
/// The oldest pair is coalesced conservatively if a scope reaches the cap.
const MAX_ZAI_HOLDS_PER_SCOPE: usize = 16;

#[derive(Default, Debug)]
struct ZaiHistory {
    failures: Vec<ReportedObservation>,
    recovery: Option<ReportedObservation>,
    cleared_until: u64,
}

impl ScopeHistory {
    fn new(record: ReportedObservation) -> Self {
        let zai = (record.provider == "zai").then(|| {
            let mut history = ZaiHistory::default();
            history.insert(record.clone());
            history
        });
        Self {
            latest: record,
            zai,
        }
    }

    fn insert(&mut self, record: ReportedObservation) -> bool {
        let newer = order_key(&record) > order_key(&self.latest);
        let accepted = self
            .zai
            .as_mut()
            .map_or(newer, |history| history.insert(record.clone()));
        if accepted && newer {
            self.latest = record;
        }
        accepted
    }

    fn append_live(&self, now: u64, out: &mut Vec<ReportedObservation>) {
        if let Some(history) = &self.zai {
            out.extend(
                history
                    .failures
                    .iter()
                    .filter(|hold| is_live(hold, now))
                    .cloned(),
            );
            // Share the recovery alongside a newer failure when it still
            // clears a longer deadline that another host may have retained.
            if let Some(recovery) = &history.recovery {
                if now.saturating_sub(recovery.observed_at) <= MAX_OBSERVATION_AGE_SECS
                    && (self.latest.kind == KeyMarkKind::Recovered
                        || history.cleared_until > now.max(self.latest.resets_at.unwrap_or(0)))
                {
                    out.push(recovery.clone());
                }
            }
        } else if is_live(&self.latest, now) {
            out.push(self.latest.clone());
        }
    }

    fn prune(&mut self, now: u64) -> bool {
        if let Some(history) = &mut self.zai {
            history.failures.retain(|hold| is_live(hold, now));
            if !history.failures.is_empty() {
                return true;
            }
        }
        self.latest.resets_at.is_some_and(|reset| reset > now)
            || now.saturating_sub(self.latest.observed_at) <= MAX_OBSERVATION_AGE_SECS
    }
}

impl ZaiHistory {
    fn insert(&mut self, record: ReportedObservation) -> bool {
        if let Some(deadline) = record.resets_at {
            if self
                .recovery
                .as_ref()
                .is_some_and(|r| r.observed_at > record.observed_at)
            {
                // Hosts may have committed this failure before sending it.
                self.cleared_until = self.cleared_until.max(deadline);
                return false;
            }
            if self.failures.iter().any(|held| dominates(held, &record)) {
                return false;
            }
            self.failures.retain(|held| !dominates(&record, held));
            self.failures.push(record);
            self.failures
                .sort_by_key(|held| std::cmp::Reverse(held.resets_at));
            if self.failures.len() > MAX_ZAI_HOLDS_PER_SCOPE {
                let oldest = self.failures.remove(0);
                self.failures[0].resets_at = oldest.resets_at;
            }
            return true;
        }

        if self
            .recovery
            .as_ref()
            .is_some_and(|r| r.observed_at >= record.observed_at)
        {
            return false;
        }
        let mut cleared_until = 0;
        self.failures.retain(|held| {
            if held.observed_at < record.observed_at {
                cleared_until = cleared_until.max(held.resets_at.unwrap_or(0));
                false
            } else {
                true
            }
        });
        // An older failure can still be in flight. Keep this recovery
        // even if it clears none of the failures already received.
        self.cleared_until = self.cleared_until.max(cleared_until);
        self.recovery = Some(record);
        true
    }
}

fn dominates(left: &ReportedObservation, right: &ReportedObservation) -> bool {
    order_key(left) >= order_key(right) && left.resets_at >= right.resets_at
}

impl Exchange {
    /// An empty exchange.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply `host`'s report at `now` (Unix seconds).
    ///
    /// The whole report is validated before any of it is applied, so a
    /// [`Rejection`] leaves every record as it was. Then each observation
    /// stands on its own against its scope's record ([module docs](self)).
    /// A duplicate scope within one report is judged against the earlier
    /// copy, in order.
    ///
    /// # Errors
    ///
    /// [`Rejection`] when the report is malformed or names an account that
    /// `registered(provider, account)` does not confirm; nothing was applied.
    pub fn report(
        &mut self,
        host: &str,
        observations: &[KeyObservation],
        now: u64,
        registered: &dyn Fn(&str, &str) -> bool,
    ) -> Result<Outcome, Rejection> {
        if observations.len() > MAX_OBSERVATIONS_PER_REPORT {
            return Err(Rejection::TooMany);
        }
        let checked: Vec<_> = observations
            .iter()
            .enumerate()
            .map(|(i, observation)| check(observation, i, registered))
            .collect::<Result<_, _>>()?;
        self.prune(now);
        let mut outcome = Outcome::default();
        for (scope, observation) in checked {
            if let Some(resets_at) = observation.resets_at {
                // Lapsed evidence holds nothing; a deadline past the horizon
                // is a misparse.
                if resets_at <= now || resets_at > now.saturating_add(MAX_RESET_HORIZON_SECS) {
                    outcome.discarded += 1;
                    continue;
                }
            }
            if observation.observed_at > now.saturating_add(MAX_CLOCK_SKEW_SECS)
                || now.saturating_sub(observation.observed_at) > MAX_OBSERVATION_AGE_SECS
            {
                outcome.discarded += 1;
                continue;
            }
            let record = ReportedObservation::new(observation, host.to_string());
            let full = self.records.len() >= MAX_RECORDS;
            let accepted = match self.records.entry(scope) {
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().insert(record)
                }
                std::collections::btree_map::Entry::Vacant(entry) if !full => {
                    entry.insert(ScopeHistory::new(record));
                    true
                }
                std::collections::btree_map::Entry::Vacant(_) => false,
            };
            if accepted {
                outcome.accepted += 1;
            } else {
                outcome.discarded += 1;
            }
        }
        Ok(outcome)
    }

    /// Every live observation at `now`, sorted by scope: failures whose
    /// deadline is still ahead, and recoveries not yet
    /// [`MAX_OBSERVATION_AGE_SECS`] old. An expired failure is hidden here
    /// but kept as ordering history until it is too old to be replayed.
    pub fn snapshot(&mut self, now: u64) -> Vec<ReportedObservation> {
        self.prune(now);
        let mut live = Vec::new();
        for history in self.records.values() {
            history.append_live(now, &mut live);
        }
        live
    }

    /// How many records are held, live or not.
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether nothing is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Keep outstanding failures until reset and all records while an
    /// observation they supersede could still be accepted.
    fn prune(&mut self, now: u64) {
        self.records.retain(|_, history| history.prune(now));
    }
}

/// Whether readers still see `record` at `now`: a failure until its
/// deadline, a recovery until the age bound (which `prune` enforces).
fn is_live(record: &ReportedObservation, now: u64) -> bool {
    record.resets_at.is_none_or(|resets_at| resets_at > now)
}

/// Validate one observation and normalize its scope: the class a reporter
/// names is the class the exchange keys on, so two spellings of one
/// allowance are one scope.
fn check(
    observation: &KeyObservation,
    i: usize,
    registered: &dyn Fn(&str, &str) -> bool,
) -> Result<(Scope, KeyObservation), Rejection> {
    validate_provider(&observation.provider).map_err(|_| Rejection::Provider(i))?;
    validate_account(&observation.account).map_err(|_| Rejection::Account(i))?;
    // A well-formed name is not yet a registered one: the exchange would
    // otherwise echo a label no host holds a key for.
    if !registered(&observation.provider, &observation.account) {
        return Err(Rejection::Account(i));
    }
    // An explicitly invalid class is refused, never widened to account-wide:
    // quietly marking a whole account for a class that was asked for is the
    // failure `mark_bad_for_class` refuses too.
    let model_class = match &observation.model_class {
        None => None,
        Some(raw) => Some(normalize_model_class(raw).ok_or(Rejection::Scope(i))?),
    };
    match observation.kind {
        KeyMarkKind::Recovered if observation.resets_at.is_some() => {
            return Err(Rejection::ResetOnRecovery(i));
        }
        KeyMarkKind::Exhausted | KeyMarkKind::RateLimited if observation.resets_at.is_none() => {
            return Err(Rejection::ResetMissing(i));
        }
        _ => {}
    }
    let normalized = KeyObservation {
        model_class,
        ..observation.clone()
    };
    let scope = Scope {
        provider: normalized.provider.clone(),
        account: normalized.account.clone(),
        model_class: normalized.model_class.clone(),
    };
    Ok((scope, normalized))
}

/// What orders the observations of one scope: greatest wins, equal is a
/// duplicate. A recovery's `0` is below every failure's deadline, which is
/// always a future second.
fn order_key(record: &ReportedObservation) -> (u64, u64, u8) {
    (record.observed_at, record.resets_at.unwrap_or(0), record.kind.rank())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;
    const A: &str = "worker-a";
    const B: &str = "worker-b";

    fn failure(kind: KeyMarkKind, observed_at: u64, resets_at: u64) -> KeyObservation {
        KeyObservation {
            provider: "zai".into(),
            account: "agent-7".into(),
            model_class: None,
            kind,
            resets_at: Some(resets_at),
            observed_at,
        }
    }

    fn recovery(observed_at: u64) -> KeyObservation {
        KeyObservation {
            provider: "zai".into(),
            account: "agent-7".into(),
            model_class: None,
            kind: KeyMarkKind::Recovered,
            resets_at: None,
            observed_at,
        }
    }

    fn scoped(mut observation: KeyObservation, class: &str) -> KeyObservation {
        observation.model_class = Some(class.into());
        observation
    }

    fn report(exchange: &mut Exchange, host: &str, observations: &[KeyObservation]) -> Outcome {
        exchange
            .report(host, observations, NOW, &|_, _| true)
            .unwrap()
    }

    fn live(exchange: &mut Exchange, now: u64) -> Vec<ReportedObservation> {
        exchange.snapshot(now)
    }

    fn assert_discarded(outcome: Outcome) {
        assert_eq!(outcome.counts(), (0, 1), "nothing was accepted");
    }

    /// The last accepted observation of a scope is what a read returns, with
    /// the verified reporter and the order it claims.
    #[test]
    fn the_last_accepted_observation_of_a_scope_is_what_a_read_returns() {
        let mut exchange = Exchange::new();
        let outcome =
            report(&mut exchange, A, &[failure(KeyMarkKind::Exhausted, NOW, NOW + 3_600)]);
        assert_eq!(outcome.counts(), (1, 0));
        let records = live(&mut exchange, NOW);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].reported_by, A);
        assert_eq!(records[0].observed_at, NOW);
        assert_eq!(records[0].resets_at, Some(NOW + 3_600));
        assert_eq!(records[0].kind, KeyMarkKind::Exhausted);
        assert!(!exchange.is_empty());
    }

    /// A failure is live immediately before its absolute reset and gone at
    /// the instant, for both kinds.
    #[test]
    fn the_reset_boundary_is_exclusive() {
        for kind in [KeyMarkKind::Exhausted, KeyMarkKind::RateLimited] {
            let mut exchange = Exchange::new();
            report(&mut exchange, A, &[failure(kind, NOW, NOW + 60)]);
            assert_eq!(live(&mut exchange, NOW + 59).len(), 1, "{kind:?}");
            assert!(live(&mut exchange, NOW + 60).is_empty(), "{kind:?} at the instant");
            assert_eq!(exchange.len(), 1, "hidden from readers, kept as ordering history");
        }
    }

    /// A recovery is kept for the age bound, then forgotten.
    #[test]
    fn a_recovery_is_kept_for_the_age_bound() {
        let mut exchange = Exchange::new();
        report(&mut exchange, A, &[recovery(NOW)]);
        let edge = NOW + MAX_OBSERVATION_AGE_SECS;
        assert_eq!(live(&mut exchange, edge).len(), 1);
        assert!(live(&mut exchange, edge + 1).is_empty());
    }

    /// Order is by what an observation claims, not by when it arrives: a
    /// newer recovery clears a failure, the replayed failure cannot
    /// resurrect it, and the recovery survives its own replay.
    #[test]
    fn a_recovery_clears_a_failure_and_the_replayed_failure_stays_out() {
        let mut exchange = Exchange::new();
        report(&mut exchange, A, &[failure(KeyMarkKind::Exhausted, NOW - 10, NOW + 3_600)]);
        let outcome = report(&mut exchange, B, &[recovery(NOW)]);
        assert_eq!(outcome.counts(), (1, 0));
        let records = live(&mut exchange, NOW);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind, KeyMarkKind::Recovered);
        assert_eq!(records[0].reported_by, B);

        // The original failure, delivered again: discarded, still clear.
        assert_discarded(report(
            &mut exchange,
            A,
            &[failure(KeyMarkKind::Exhausted, NOW - 10, NOW + 3_600)],
        ));
        assert_eq!(live(&mut exchange, NOW)[0].kind, KeyMarkKind::Recovered);
        // The recovery, delivered again: a duplicate.
        assert_discarded(report(&mut exchange, B, &[recovery(NOW)]));
        assert_eq!(live(&mut exchange, NOW)[0].reported_by, B);
    }

    /// A newer failure keeps its original deadline through replays of itself
    /// and of the success it superseded; an empty report changes nothing.
    #[test]
    fn a_newer_failure_keeps_its_deadline_against_replays_and_an_empty_report() {
        let mut exchange = Exchange::new();
        report(&mut exchange, A, &[failure(KeyMarkKind::RateLimited, NOW - 30, NOW + 20)]);
        report(&mut exchange, B, &[recovery(NOW - 10)]);
        report(&mut exchange, A, &[failure(KeyMarkKind::Exhausted, NOW - 5, NOW + 500)]);
        fn still(exchange: &mut Exchange) {
            let records = live(exchange, NOW);
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].kind, KeyMarkKind::Exhausted);
            assert_eq!(records[0].resets_at, Some(NOW + 500));
            assert_eq!(records[0].reported_by, A);
        }
        // B's success, delivered again after the failure it predates.
        assert_discarded(report(&mut exchange, B, &[recovery(NOW - 10)]));
        still(&mut exchange);
        // The failure's own replay: a duplicate, the same deadline.
        assert_discarded(report(
            &mut exchange,
            A,
            &[failure(KeyMarkKind::Exhausted, NOW - 5, NOW + 500)],
        ));
        still(&mut exchange);
        // A report that leaves the scope out says nothing about it.
        assert_eq!(report(&mut exchange, B, &[]).counts(), (0, 0));
        still(&mut exchange);
    }

    /// A recovery observed before a failure cannot clear it, from any host.
    #[test]
    fn an_older_recovery_cannot_clear_a_newer_failure() {
        let mut exchange = Exchange::new();
        report(&mut exchange, A, &[failure(KeyMarkKind::Exhausted, NOW, NOW + 3_600)]);
        assert_eq!(report(&mut exchange, B, &[recovery(NOW - 1)]).counts(), (1, 0));
        assert_eq!(live(&mut exchange, NOW)[0].kind, KeyMarkKind::Exhausted);
    }

    #[test]
    fn review_zai_late_refusal_cannot_revive_a_hold_from_before_recovery() {
        use KeyMarkKind::RateLimited;
        let mut exchange = Exchange::new();
        let class = "glm-5.3-flash";
        let recent = scoped(failure(RateLimited, NOW - 10, NOW + 50), class);
        let recovered = scoped(recovery(NOW - 15), class);
        let delayed = scoped(failure(RateLimited, NOW - 20, NOW + 1780), class);

        report(&mut exchange, A, &[recent]);
        report(&mut exchange, B, &[recovered]);
        report(&mut exchange, A, &[delayed]);

        let active = live(&mut exchange, NOW);
        assert!(active
            .iter()
            .any(|record| record.resets_at == Some(NOW + 50)));
        assert!(active
            .iter()
            .all(|record| record.resets_at != Some(NOW + 1780)));
        assert!(live(&mut exchange, NOW + 50)
            .iter()
            .all(|record| record.kind == KeyMarkKind::Recovered));
    }

    /// Equal `observed_at`: a failure outranks a recovery whichever arrives
    /// first; two failures compare by deadline; an identical observation is
    /// a duplicate from whichever host.
    #[test]
    fn equal_ordering_values_have_a_deterministic_rule() {
        // Failure over recovery, in both arrival orders.
        for (first, second) in [
            (failure(KeyMarkKind::RateLimited, NOW, NOW + 60), recovery(NOW)),
            (recovery(NOW), failure(KeyMarkKind::RateLimited, NOW, NOW + 60)),
        ] {
            let mut exchange = Exchange::new();
            report(&mut exchange, A, std::slice::from_ref(&first));
            report(&mut exchange, B, std::slice::from_ref(&second));
            let records = live(&mut exchange, NOW);
            assert_eq!(records.len(), 1, "{first:?} then {second:?}");
            assert_eq!(records[0].kind, KeyMarkKind::RateLimited);
            if first.kind == KeyMarkKind::Recovered {
                assert_eq!(records[0].reported_by, B, "the failure replaced the recovery");
            }
        }

        // Two failures at one instant: the later deadline wins, never a
        // shortening, whichever way round they arrive.
        let weak = failure(KeyMarkKind::RateLimited, NOW, NOW + 60);
        let strong = failure(KeyMarkKind::Exhausted, NOW, NOW + 3_600);
        for (first, second) in [(&weak, &strong), (&strong, &weak)] {
            let mut exchange = Exchange::new();
            report(&mut exchange, A, std::slice::from_ref(first));
            report(&mut exchange, B, std::slice::from_ref(second));
            let records = live(&mut exchange, NOW);
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].resets_at, Some(NOW + 3_600));
            assert_eq!(records[0].kind, KeyMarkKind::Exhausted);
        }

        // At the same observation time and deadline, exhaustion wins in either order.
        let limited = failure(KeyMarkKind::RateLimited, NOW, NOW + 3_600);
        for (first, second) in [(&limited, &strong), (&strong, &limited)] {
            let mut exchange = Exchange::new();
            report(&mut exchange, A, std::slice::from_ref(first));
            report(&mut exchange, B, std::slice::from_ref(second));
            assert_eq!(live(&mut exchange, NOW)[0].kind, KeyMarkKind::Exhausted);
        }

        // Identical observations from two hosts: one record, the first
        // reporter's.
        let mut exchange = Exchange::new();
        report(&mut exchange, A, std::slice::from_ref(&strong));
        assert_discarded(report(&mut exchange, B, &[strong]));
        assert_eq!(live(&mut exchange, NOW)[0].reported_by, A);
    }

    /// Provider, account and model class are separate scopes: a failure on
    /// one leaves the others untouched, and so does a recovery.
    #[test]
    fn scopes_are_independent() {
        let mut exchange = Exchange::new();
        let mut other_provider = failure(KeyMarkKind::Exhausted, NOW, NOW + 60);
        other_provider.provider = "openai".into();
        let mut other_account = failure(KeyMarkKind::Exhausted, NOW, NOW + 60);
        other_account.account = "agent-8".into();
        report(
            &mut exchange,
            A,
            &[
                failure(KeyMarkKind::Exhausted, NOW, NOW + 60),
                other_provider.clone(),
                other_account.clone(),
                scoped(failure(KeyMarkKind::Exhausted, NOW, NOW + 60), "glm-5.4"),
                scoped(failure(KeyMarkKind::Exhausted, NOW, NOW + 60), "glm-5.3-flash"),
            ],
        );
        assert_eq!(exchange.len(), 5);
        // A recovery on one class clears that class only.
        report(&mut exchange, B, &[scoped(recovery(NOW + 1), "glm-5.4")]);
        let records = live(&mut exchange, NOW);
        assert_eq!(records.len(), 5);
        let recovered: Vec<_> = records
            .iter()
            .filter(|r| r.kind == KeyMarkKind::Recovered)
            .collect();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].model_class.as_deref(), Some("glm-5.4"));
        assert!(records
            .iter()
            .any(|r| r.model_class.as_deref() == Some("glm-5.3-flash")));
        assert!(records.iter().any(|r| r.account == "agent-8"));
        assert!(records
            .iter()
            .any(|r| r.provider == "openai" && r.account == "agent-7"));
        // A read is sorted by scope.
        let keys: Vec<_> = records
            .iter()
            .map(|r| (r.provider.clone(), r.account.clone(), r.model_class.clone()))
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
    }

    /// Time bounds: lapsed, too far out, too old and too far ahead are each
    /// discarded on their own, and leave the scope's record alone.
    #[test]
    fn observations_outside_the_time_bounds_are_discarded() {
        let mut exchange = Exchange::new();
        let stale = failure(KeyMarkKind::Exhausted, NOW - 5, NOW + 100);
        report(&mut exchange, A, std::slice::from_ref(&stale));
        for (what, observation) in [
            ("lapsed", failure(KeyMarkKind::Exhausted, NOW - 1, NOW)),
            (
                "lapsed by a second",
                failure(KeyMarkKind::Exhausted, NOW, NOW.saturating_sub(1)),
            ),
            (
                "too far out",
                failure(KeyMarkKind::Exhausted, NOW, NOW + MAX_RESET_HORIZON_SECS + 1),
            ),
            (
                "too old",
                failure(KeyMarkKind::Exhausted, NOW - MAX_OBSERVATION_AGE_SECS - 1, NOW + 60),
            ),
            (
                "too far ahead",
                failure(KeyMarkKind::Exhausted, NOW + MAX_CLOCK_SKEW_SECS + 1, NOW + 60),
            ),
            (
                "a recovery too far ahead",
                KeyObservation {
                    kind: KeyMarkKind::Recovered,
                    resets_at: None,
                    observed_at: NOW + MAX_CLOCK_SKEW_SECS + 1,
                    ..stale.clone()
                },
            ),
        ] {
            assert_discarded(report(&mut exchange, B, std::slice::from_ref(&observation)));
            let records = live(&mut exchange, NOW);
            assert_eq!(records.len(), 1, "{what}");
            assert_eq!(records[0].resets_at, Some(NOW + 100), "{what}");
        }
        // The edges themselves are inside, each on its own scope.
        fn on(observation: KeyObservation, account: &str) -> KeyObservation {
            KeyObservation {
                account: account.into(),
                ..observation
            }
        }
        let mut edge = Exchange::new();
        report(
            &mut edge,
            A,
            &[
                on(failure(KeyMarkKind::Exhausted, NOW, NOW + 1), "resets-next-second"),
                on(
                    failure(KeyMarkKind::Exhausted, NOW - MAX_OBSERVATION_AGE_SECS, NOW + 2),
                    "as-old-as-allowed",
                ),
                on(
                    failure(KeyMarkKind::Exhausted, NOW + MAX_CLOCK_SKEW_SECS, NOW + 3),
                    "as-ahead-as-allowed",
                ),
                on(
                    failure(KeyMarkKind::Exhausted, NOW, NOW + MAX_RESET_HORIZON_SECS),
                    "as-far-as-allowed",
                ),
            ],
        );
        let records = live(&mut edge, NOW);
        assert_eq!(records.len(), 4);
        let resets = |account: &str| {
            records
                .iter()
                .find(|r| r.account == account)
                .unwrap_or_else(|| panic!("{account} was accepted"))
                .resets_at
        };
        assert_eq!(resets("as-old-as-allowed"), Some(NOW + 2));
        assert_eq!(resets("as-ahead-as-allowed"), Some(NOW + 3));
        assert_eq!(resets("as-far-as-allowed"), Some(NOW + MAX_RESET_HORIZON_SECS));
    }

    /// A malformed report is refused whole and nothing in it is applied,
    /// whichever position the fault is in.
    #[test]
    fn a_malformed_report_is_refused_whole_and_changes_nothing() {
        let mut exchange = Exchange::new();
        report(&mut exchange, A, &[failure(KeyMarkKind::Exhausted, NOW, NOW + 100)]);
        let good = failure(KeyMarkKind::Exhausted, NOW + 1, NOW + 200);
        fn bad(change: fn(&mut KeyObservation), good: &KeyObservation) -> KeyObservation {
            let mut observation = good.clone();
            change(&mut observation);
            observation
        }
        let cases: Vec<(Rejection, KeyObservation)> = vec![
            (Rejection::Account(1), bad(|o| o.account = "../etc".into(), &good)),
            (Rejection::Account(1), bad(|o| o.account = "Agent-7".into(), &good)),
            (Rejection::Provider(1), bad(|o| o.provider = "Zai".into(), &good)),
            (Rejection::Scope(1), bad(|o| o.model_class = Some("has space".into()), &good)),
            (Rejection::Scope(1), bad(|o| o.model_class = Some(String::new()), &good)),
            (Rejection::Scope(1), bad(|o| o.model_class = Some("x".repeat(65)), &good)),
            (Rejection::ResetMissing(1), bad(|o| o.resets_at = None, &good)),
            (
                Rejection::ResetOnRecovery(1),
                KeyObservation {
                    kind: KeyMarkKind::Recovered,
                    ..good.clone()
                },
            ),
        ];
        for (rejection, observation) in cases {
            let err = exchange
                .report(B, &[good.clone(), observation], NOW, &|_, _| true)
                .unwrap_err();
            assert_eq!(err, rejection);
            let message = err.message();
            assert!(message.starts_with("observations[1]"), "{message}");
            let records = live(&mut exchange, NOW);
            assert_eq!(records.len(), 1, "{message}");
            assert_eq!(records[0].resets_at, Some(NOW + 100), "{message}");
        }
        let err = exchange
            .report(B, &vec![good.clone(); MAX_OBSERVATIONS_PER_REPORT + 1], NOW, &|_, _| true)
            .unwrap_err();
        assert_eq!(err, Rejection::TooMany);
        assert_eq!(
            exchange
                .report(B, &vec![good.clone(); MAX_OBSERVATIONS_PER_REPORT], NOW, &|_, _| true)
                .unwrap()
                .counts(),
            (1, MAX_OBSERVATIONS_PER_REPORT as u32 - 1),
            "at the bound is fine: one scope, one accepted, the rest duplicates"
        );
        // The messages name the field and the rule, never the value.
        assert!(!Rejection::Account(0).message().contains("etc"));
    }

    /// An explicit class is normalized on the wire's terms, so two spellings
    /// of one allowance are one scope.
    #[test]
    fn an_explicit_class_is_normalized() {
        let mut exchange = Exchange::new();
        report(
            &mut exchange,
            A,
            &[scoped(
                failure(KeyMarkKind::Exhausted, NOW, NOW + 60),
                "GLM-5.4#high",
            )],
        );
        assert_eq!(live(&mut exchange, NOW)[0].model_class.as_deref(), Some("glm-5.4"));
    }

    /// A full exchange never displaces a record: a new scope is discarded,
    /// a held scope can still be updated, so a recovery is never refused.
    #[test]
    fn a_full_exchange_never_displaces_a_record() {
        let mut exchange = Exchange::new();
        for i in 0..MAX_RECORDS {
            let mut observation = failure(KeyMarkKind::Exhausted, NOW, NOW + 60);
            observation.account = format!("account-{i}");
            assert_eq!(report(&mut exchange, A, &[observation]).counts(), (1, 0));
        }
        assert_eq!(exchange.len(), MAX_RECORDS);
        let mut extra = failure(KeyMarkKind::Exhausted, NOW, NOW + 60);
        extra.account = "one-too-many".into();
        assert_discarded(report(&mut exchange, B, std::slice::from_ref(&extra)));
        assert_eq!(exchange.len(), MAX_RECORDS);
        // A scope the exchange holds can still be updated.
        let mut recovered = recovery(NOW + 1);
        recovered.account = "account-7".into();
        assert_eq!(report(&mut exchange, B, &[recovered]).counts(), (1, 0));
        let seventh = |exchange: &mut Exchange| {
            live(exchange, NOW)
                .into_iter()
                .find(|r| r.account == "account-7")
                .unwrap_or_else(|| panic!("account-7 lost its record"))
        };
        assert_eq!(seventh(&mut exchange).kind, KeyMarkKind::Recovered);
        // Expired failures are ordering history, so they still hold their
        // room; it frees once they are too old to be replayed.
        let mut fresh = failure(KeyMarkKind::Exhausted, NOW + 61, NOW + 120);
        fresh.account = "one-too-many".into();
        assert_discarded(
            exchange
                .report(B, std::slice::from_ref(&fresh), NOW + 61, &|_, _| true)
                .unwrap(),
        );
        let later = NOW + 1 + MAX_OBSERVATION_AGE_SECS + 1;
        fresh.observed_at = later;
        fresh.resets_at = Some(later + 60);
        assert_eq!(
            exchange
                .report(B, &[fresh], later, &|_, _| true)
                .unwrap()
                .counts(),
            (1, 0)
        );
        assert_eq!(exchange.len(), 1, "everything older was forgotten; the new record remains");
    }

    /// An expired failure is hidden from readers but keeps its place in the
    /// order: a replay of an older failure cannot reappear in its stead, for
    /// account-wide and model-scoped reports, with or without a read between.
    #[test]
    fn an_expired_failure_still_supersedes_an_older_replay() {
        for class in [None, Some("glm-5.4")] {
            for read_between in [false, true] {
                let mut exchange = Exchange::new();
                let mk = |o: KeyObservation| match class {
                    Some(c) => scoped(o, c),
                    None => o,
                };
                let exhausted = mk(failure(KeyMarkKind::Exhausted, NOW + 100, NOW + 200));
                let recovered = mk(recovery(NOW + 101));
                let limited = mk(failure(KeyMarkKind::RateLimited, NOW + 102, NOW + 105));
                let at = |t: u64| NOW + t;
                for (observation, now) in [(&exhausted, 100), (&recovered, 101), (&limited, 102)] {
                    exchange
                        .report(A, std::slice::from_ref(observation), at(now), &|_, _| true)
                        .unwrap();
                }
                if read_between {
                    assert!(exchange
                        .snapshot(at(105))
                        .iter()
                        .all(|r| r.kind == KeyMarkKind::Recovered));
                }
                let replay = exchange
                    .report(B, std::slice::from_ref(&exhausted), at(105), &|_, _| true)
                    .unwrap();
                assert_eq!(replay.counts(), (0, 1), "{class:?} read_between={read_between}");
                let remaining = exchange.snapshot(at(105));
                assert_eq!(remaining.len(), 1);
                assert_eq!(remaining[0].kind, KeyMarkKind::Recovered, "no failure is visible");
            }
        }
    }

    /// A well-formed account the registry does not know is refused whole,
    /// and the earlier snapshot is untouched.
    #[test]
    fn an_unregistered_account_is_refused_whole() {
        let mut exchange = Exchange::new();
        let known = |_: &str, account: &str| account == "agent-7";
        let good = failure(KeyMarkKind::Exhausted, NOW, NOW + 100);
        exchange
            .report(A, std::slice::from_ref(&good), NOW, &known)
            .unwrap();
        let mut unknown = recovery(NOW + 1);
        unknown.account = "never-registered".into();
        let err = exchange
            .report(B, &[recovery(NOW + 1), unknown], NOW, &known)
            .unwrap_err();
        assert_eq!(err, Rejection::Account(1));
        let records = live(&mut exchange, NOW);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind, KeyMarkKind::Exhausted, "the registered half was not applied");
    }

    /// The invariant the retention rule exists for: a recovery forgotten
    /// with age cannot let an older, still-live failure back in, because
    /// that failure is by then too old to be accepted.
    #[test]
    fn a_forgotten_recovery_never_lets_an_older_failure_back_in() {
        let mut exchange = Exchange::new();
        let weekly = failure(KeyMarkKind::Exhausted, NOW, NOW + 7 * 24 * 3_600);
        report(&mut exchange, A, std::slice::from_ref(&weekly));
        report(&mut exchange, B, &[recovery(NOW + 60)]);
        let later = NOW + 60 + MAX_OBSERVATION_AGE_SECS + 1;
        assert!(
            live(&mut exchange, later).is_empty(),
            "the recovery aged out before the weekly deadline"
        );
        assert!(exchange.is_empty());
        assert_discarded(
            exchange
                .report(A, std::slice::from_ref(&weekly), later, &|_, _| true)
                .unwrap(),
        );
        assert!(live(&mut exchange, later).is_empty(), "and nothing came back");
    }
}
