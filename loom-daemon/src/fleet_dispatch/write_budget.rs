//! The captain's content-creation budget per writer identity (#17578, slice 3
//! of #17573).
//!
//! GitHub throttles content creation per actor, and every fleet host writes as
//! the one dispatch App. So eight hosts each writing at an ordinary pace
//! together exceeded the writer's ceiling on 2026-12-21 (about 600
//! content-creating writes in an hour; a pre-burst hour had about 30), GitHub
//! blocked the identity, and with it all dispatch (#17575). The budget keeps
//! the fleet under that ceiling: a content-creating write asks the captain
//! for a permit, and the captain grants at the rate the fleet store sets —
//! below GitHub's, whatever it is set to ([`Rate::from_config`] clamps it).
//!
//! A **token bucket per writer identity**, on the injected monotonic clock
//! ([`Mono`]). The bucket holds a burst ([`Rate::burst`]) and refills at the
//! configured rate, so demand above the rate is **queued** — answered
//! [`Decision::Queued`] with `retry_after_s` — and never reaches GitHub.
//!
//! **Two classes, so the writes that move an item are the last to wait.** A
//! claim's lease comment, a verdict and a merge are [`Class::Verdict`]; an
//! Architect, Hermit or Guide proposal is [`Class::Proposal`]. Under
//! contention the bucket drains, and a proposal may draw only its upper half:
//! it queues once the level falls to the floor (the bucket's lower half),
//! while verdicts are granted to the last permit. Proposals are the first to wait, verdicts the
//! last.
//!
//! Pure and soft, like [`super::write_hold`]: one in-memory map on the
//! captain's clock, forgotten on a restart.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::table::Mono;

/// GitHub's guidance for one actor's content-generating requests: at most
/// this many an hour. The 2026-12-21 block came at about 600.
pub const CEILING_PER_HOUR: u64 = 500;
/// The same guidance per minute.
pub const CEILING_PER_MINUTE: u64 = 80;
/// What a content-creating write that asks for no permit may use: an
/// attended session's `gh`, a role agent's. The budget never spends it.
const HEADROOM_PER_HOUR: u64 = 100;
/// The most the fleet store may set: the ceiling less the headroom.
pub const MAX_PER_HOUR: u64 = CEILING_PER_HOUR - HEADROOM_PER_HOUR;
/// The rate when the fleet store sets none: a sustained four a minute, eight
/// times a pre-burst hour.
pub const DEFAULT_PER_HOUR: u64 = 240;
/// The most a bucket holds at once, so a full bucket plus a minute's refill
/// stays under [`CEILING_PER_MINUTE`].
pub const MAX_BURST: u64 = 60;
/// The least a bucket holds, whatever the rate: every roster host can claim
/// at once after a captain roll.
pub const MIN_BURST: u64 = 12;
/// Identities the captain keeps a bucket for. One fleet writes as one App;
/// a caller cannot grow the map past this.
pub const MAX_IDENTITIES: usize = 64;
/// Longest writer identity believed.
pub const MAX_WRITER_LEN: usize = 64;
/// The one identity the fleet's writes are bucketed under: a claim names no
/// writer, and every fleet host writes as the one dispatch App.
pub const DEFAULT_WRITER: &str = "fleet-writer";

/// The identity `named` is charged to. The dispatch App reaches the captain
/// under several names (`fleet-writer`, its App id, its bot login) and the
/// captain cannot tell them from a second actor, so every name shares the
/// fleet's bucket: a new name never opens a fresh allowance. A second writing
/// actor gets its own bucket by being mapped here.
#[must_use]
pub fn canonical_writer(_named: &str) -> &'static str {
    DEFAULT_WRITER
}

/// A permit is counted in millionths, so the refill can be continuous: a
/// reading rounded to the nearest millionth, never drifted by truncation.
const MICRO: u64 = 1_000_000;
const MS_PER_HOUR: u64 = 3_600_000;

