//! The captain's content-creation budget per writer identity (#17578, slice 3
//! of #17573; sized and made configurable by #17602).
//!
//! GitHub throttles content creation per actor, and every fleet host writes as
//! the one dispatch App. So eight hosts each writing at an ordinary pace
//! together exceeded the writer's ceiling on 2026-12-21 (about 600
//! content-creating writes in an hour), GitHub blocked the identity, and with
//! it all dispatch (#17575). The budget bounds the fleet's content-creating
//! writes: one asks the captain for a permit, and the captain grants at the
//! rate the fleet store sets ([`Pacing`]).
//!
//! **The rate is the store's, not GitHub's.** Where GitHub's limit sits for
//! this App is unknown, and nothing here measures it: the writes GitHub
//! accepted for the App have not been counted. The sizing rests instead on a
//! replay workload for the busiest ordinary hour of 2026-12-21 (761 spawned
//! steps taken as claims, 313 comment and creation commands, 135 assumed
//! merges), which is an estimate built from proxies and not measured demand.
//! So the budget no longer claims to keep the fleet under a known ceiling:
//! the default is sized above that replay workload ([`DEFAULT_PER_HOUR`]),
//! the store may set any rate up to a sanity bound ([`MAX_PER_HOUR`]) or
//! switch pacing **off** ([`Pacing::Off`]), and the fleet-wide hold
//! ([`super::write_hold`]), which stands whatever the pacing, is what reacts
//! to a real block.
//!
//! A **token bucket per writer identity**, on the injected monotonic clock
//! ([`Mono`]). The bucket holds a burst ([`Rate::burst`]) and refills at the
//! configured rate, so demand above the rate is **queued** — answered
//! [`Decision::Queued`] with `retry_after_s` — and never reaches GitHub. With
//! pacing off nothing is queued: no bucket is consulted, and the hold alone
//! gates.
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

/// GitHub's published guidance for one actor's content-generating requests:
/// at most this many an hour. A **model** for the simulated replay, not a
/// threshold measured for this App: the App's own limit is unspecified, since
/// the writes GitHub accepted for it have not been counted (#17602, #17611).
pub const CEILING_PER_HOUR: u64 = 500;
/// The same published guidance per minute, for the replay's model.
pub const CEILING_PER_MINUTE: u64 = 80;
/// The most the fleet store may set: a sanity bound that catches a typo, not
/// a ceiling derived from GitHub's (unknown for this App).
pub const MAX_PER_HOUR: u64 = 10_000;
/// The rate when the fleet store sets none: thirty a minute, half again the
/// 1,209 writes of the replay workload for the busiest ordinary hour of
/// 2026-12-21 (21:00Z), an estimate from spawn counts, command counts and
/// assumed merges. Sized so the replayed hour's claims, direct writes and
/// merges all grant without a budget queue (see the `busy_hour` replay), not
/// from a known GitHub limit.
pub const DEFAULT_PER_HOUR: u64 = 1_800;
/// The most a bucket holds at once: every roster host can claim several
/// items after a captain roll, and a post-roll spike stays bounded.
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
/// The `fleetDispatch.writeBudgetPerHour` value that switches pacing off.
pub const OFF: &str = "off";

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
    /// every host can claim after a captain roll.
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

/// Whether the budget paces, and at what rate (#17602): the fleet store's
/// setting, as [`pacing_from_config`] reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pacing {
    /// A token bucket per writer identity, refilling at the rate.
    At(Rate),
    /// No bucket is consulted: every write the hold admits is granted, and
    /// nothing is ever queued. The hold ([`super::write_hold`]) stands as
    /// before, and grants keep their ids, so a refusal is still reported.
    Off,
}

impl Default for Pacing {
    fn default() -> Self {
        Self::At(Rate::default())
    }
}

impl From<Rate> for Pacing {
    fn from(rate: Rate) -> Self {
        Self::At(rate)
    }
}