/// Which kind of content-creating write asks for a permit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    /// A claim's lease comment, a verdict, a merge: the last to wait.
    Verdict,
    /// An Architect, Hermit or Guide proposal: the first to wait.
    Proposal,
}

impl Class {
    /// The wire token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verdict => "verdict",
            Self::Proposal => "proposal",
        }
    }
}

/// Writes per hour per writer identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rate {
    per_hour: u64,
}

impl Default for Rate {
    fn default() -> Self {
        Self::new(DEFAULT_PER_HOUR)
    }
}

impl Rate {
    /// The rate, clamped to `1..=MAX_PER_HOUR`.
    #[must_use]
    pub const fn new(per_hour: u64) -> Self {
        Self {
            per_hour: clamp(per_hour, 1, MAX_PER_HOUR),
        }
    }

    /// Writes per hour.
    #[must_use]
    pub const fn per_hour(self) -> u64 {
        self.per_hour
    }

    /// What a bucket holds at once: a quarter of an hour's allowance, so
    /// every host can claim after a captain roll, never past the per-minute
    /// ceiling.
    #[must_use]
    pub const fn burst(self) -> u64 {
        clamp(self.per_hour / 4, MIN_BURST, MAX_BURST)
    }
}

/// `n`, within `lo..=hi`.
const fn clamp(n: u64, lo: u64, hi: u64) -> u64 {
    if n < lo {
        lo
    } else if n > hi {
        hi
    } else {
        n
    }
}

/// `fleetDispatch.writeBudgetPerHour` from the fleet store's
/// `config.defaults`. Absent is the default, silently. A zero, a
/// non-integer or a value over [`MAX_PER_HOUR`] is never taken as it
/// stands: it falls to the default, or is clamped under the ceiling, and
/// the second of the pair says so for the captain's log.
pub fn rate_from_config(raw: Option<&serde_json::Value>) -> (Rate, Option<String>) {
    const KEY: &str = "fleetDispatch.writeBudgetPerHour";
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return (Rate::default(), None);
    };
    match raw.as_u64() {
        Some(0) => (
            Rate::default(),
            Some(format!(
                "{KEY} = {raw} must be a positive whole number of writes per hour; using \
                 {DEFAULT_PER_HOUR}"
            )),
        ),
        Some(n) if n > MAX_PER_HOUR => (
            Rate::new(n),
            Some(format!(
                "{KEY} = {n} is over the {MAX_PER_HOUR} an hour the budget may grant (GitHub \
                 blocks content creation at {CEILING_PER_HOUR}); using {MAX_PER_HOUR}"
            )),
        ),
        Some(n) => (Rate::new(n), None),
        None => (
            Rate::default(),
            Some(format!(
                "{KEY} = {raw} must be a positive whole number of writes per hour; using \
                 {DEFAULT_PER_HOUR}"
            )),
        ),
    }
}

/// What the budget said about one write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// The identity has a permit.
    Granted,
    /// None free: ask again in `retry_after_s`.
    Queued { retry_after_s: u64 },
}

/// One identity's bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bucket {
    /// Permits in hand, in millionths of a write.
    level: u64,
    /// When `level` was last refilled.
    at: Mono,
}

/// The budget: a bucket per writer identity, all refilling at one rate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteBudget {
    rate: Rate,
    buckets: BTreeMap<String, Bucket>,
}

impl Default for WriteBudget {
    fn default() -> Self {
        Self::new(Rate::default())
    }
}

impl WriteBudget {
    /// An empty budget granting `rate` writes an hour per identity.
    #[must_use]
    pub fn new(rate: Rate) -> Self {
        Self {
            rate,
            buckets: BTreeMap::new(),
        }
    }

    /// The configured rate.
    #[must_use]
    pub const fn rate(&self) -> Rate {
        self.rate
    }

    /// The fleet store's rate, from `now`: buckets refill to now at the old
    /// rate, then at the new one, keeping what they hold within the new
    /// burst.
    pub fn set_rate(&mut self, now: Mono, rate: Rate) {
        let old = self.rate;
        for b in self.buckets.values_mut() {
            Self::refill(old, b, now);
        }
        self.rate = rate;
        for b in self.buckets.values_mut() {
            b.level = b.level.min(rate.burst() * MICRO);
        }
    }

    /// Whether `writer` would be granted a `class` write at `now`. Nothing
    /// is spent: [`Self::take`] on the same clock reading spends it.
    pub fn check(&mut self, now: Mono, writer: &str, class: Class) -> Decision {
        let rate = self.rate;
        self.bucket(now, writer)
            .map_or(Decision::Queued { retry_after_s: 60 }, |b| Self::decide(rate, b, class))
    }

    /// Spend a permit on `writer`'s `class` write at `now`, when it has one.
    pub fn take(&mut self, now: Mono, writer: &str, class: Class) -> Decision {
        let rate = self.rate;
        let Some(b) = self.bucket(now, writer) else {
            return Decision::Queued { retry_after_s: 60 };
        };
        match Self::decide(rate, b, class) {
            Decision::Granted => {
                b.level -= MICRO;
                Decision::Granted
            }
            queued => queued,
        }
    }

    /// The permits `writer` has in hand at `now`, in writes (a fraction of
    /// one rounded down).
    #[must_use]
    pub fn level(&mut self, now: Mono, writer: &str) -> u64 {
        self.bucket(now, writer).map_or(0, |b| b.level / MICRO)
    }

    /// `writer`'s bucket, refilled to `now`; `None` for a new identity once
    /// the map is full.
    fn bucket(&mut self, now: Mono, writer: &str) -> Option<&mut Bucket> {
        if !self.buckets.contains_key(writer) {
            if self.buckets.len() >= MAX_IDENTITIES {
                return None;
            }
            self.buckets.insert(
                writer.to_string(),
                Bucket {
                    level: self.rate.burst() * MICRO,
                    at: now,
                },
            );
        }
        let b = self.buckets.get_mut(writer)?;
        Self::refill(self.rate, b, now);
        Some(b)
    }

    /// Bring `b` up to date at `rate`.
    fn refill(rate: Rate, b: &mut Bucket, now: Mono) {
        let elapsed_ms =
            u64::try_from(now.0.saturating_sub(b.at.0).as_millis()).unwrap_or(u64::MAX);
        let added = div_round(elapsed_ms.saturating_mul(rate.per_hour() * MICRO), MS_PER_HOUR);
        b.level = b.level.saturating_add(added).min(rate.burst() * MICRO);
        b.at = now;
    }

    /// Whether `b` may serve `class` at `rate`.
    fn decide(rate: Rate, b: &Bucket, class: Class) -> Decision {
        let need = MICRO
            + match class {
                Class::Verdict => 0,
                Class::Proposal => floor(rate),
            };
        if b.level >= need {
            return Decision::Granted;
        }
        // Whole seconds until `need` has refilled, rounded up so the answer
        // is never early, and at least one.
        let missing = need - b.level;
        let per_hour = rate.per_hour() * MICRO;
        let retry_ms = (missing * MS_PER_HOUR).div_ceil(per_hour);
        let retry_after_s = retry_ms.div_ceil(1_000).max(1);
        Decision::Queued { retry_after_s }
    }
}

/// `n / d`, to the nearest unit.
fn div_round(n: u64, d: u64) -> u64 {
    (n + d / 2) / d
}

/// The level a proposal leaves for verdicts: the bucket's lower half, in
/// millionths.
fn floor(rate: Rate) -> u64 {
    rate.burst() * MICRO / 2
}