impl Pacing {
    /// The rate, `None` when pacing is off.
    #[must_use]
    pub const fn rate(self) -> Option<Rate> {
        match self {
            Self::At(rate) => Some(rate),
            Self::Off => None,
        }
    }

    /// The pacing for the captain's log and banner.
    #[must_use]
    pub fn describe(self) -> String {
        match self {
            Self::At(rate) => {
                format!("{} content-creating writes/h per writer identity", rate.per_hour())
            }
            Self::Off => "off: unpaced, the fleet-wide hold alone gates writes".to_string(),
        }
    }
}

/// `fleetDispatch.writeBudgetPerHour` from the fleet store's
/// `config.defaults`: [`Pacing::At`] at a positive whole number of writes an
/// hour, or [`Pacing::Off`] for `false` or `"off"`. Absent is the default,
/// silently. Anything else is never taken as it stands — a zero, a negative,
/// a fraction, another string, `true`, or a number over [`MAX_PER_HOUR`]
/// (clamped) — so a malformed value cannot switch the pacing off: it falls to
/// the default, and the second of the pair says so for the captain's log. An
/// explicit `off` is said there too, so the one setting that drops the
/// pacing is never quiet.
pub fn pacing_from_config(raw: Option<&serde_json::Value>) -> (Pacing, Option<String>) {
    const KEY: &str = "fleetDispatch.writeBudgetPerHour";
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return (Pacing::default(), None);
    };
    if raw == &serde_json::Value::Bool(false) || raw.as_str() == Some(OFF) {
        return (
            Pacing::Off,
            Some(format!(
                "{KEY} = {OFF}: the content-creation budget is not pacing; every write the \
                 fleet-wide hold admits is granted, and the hold still applies"
            )),
        );
    }
    match raw.as_u64() {
        Some(n) if n > MAX_PER_HOUR => (
            Pacing::At(Rate::new(n)),
            Some(format!(
                "{KEY} = {n} is over the {MAX_PER_HOUR} an hour the budget may grant; using \
                 {MAX_PER_HOUR}"
            )),
        ),
        Some(n) if n > 0 => (Pacing::At(Rate::new(n)), None),
        _ => (
            Pacing::default(),
            Some(format!(
                "{KEY} = {raw} must be a positive whole number of writes per hour, or `{OFF}` to \
                 disable pacing; using {DEFAULT_PER_HOUR}"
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

/// The budget: a bucket per writer identity, all refilling at one rate, or
/// no buckets at all when pacing is off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteBudget {
    pacing: Pacing,
    buckets: BTreeMap<String, Bucket>,
}

impl Default for WriteBudget {
    fn default() -> Self {
        Self::new(Pacing::default())
    }
}

impl WriteBudget {
    /// An empty budget under `pacing`.
    #[must_use]
    pub fn new(pacing: impl Into<Pacing>) -> Self {
        Self {
            pacing: pacing.into(),
            buckets: BTreeMap::new(),
        }
    }

    /// The configured pacing.
    #[must_use]
    pub const fn pacing(&self) -> Pacing {
        self.pacing
    }

    /// The fleet store's pacing, from `now`. Finite to finite: buckets
    /// refill to now at the old rate, then at the new one, keeping what they
    /// hold within the new burst. Off to finite: nothing was counted while
    /// off, so every bucket starts the new rate full. To off: the buckets
    /// are left as they are and consulted no more.
    pub fn set_pacing(&mut self, now: Mono, pacing: impl Into<Pacing>) {
        let pacing = pacing.into();
        if let (Pacing::At(old), Pacing::At(rate)) = (self.pacing, pacing) {
            for b in self.buckets.values_mut() {
                Self::refill(old, b, now);
            }
            self.pacing = pacing;
            for b in self.buckets.values_mut() {
                b.level = b.level.min(rate.burst() * MICRO);
            }
            return;
        }
        self.pacing = pacing;
        if let Pacing::At(rate) = pacing {
            for b in self.buckets.values_mut() {
                *b = Bucket {
                    level: rate.burst() * MICRO,
                    at: now,
                };
            }
        }
    }

    /// Whether `writer` would be granted a `class` write at `now`. Nothing
    /// is spent: [`Self::take`] on the same clock reading spends it. Always
    /// granted when pacing is off.
    pub fn check(&mut self, now: Mono, writer: &str, class: Class) -> Decision {
        let Pacing::At(rate) = self.pacing else {
            return Decision::Granted;
        };
        self.bucket(now, writer, rate)
            .map_or(Decision::Queued { retry_after_s: 60 }, |b| Self::decide(rate, b, class))
    }

    /// Spend a permit on `writer`'s `class` write at `now`, when it has one.
    /// Granted, spending nothing, when pacing is off.
    pub fn take(&mut self, now: Mono, writer: &str, class: Class) -> Decision {
        let Pacing::At(rate) = self.pacing else {
            return Decision::Granted;
        };
        let Some(b) = self.bucket(now, writer, rate) else {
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
    /// one rounded down); `None` when pacing is off.
    #[must_use]
    pub fn level(&mut self, now: Mono, writer: &str) -> Option<u64> {
        let rate = self.pacing.rate()?;
        self.bucket(now, writer, rate).map(|b| b.level / MICRO)
    }

    /// `writer`'s bucket, refilled to `now`; `None` for a new identity once
    /// the map is full.
    fn bucket(&mut self, now: Mono, writer: &str, rate: Rate) -> Option<&mut Bucket> {
        if !self.buckets.contains_key(writer) {
            if self.buckets.len() >= MAX_IDENTITIES {
                return None;
            }
            self.buckets.insert(
                writer.to_string(),
                Bucket {
                    level: rate.burst() * MICRO,
                    at: now,
                },
            );
        }
        let b = self.buckets.get_mut(writer)?;
        Self::refill(rate, b, now);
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

    /// Every rate the store can set is honoured as set, within the bound,
    /// and the bound keeps the refill's arithmetic exact.
    #[test]
    fn every_rate_the_store_can_set_is_honoured_within_the_bound() {
        for per_hour in [1, 240, 400, 1_209, DEFAULT_PER_HOUR, 5_000, MAX_PER_HOUR] {
            assert_eq!(Rate::new(per_hour).per_hour(), per_hour, "{per_hour}");
            let burst = Rate::new(per_hour).burst();
            assert!((MIN_BURST..=MAX_BURST).contains(&burst), "{per_hour}");
        }
        assert_eq!(Rate::new(MAX_PER_HOUR + 1).per_hour(), MAX_PER_HOUR);
        assert_eq!(Rate::new(0).per_hour(), 1);
        assert_eq!(Rate::default().per_hour(), DEFAULT_PER_HOUR);
        assert_eq!(Rate::default().burst(), MAX_BURST);
        assert_eq!(Rate::new(1).burst(), MIN_BURST);
        // The wait's arithmetic holds at both ends of the range: the longest
        // wait the slowest rate can name (a proposal needing the floor back,
        // seven permits at one an hour) and the shortest at the bound.
        let mut b = WriteBudget::new(Rate::new(1));
        for _ in 0..MIN_BURST {
            granted(&mut b, 0, DEFAULT_WRITER, Class::Verdict);
        }
        queued(&mut b, 0, DEFAULT_WRITER, Class::Proposal, 7 * 3_600);
        let mut b = WriteBudget::new(Rate::new(MAX_PER_HOUR));
        for _ in 0..MAX_BURST {
            granted(&mut b, 0, DEFAULT_WRITER, Class::Verdict);
        }
        queued(&mut b, 0, DEFAULT_WRITER, Class::Verdict, 1);
        // A full bucket plus an hour's refill at the old cap was 460; the
        // default alone is past the busiest ordinary hour's replay workload.
        assert!(DEFAULT_PER_HOUR + Rate::default().burst() > 1_209);
    }

    #[test]
    fn the_store_sets_the_pacing_and_a_bad_value_never_disables_it() {
        assert_eq!(pacing_from_config(None), (Pacing::default(), None));
        assert_eq!(pacing_from_config(Some(&json!(null))), (Pacing::default(), None));
        assert_eq!(pacing_from_config(Some(&json!(300))), (Rate::new(300).into(), None));
        // Above the old 400 cap, up to the bound: the store's number.
        assert_eq!(pacing_from_config(Some(&json!(1_200))), (Rate::new(1_200).into(), None));
        assert_eq!(
            pacing_from_config(Some(&json!(MAX_PER_HOUR))),
            (Rate::new(MAX_PER_HOUR).into(), None)
        );
        let (pacing, warning) = pacing_from_config(Some(&json!(50_000)));
        assert_eq!(pacing, Rate::new(MAX_PER_HOUR).into());
        assert!(warning.unwrap().contains("10000"));
        // Explicitly off, and said so for the log.
        for raw in [json!(false), json!("off")] {
            let (pacing, notice) = pacing_from_config(Some(&raw));
            assert_eq!(pacing, Pacing::Off, "{raw}");
            assert!(notice.unwrap().contains("off"), "{raw}");
        }
        // Nothing else switches it off: the default, and a warning.
        for raw in [
            json!(0),
            json!(-5),
            json!("300"),
            json!(2.5),
            json!(true),
            json!("OFF"),
            json!("disabled"),
            json!([]),
        ] {
            let (pacing, warning) = pacing_from_config(Some(&raw));
            assert_eq!(pacing, Pacing::default(), "{raw}");
            assert!(warning.is_some(), "{raw}");
        }
    }

    /// The bucket holds the burst, refills at the rate, and a write past
    /// both is told when the next permit is.
    #[test]
    fn a_writer_spends_the_burst_then_the_refill() {
        let rate = Rate::new(120);
        let mut b = WriteBudget::new(rate);
        let burst = rate.burst();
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
        assert_eq!(b.level(at(3_600), "app-1"), Some(burst));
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
        assert_eq!(Rate::new(48).burst(), 12);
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
        b.set_pacing(at(0), Rate::new(48));
        assert_eq!(b.level(at(0), "app-1"), Some(5), "what it held, under the smaller burst");
        for _ in 0..5 {
            granted(&mut b, 0, "app-1", Class::Verdict);
        }
        queued(&mut b, 0, "app-1", Class::Verdict, 75);
        // One permit refilled at the old rate; the new rate's burst is 60.
        b.set_pacing(at(75), Rate::new(240));
        assert_eq!(b.level(at(75), "app-1"), Some(1));
        granted(&mut b, 75, "app-1", Class::Verdict);
        queued(&mut b, 75, "app-1", Class::Verdict, 15);
        // Full an hour later; a smaller burst clamps what is held.
        b.set_pacing(at(75 + 3_600), Rate::new(48));
        assert_eq!(b.level(at(75 + 3_600), "app-1"), Some(12));
    }

    /// With pacing off every write is granted and nothing is counted; a
    /// finite rate resumes with every bucket full at it, and off again
    /// mid-contention lets what queued flow.
    #[test]
    fn pacing_off_grants_every_write_and_a_finite_rate_resumes_full() {
        let mut b = WriteBudget::new(Pacing::Off);
        assert_eq!(b.pacing(), Pacing::Off);
        for i in 0..10_000u64 {
            granted(&mut b, i * 3_600 / 10_000, DEFAULT_WRITER, Class::Proposal);
        }
        assert_eq!(b.level(at(3_600), DEFAULT_WRITER), None, "nothing is counted");
        assert!(b.buckets.is_empty(), "and no bucket was opened");
        // Re-enabled at a rate: the bucket starts the rate full.
        b.set_pacing(at(3_600), Rate::new(48));
        assert_eq!(b.level(at(3_600), DEFAULT_WRITER), Some(12));
        for _ in 0..6 {
            granted(&mut b, 3_600, DEFAULT_WRITER, Class::Verdict);
        }
        queued(&mut b, 3_600, DEFAULT_WRITER, Class::Proposal, 75);
        granted(&mut b, 3_600, DEFAULT_WRITER, Class::Verdict);
        b.set_pacing(at(3_600), Pacing::Off);
        assert_eq!(b.check(at(3_600), DEFAULT_WRITER, Class::Proposal), Decision::Granted);
        granted(&mut b, 3_600, DEFAULT_WRITER, Class::Proposal);
        assert_eq!(b.level(at(3_600), DEFAULT_WRITER), None);
        // Finite again from off: full at the new rate, whatever was held.
        b.set_pacing(at(3_600), Rate::new(48));
        assert_eq!(b.level(at(3_600), DEFAULT_WRITER), Some(12));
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
        assert_eq!(b.level(at(0), "app-1"), Some(6));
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

    /// A quiet hour never waits: a pre-burst hour's thirty writes are all
    /// granted at once.
    #[test]
    fn a_pre_burst_hour_never_queues() {
        let mut b = WriteBudget::default();
        for i in 0..30u64 {
            granted(&mut b, i * 120, DEFAULT_WRITER, Class::Proposal);
        }
    }

    // ---- the simulated replay ---------------------------------------------

    /// GitHub in miniature: the writer identity is blocked from content
    /// creation once it passes a per-minute or a per-hour count. The counts
    /// are a model — [`Self::guidance`] is GitHub's published figure for one
    /// actor, not a limit observed for this App (#17602) — and do not
    /// establish the real threshold, which is unspecified.
    #[derive(Default)]
    struct GitHub {
        per_minute: u64,
        per_hour: u64,
        sent: Vec<u64>,
        refused: usize,
        blocked: bool,
    }

    impl GitHub {
        /// The published guidance: 80 a minute, 500 an hour.
        fn guidance() -> Self {
            Self {
                per_minute: CEILING_PER_MINUTE,
                per_hour: CEILING_PER_HOUR,
                ..Self::default()
            }
        }

        /// A forge that never refuses: the budget is what is under test.
        fn unbounded() -> Self {
            Self {
                per_minute: u64::MAX,
                per_hour: u64::MAX,
                ..Self::default()
            }
        }

        fn send(&mut self, at: u64) {
            let minute = self.sent.iter().filter(|&&t| at - t < 60).count();
            let hour = self.sent.iter().filter(|&&t| at - t < 3_600).count();
            if self.blocked || minute >= self.per_minute as usize || hour >= self.per_hour as usize
            {
                self.blocked = true;
                self.refused += 1;
            } else {
                self.sent.push(at);
            }
        }
    }

    /// `n` writes of `class`, spread evenly over the hour from its first
    /// second (only hourly counts survive, so even spread is the assumption).
    fn spread(n: u64, class: Class, offered: &mut Vec<(u64, Class)>) {
        for i in 0..n {
            offered.push((i * 3_600 / n, class));
        }
    }

    /// The 2026-12-21 burst hour (2AMLogic/loom#17573): 287 issue comments,
    /// 151 issue creations, 135 PR creations and 25 PR comments, 598 writes.
    /// Issue creations are proposals; the rest are verdicts.
    fn burst_hour() -> Vec<(u64, Class)> {
        let mut offered = Vec::new();
        for (n, class) in [
            (287, Class::Verdict),
            (151, Class::Proposal),
            (135, Class::Verdict),
            (25, Class::Verdict),
        ] {
            spread(n, class, &mut offered);
        }
        offered.sort_unstable();
        offered
    }

    /// The burst hour as the budget sees it: its 761 spawned steps, each
    /// taken as a fresh claim (a verdict), and its merges, assumed to be one
    /// for each of its 135 PR creations. 1,494 writes.
    fn burst_hour_with_claims() -> Vec<(u64, Class)> {
        let mut offered = burst_hour();
        spread(761, Class::Verdict, &mut offered);
        spread(135, Class::Verdict, &mut offered);
        offered.sort_unstable();
        offered
    }

    /// The replay workload for the 2026-12-21 21:00Z hour (#17602), the
    /// busiest ordinary hour in the telemetry's hourly counts. It is an
    /// estimate built from proxies: not a count of the writes GitHub
    /// accepted for the App, and not a bound on them. Each kind is spread
    /// evenly:
    ///
    /// - 761 steps spawned, each taken as a fresh claim whose lease comment
    ///   is one `verdict` write (a spawn that renewed a live lease took no
    ///   permit);
    /// - the 313 comment and creation command invocations counted, split in
    ///   the burst hour's proportions — 150 issue comments, 71 PR creations
    ///   and 13 PR comments as verdicts, 79 issue creations as proposals
    ///   (the split is an assumption, and an invocation that was
    ///   Worker-routed asked for nothing);
    /// - 135 merges, an assumption borrowed from the burst hour's PR
    ///   creations: another hour's PR count does not bound this hour's
    ///   merges, and none of them are in the table.
    ///
    /// 1,209 writes: 1,130 verdicts and 79 proposals.
    fn busy_hour() -> Vec<(u64, Class)> {
        let mut offered = Vec::new();
        for (n, class) in [
            (761, Class::Verdict),
            (150, Class::Verdict),
            (79, Class::Proposal),
            (71, Class::Verdict),
            (13, Class::Verdict),
            (135, Class::Verdict),
        ] {
            spread(n, class, &mut offered);
        }
        offered.sort_unstable();
        offered
    }

    /// What one replay of an hour's writes came to.
    #[derive(Debug, Default, PartialEq, Eq)]
    struct Replay {
        verdicts: usize,
        proposals: usize,
        /// Answers of `write_queued` from the budget.
        queued: usize,
        /// Writes not granted before the hour ended.
        deferred: usize,
        /// Writes the simulated GitHub refused.
        refused: usize,
    }

    impl Replay {
        fn granted(&self) -> usize {
            self.verdicts + self.proposals
        }
    }

    /// Offer `offered` (sorted by time) to `budget` over one hour: a granted
    /// write is sent to `github`; a queued one asks again when the budget
    /// said, until the hour is over. Every write is granted within the hour
    /// or counted deferred.
    fn replay(offered: &[(u64, Class)], budget: &mut WriteBudget, github: &mut GitHub) -> Replay {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;
        let mut waiting: BinaryHeap<Reverse<(u64, Class)>> = BinaryHeap::new();
        let mut next = 0usize;
        let mut out = Replay::default();
        let mut asks = 0usize;
        loop {
            let (time, class) = match (offered.get(next).copied(), waiting.peek().map(|r| r.0)) {
                (None, None) => break,
                (Some(w), None) => {
                    next += 1;
                    w
                }
                (None, Some(w)) => {
                    waiting.pop();
                    w
                }
                (Some((offered_at, offered_class)), Some((waiting_at, waiting_class))) => {
                    if offered_at <= waiting_at {
                        next += 1;
                        (offered_at, offered_class)
                    } else {
                        waiting.pop();
                        (waiting_at, waiting_class)
                    }
                }
            };
            asks += 1;
            assert!(asks < 1_000_000, "the replay does not converge");
            match budget.take(at(time), DEFAULT_WRITER, class) {
                Decision::Granted => {
                    match class {
                        Class::Verdict => out.verdicts += 1,
                        Class::Proposal => out.proposals += 1,
                    }
                    github.send(time);
                }
                Decision::Queued { retry_after_s } => {
                    out.queued += 1;
                    let again = time + retry_after_s.max(1);
                    if again <= 3_600 {
                        waiting.push(Reverse((again, class)));
                    }
                }
            }
        }
        out.deferred = offered.len() - out.granted();
        out.refused = github.refused;
        out
    }

    #[test]
    fn the_burst_hour_alone_trips_the_simulated_ceiling() {
        let mut github = GitHub::guidance();
        for (at, _) in burst_hour() {
            github.send(at);
        }
        assert_eq!(github.sent.len() + github.refused, 598);
        assert!(github.blocked, "the replay can see a block");
    }

    /// Criterion 2 of #17602: the busiest ordinary hour's replay workload,
    /// claims and merges included, at the default. No hold stands, and the
    /// budget grants every write: no `write_queued`, no deferral, by either
    /// class.
    #[test]
    fn replaying_the_busy_hour_at_the_default_grants_every_write() {
        let offered = busy_hour();
        assert_eq!(offered.len(), 1_209);
        let mut budget = WriteBudget::default();
        let out = replay(&offered, &mut budget, &mut GitHub::unbounded());
        assert_eq!((out.verdicts, out.proposals), (1_130, 79), "every write granted, by class");
        assert_eq!((out.queued, out.deferred, out.refused), (0, 0, 0));
    }

    /// The same workload at the old default and the old cap cannot be
    /// served: a full bucket plus an hour's refill is 300 permits at 240 and
    /// 460 at 400, and the rest of its 1,209 writes wait past the hour's end.
    #[test]
    fn the_old_default_and_cap_cannot_serve_the_busy_hour() {
        let offered = busy_hour();
        for (rate, most_served) in [(Rate::new(240), 300usize), (Rate::new(400), 460)] {
            assert_eq!(rate.burst() + rate.per_hour(), most_served as u64);
            let mut budget = WriteBudget::new(rate);
            let out = replay(&offered, &mut budget, &mut GitHub::unbounded());
            assert!(
                out.granted() <= most_served && out.granted() >= most_served - 1,
                "{rate:?} an hour: {} granted",
                out.granted()
            );
            assert!(out.queued > 0, "{rate:?}: the budget refused asks");
            assert!(
                out.deferred >= 1_209 - most_served,
                "{rate:?} an hour: {} deferred",
                out.deferred
            );
            assert!(
                out.verdicts < 1_130,
                "{rate:?}: claims and verdicts waited, not only proposals"
            );
        }
    }

    /// Sized under a known ceiling, the budget still paces: the burst hour
    /// with its claims, offered at the old cap against the published-guidance
    /// model, lands or waits and draws no refusal. The model is a model —
    /// the same hour at the default, which is above it, is not paced, and
    /// the hold is what answers a real block.
    #[test]
    fn a_budget_under_the_model_paces_the_burst_hour_with_its_claims() {
        let offered = burst_hour_with_claims();
        assert_eq!(offered.len(), 1_494);
        let mut budget = WriteBudget::new(Rate::new(400));
        let out = replay(&offered, &mut budget, &mut GitHub::guidance());
        assert!(out.queued > 0, "writes queued behind the budget");
        assert_eq!(out.refused, 0, "GitHub refused nothing");
        assert!(out.granted() <= 460, "a full bucket plus an hour's refill: {}", out.granted());
        assert!(out.deferred >= 1_494 - 460);
        // At the default the same hour is not paced, and the model refuses:
        // the default is sized from the replay workload, not under the
        // published figure, and whether that figure holds for this App is
        // unspecified.
        let mut budget = WriteBudget::default();
        let out = replay(&offered, &mut budget, &mut GitHub::guidance());
        assert_eq!((out.queued, out.deferred), (0, 0));
        assert_eq!(out.refused, 1_494 - CEILING_PER_HOUR as usize);
    }
}