/// A writer identity: 1 to [`MAX_WRITER_LEN`] bytes of letters, digits,
/// `.`, `_` and `-` (an `app-<id>`, a bot's login).
pub fn check_writer(writer: &str) -> Result<(), &'static str> {
    if writer.is_empty() || writer.len() > MAX_WRITER_LEN {
        return Err("writer must be 1 to 64 bytes");
    }
    if !writer
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("writer must be letters, digits, '.', '_' or '-'");
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn at(secs: u64) -> Mono {
        Mono(Duration::from_secs(secs))
    }

    fn granted(b: &mut WriteBudget, now: u64, writer: &str, class: Class) {
        assert_eq!(
            b.take(at(now), writer, class),
            Decision::Granted,
            "{writer} {class:?} at {now}"
        );
    }

    fn queued(b: &mut WriteBudget, now: u64, writer: &str, class: Class, retry_after_s: u64) {
        assert_eq!(
            b.check(at(now), writer, class),
            Decision::Queued { retry_after_s },
            "{writer} {class:?} at {now}"
        );
        assert_eq!(
            b.take(at(now), writer, class),
            Decision::Queued { retry_after_s },
            "a queued take spends nothing: {writer} {class:?} at {now}"
        );
    }

    /// Whatever the store sets, a full bucket plus an hour's refill, and a
    /// full bucket plus a minute's, stay under GitHub's guidance.
    #[test]
    fn no_rate_the_store_can_set_reaches_githubs_ceiling() {
        for per_hour in 1..=MAX_PER_HOUR {
            let rate = Rate::new(per_hour);
            assert!(rate.burst() + rate.per_hour() < CEILING_PER_HOUR, "{per_hour}");
            assert!(
                rate.burst() + rate.per_hour().div_ceil(60) <= CEILING_PER_MINUTE,
                "{per_hour}"
            );
        }
        assert_eq!(Rate::new(MAX_PER_HOUR).burst(), MAX_BURST);
        assert_eq!(Rate::new(1).burst(), MIN_BURST);
    }

    #[test]
    fn the_store_sets_the_rate_and_a_bad_value_never_raises_it() {
        assert_eq!(rate_from_config(None), (Rate::default(), None));
        assert_eq!(rate_from_config(Some(&json!(null))), (Rate::default(), None));
        assert_eq!(rate_from_config(Some(&json!(300))), (Rate::new(300), None));
        let (rate, warning) = rate_from_config(Some(&json!(5_000)));
        assert_eq!(rate.per_hour(), MAX_PER_HOUR);
        assert!(warning.unwrap().contains("500"));
        for raw in [json!(0), json!(-5), json!("300"), json!(2.5)] {
            let (rate, warning) = rate_from_config(Some(&raw));
            assert_eq!(rate, Rate::default(), "{raw}");
            assert!(warning.is_some(), "{raw}");
        }
        assert_eq!(Rate::new(0).per_hour(), 1);
    }

    /// The bucket holds the burst, refills at the rate, and a write past
    /// both is told when the next permit is.
    #[test]
    fn a_writer_spends_the_burst_then_the_refill() {
        let mut b = WriteBudget::new(Rate::new(120));
        let burst = b.rate().burst();
        assert_eq!(burst, 30, "a quarter of an hour's allowance");
        for _ in 0..burst {
            granted(&mut b, 0, "app-1", Class::Verdict);
        }
        queued(&mut b, 0, "app-1", Class::Verdict, 30);
        queued(&mut b, 29, "app-1", Class::Verdict, 1);
        granted(&mut b, 30, "app-1", Class::Verdict);
        // Asking often drifts nothing: the refill is exact to the reading.
        for _ in 0..50 {
            queued(&mut b, 30, "app-1", Class::Verdict, 30);
        }
        granted(&mut b, 60, "app-1", Class::Verdict);
        queued(&mut b, 60, "app-1", Class::Verdict, 30);
        // Long idle: the bucket fills to the burst and no further.
        assert_eq!(b.level(at(3_600), "app-1"), burst);
        for _ in 0..burst {
            granted(&mut b, 3_600, "app-1", Class::Verdict);
        }
        queued(&mut b, 3_600, "app-1", Class::Verdict, 30);
        // Nothing crossed between identities.
        granted(&mut b, 3_600, "app-2", Class::Verdict);
    }

    #[test]
    fn identities_are_bucketed_apart_and_bounded() {
        let mut b = WriteBudget::new(Rate::new(48));
        assert_eq!(b.rate().burst(), 12);
        for _ in 0..12 {
            granted(&mut b, 0, "app-1", Class::Verdict);
        }
        queued(&mut b, 0, "app-1", Class::Verdict, 75);
        granted(&mut b, 0, "app-2", Class::Verdict);
        let mut full = WriteBudget::new(Rate::default());
        for i in 0..MAX_IDENTITIES {
            granted(&mut full, 0, &format!("w-{i}"), Class::Verdict);
        }
        queued(&mut full, 0, "one-too-many", Class::Verdict, 60);
        granted(&mut full, 0, "w-0", Class::Verdict);
        assert!(check_writer("").is_err());
        assert!(check_writer(&"x".repeat(65)).is_err());
        assert!(check_writer("app 1").is_err());
        assert_eq!(check_writer("app-4486636"), Ok(()));
    }

    /// A new rate applies from now, and a bucket keeps what it holds within
    /// the new burst.
    #[test]
    fn a_reloaded_rate_applies_from_now() {
        let mut b = WriteBudget::new(Rate::new(240));
        for _ in 0..55 {
            granted(&mut b, 0, "app-1", Class::Verdict);
        }
        b.set_rate(at(0), Rate::new(48));
        assert_eq!(b.level(at(0), "app-1"), 5, "what it held, under the smaller burst");
        for _ in 0..5 {
            granted(&mut b, 0, "app-1", Class::Verdict);
        }
        queued(&mut b, 0, "app-1", Class::Verdict, 75);
        // One permit refilled at the old rate; the new rate's burst is 60.
        b.set_rate(at(75), Rate::new(240));
        assert_eq!(b.level(at(75), "app-1"), 1);
        granted(&mut b, 75, "app-1", Class::Verdict);
        queued(&mut b, 75, "app-1", Class::Verdict, 15);
        // Full an hour later; a smaller burst clamps what is held.
        b.set_rate(at(75 + 3_600), Rate::new(48));
        assert_eq!(b.level(at(75 + 3_600), "app-1"), 12);
    }

    /// Under contention the proposal queues while the verdict is granted:
    /// proposals draw only the bucket's upper half, verdicts all of it.
    #[test]
    fn a_proposal_queues_while_a_verdict_is_still_granted() {
        let mut b = WriteBudget::new(Rate::new(48));
        // The burst is 12 and the floor 6: six verdicts bring it there.
        for _ in 0..6 {
            granted(&mut b, 0, "app-1", Class::Verdict);
        }
        assert_eq!(b.level(at(0), "app-1"), 6);
        // An Architect proposal: first to wait, until the floor is exceeded.
        queued(&mut b, 0, "app-1", Class::Proposal, 75);
        // A Judge verdict on the same identity at the same instant: granted.
        granted(&mut b, 0, "app-1", Class::Verdict);
        // So are the rest, to the last permit.
        for _ in 0..5 {
            granted(&mut b, 0, "app-1", Class::Verdict);
        }
        // Only now does a verdict wait, and for less time than a proposal.
        queued(&mut b, 0, "app-1", Class::Verdict, 75);
        queued(&mut b, 0, "app-1", Class::Proposal, 525);
        // The refill serves the verdict first: one permit in 75 s, but a
        // proposal needs the floor back, six more.
        granted(&mut b, 75, "app-1", Class::Verdict);
        queued(&mut b, 75, "app-1", Class::Proposal, 525);
        // Left alone, the bucket recovers and proposals flow again.
        granted(&mut b, 75 + 525, "app-1", Class::Proposal);
        // Verdicts draining the bucket keep proposals waiting.
        for _ in 0..6 {
            granted(&mut b, 600, "app-1", Class::Verdict);
        }
        queued(&mut b, 600, "app-1", Class::Proposal, 525);
    }

    /// GitHub in miniature: the writer identity is blocked from content
    /// creation once it passes the per-minute or the per-hour guidance.
    #[derive(Default)]
    struct GitHub {
        sent: Vec<u64>,
        refused: usize,
        blocked: bool,
    }

    impl GitHub {
        fn send(&mut self, at: u64) {
            let minute = self.sent.iter().filter(|&&t| at - t < 60).count();
            let hour = self.sent.iter().filter(|&&t| at - t < 3_600).count();
            if self.blocked
                || minute >= CEILING_PER_MINUTE as usize
                || hour >= CEILING_PER_HOUR as usize
            {
                self.blocked = true;
                self.refused += 1;
            } else {
                self.sent.push(at);
            }
        }
    }

    /// The 2026-12-21 burst hour (2AMLogic/loom#17573): 287 issue comments,
    /// 151 issue creations, 135 PR creations and 25 PR comments, 598 writes,
    /// each kind spread evenly over the hour. Issue creations are proposals;
    /// the rest are verdicts.
    fn burst_hour() -> Vec<(u64, Class)> {
        let mut offered = Vec::new();
        for (n, class) in [
            (287, Class::Verdict),
            (151, Class::Proposal),
            (135, Class::Verdict),
            (25, Class::Verdict),
        ] {
            for i in 0..n {
                offered.push((i * 3_600 / n, class));
            }
        }
        offered.sort();
        offered
    }

    #[test]
    fn the_burst_hour_alone_trips_the_simulated_ceiling() {
        let mut github = GitHub::default();
        for (at, _) in burst_hour() {
            github.send(at);
        }
        assert_eq!(github.sent.len() + github.refused, 598);
        assert!(github.blocked, "the replay can see a block");
    }

    /// Criterion 4 of #17578: the burst hour offered to the budget at its
    /// default rate. Every write lands or waits for a permit, many wait, and
    /// GitHub — which refuses at the ceiling — refuses none.
    #[test]
    fn replaying_the_burst_hour_queues_writes_and_draws_no_refusal() {
        let offered = burst_hour();
        let mut budget = WriteBudget::default();
        let mut github = GitHub::default();
        let mut waiting: Vec<(u64, Class)> = Vec::new();
        let mut queued = 0usize;
        let mut next = 0usize;
        let mut asks = 0usize;
        loop {
            let (time, class) = match (offered.get(next), waiting.first()) {
                (None, None) => break,
                (Some(&(time, class)), None) => {
                    next += 1;
                    (time, class)
                }
                (None, Some(&(time, class))) => {
                    waiting.remove(0);
                    (time, class)
                }
                (Some(&(offered_at, offered_class)), Some(&(waiting_at, waiting_class))) => {
                    if offered_at <= waiting_at {
                        next += 1;
                        (offered_at, offered_class)
                    } else {
                        waiting.remove(0);
                        (waiting_at, waiting_class)
                    }
                }
            };
            asks += 1;
            assert!(asks < 1_000_000, "the replay does not converge");
            match budget.take(at(time), DEFAULT_WRITER, class) {
                Decision::Granted => github.send(time),
                Decision::Queued { retry_after_s } => {
                    queued += 1;
                    let again = time + retry_after_s.max(1);
                    if again <= 3_600 {
                        waiting.push((again, class));
                        waiting.sort();
                    }
                }
            }
        }
        assert!(queued > 0, "writes queued behind the budget");
        assert!(!github.blocked, "GitHub refused {}", github.refused);
        assert_eq!(github.refused, 0);
        assert!(
            github.sent.len() < 598,
            "the budget paces the hour: {} landed, {} still waiting",
            github.sent.len(),
            waiting.len()
        );
        // Nothing past the ceiling was ever offered GitHub in one hour.
        assert!(github.sent.len() <= MAX_BURST as usize + DEFAULT_PER_HOUR as usize);
    }

    /// A quiet hour never waits: a pre-burst hour's thirty writes are all
    /// granted at once.
    #[test]
    fn a_pre_burst_hour_never_queues() {
        let mut b = WriteBudget::default();
        for i in 0..30u64 {
            granted(&mut b, i * 120, DEFAULT_WRITER, Class::Proposal);
        }
    }
}
