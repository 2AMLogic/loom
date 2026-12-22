//! Captain-owned burst intervals (#17557): a time-boxed fleet config overlay
//! that is switched on at runtime and ends on its own.
//!
//! The fleet store says **what a burst is** ([`crate::fleet_store::burst`]:
//! the overlay, the default and the longest length). The host named
//! `fleet.captain` ([`crate::fleet_captain`]) owns **whether one is running**:
//! since when, until when, who asked and why. Starting or stopping a burst is
//! therefore never a store commit and never rewrites a rendered config tier.
//!
//! # One append-only history is the state
//!
//! [`Ledger`] keeps one file, `history.jsonl`, under
//! `<loom dir>/fleet-burst/<OWNER>/<REPO>` on the captain host ([`ledger_dir`];
//! keyed by the fleet store, so every workspace of one fleet on that host
//! shares one interval). Each line is one [`Record`]: a start, an extension,
//! a manual stop, an expiry or a refusal. Nothing is ever rewritten.
//!
//! There is no second "current state" file to drift from it. The state at an
//! instant is a pure function of the history and the clock ([`Status`]): the
//! latest started interval is active while it has no end record **and**
//! `now < until`. So a burst is over at its deadline whether or not anything
//! ran at that moment, a new process reads the same answer as the one before
//! it, and an interval that has an end record can never become active again.
//!
//! The expiry **record** is bookkeeping, written once by whichever captain
//! process next looks at the ledger at or after the deadline: before
//! appending, the writer takes the ledger lock and re-reads, so two readers
//! (or a reader after a restart) cannot both record the same interval's end.
//!
//! # Bounds
//!
//! - `on` with no active interval starts one of the requested length (the
//!   store's default when none is given), refused beyond the store's maximum.
//! - `on` over an active interval asks for it to end that long **from now**.
//!   It is an extension only when that is later than the current deadline;
//!   the interval keeps its original start, and its whole length, start to
//!   new deadline, is held to the same maximum. A request that would not move
//!   the deadline later, or would pass the maximum, is refused and the
//!   deadline stands. Repeating a request therefore never stacks time.
//! - `off` ends the active interval. With none active it changes nothing.
//!
//! Every request the ledger decides is recorded, refusals included.
//!
//! # A damaged history
//!
//! A line that does not parse (a write cut short by a crash) is skipped with
//! a warning, and the next append starts on a fresh line. Skipping can only
//! shorten what the history claims: a deadline comes from a start or an
//! extension record that did parse, so no damage keeps a burst running past
//! a deadline the captain accepted.
//!
//! # The calendar (#17559)
//!
//! When the store's definition carries a `schedule`
//! ([`Definition::schedule`]) the captain also starts bursts on its own:
//! [`scheduler`] evaluates the calendar on each of its sweeps and calls
//! [`Ledger::schedule`] for every occurrence that has fallen due. The
//! occurrence's identity, the instant it was scheduled to start, is what
//! keeps the decision singular: a record carrying it, a start, a skip or a
//! refusal, settles that occurrence for good, in this process and after a
//! restart, so nothing can decide it twice.
//!
//! A scheduled start is an interval like any other. `burst off` ends it and
//! the occurrence stays settled; `burst on` over it extends it to the later
//! deadline and the scheduler never brings it back to the calendar's end. A
//! manual interval already running at the occurrence is left exactly as it
//! is: the occurrence is skipped (`Skip::BurstActive`), never layered on top.
//! One that is not run is recorded as a [`Event::Skipped`] or a
//! [`Event::Refused`] with its [`Record::occurrence`], so the operator can
//! read why a week passed without a burst.

pub mod overlay;
pub mod publish;
pub mod scheduler;
pub mod telemetry;

use std::collections::BTreeSet;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, DurationRound as _, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::fleet_store::burst::{self as definition, Definition, Gate, Schedule, Weekly};
use crate::fleet_store::fetch;
use crate::fleet_store::StoreLocation;
use crate::fs_util::FileLock;
use crate::tokens_pool::ranking_weekly::PoolObservation;

/// The history file under a ledger's directory.
pub const HISTORY_FILE: &str = "history.jsonl";
const LOCK_FILE: &str = "history.lock";

/// [`Record::source`] of a request an operator typed.
pub const SOURCE_MANUAL: &str = "manual";
/// [`Record::source`] and [`Record::by`] of an expiry: nobody asked for it.
pub const SOURCE_DEADLINE: &str = "deadline";
/// [`Record::source`] of a scheduled occurrence's decision (#17559).
pub const SOURCE_SCHEDULE: &str = "schedule";
const EXPIRY_ACTOR: &str = "captain";
const EXPIRY_REASON: &str = "deadline reached";
/// [`Record::by`] of a scheduled occurrence's decision: the captain itself.
const SCHEDULE_ACTOR: &str = "captain";

/// Longest accepted `by`, in characters.
pub const MAX_ACTOR_CHARS: usize = 100;
/// Longest accepted `reason`, in characters.
pub const MAX_REASON_CHARS: usize = 500;

/// Where the captain keeps the ledger of the fleet whose store is `store`:
/// `<loom_dir>/fleet-burst/<OWNER>/<REPO>`.
///
/// # Errors
/// `store` does not name a plain `OWNER/REPO`.
pub fn ledger_dir(loom_dir: &Path, store: &StoreLocation) -> io::Result<PathBuf> {
    let plain = |part: &str| !part.is_empty() && part != "." && part != ".." && !part.contains('/');
    match store.repo.split_once('/') {
        Some((owner, repo)) if plain(owner) && plain(repo) => {
            Ok(loom_dir.join("fleet-burst").join(owner).join(repo))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the fleet store is not a plain OWNER/REPO",
        )),
    }
}

/// What one history line records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// An interval began.
    Started,
    /// The active interval's deadline moved later.
    Extended,
    /// The active interval was ended by a request.
    Stopped,
    /// The active interval reached its deadline.
    Expired,
    /// A request was refused; nothing changed.
    Refused,
    /// A scheduled occurrence was not run, by the calendar's own rules or
    /// its gate; nothing changed (#17559).
    Skipped,
    /// A kind this version does not know (written by a later one). Ignored.
    #[serde(other)]
    Unknown,
}

impl Event {
    /// The stable token (`started`, `extended`, …).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Extended => "extended",
            Self::Stopped => "stopped",
            Self::Expired => "expired",
            Self::Refused => "refused",
            Self::Skipped => "skipped",
            Self::Unknown => "unknown",
        }
    }
}

/// Why a scheduled occurrence was not run (#17559). Each is a recorded
/// [`Event::Skipped`]: the calendar working as the store wrote it, not a
/// failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Skip {
    /// The captain first reached the occurrence after its window had ended.
    WindowMissed,
    /// A burst was already running (manual, or another occurrence's).
    BurstActive,
    /// A burst ended within the schedule's cooldown before it.
    Cooldown,
    /// The gate found no weekly observation of the pool.
    NoObservation,
    /// The observation was older than the gate allows.
    StaleObservation,
    /// A weighed account has no weekly reading.
    MissingReading,
    /// A reading's 7-day reset is unknown or has passed, where one is required.
    WeeklyReset,
    /// A weighed account's utilisation is not below the threshold.
    Utilization,
    /// A reason this version does not know.
    #[serde(other)]
    Unknown,
}

impl Skip {
    /// The stable token (`window_missed`, …).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WindowMissed => "window_missed",
            Self::BurstActive => "burst_active",
            Self::Cooldown => "cooldown",
            Self::NoObservation => "no_observation",
            Self::StaleObservation => "stale_observation",
            Self::MissingReading => "missing_reading",
            Self::WeeklyReset => "weekly_reset",
            Self::Utilization => "utilization",
            Self::Unknown => "unknown",
        }
    }
}

/// Why a request was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// This host is not the fleet captain. Never in a ledger: the refusing
    /// host does not own one.
    NotCaptain,
    /// No fleet captain is configured. Never in a ledger.
    NoCaptain,
    /// The store defines no burst.
    NoDefinition,
    /// The store's burst definition is malformed.
    InvalidDefinition,
    /// The requested length is not above zero.
    InvalidLength,
    /// The interval would be longer than the store's maximum.
    OverMaximum,
    /// The request would not move an active interval's deadline later.
    NotLater,
    /// A reason this version does not know.
    #[serde(other)]
    Unknown,
}

impl Refusal {
    /// The stable token (`over_maximum`, …).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotCaptain => "not_captain",
            Self::NoCaptain => "no_captain",
            Self::NoDefinition => "no_definition",
            Self::InvalidDefinition => "invalid_definition",
            Self::InvalidLength => "invalid_length",
            Self::OverMaximum => "over_maximum",
            Self::NotLater => "not_later",
            Self::Unknown => "unknown",
        }
    }
}

/// One line of the history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The record's place in the ledger, from 1.
    pub seq: u64,
    pub event: Event,
    /// When it took effect. For an expiry this is the deadline, whenever the
    /// captain came to write it down ([`Self::recorded_at`]).
    pub at: DateTime<Utc>,
    /// Who asked.
    pub by: String,
    /// Through what: [`SOURCE_MANUAL`], or [`SOURCE_DEADLINE`] for an expiry.
    pub source: String,
    /// Why, in the requester's words; a fixed phrase for an expiry.
    pub reason: String,
    /// The interval it concerns. Absent on a refusal with none active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<String>,
    /// That interval's start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    /// That interval's deadline once this record is applied. On a refusal it
    /// is the deadline that stands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<DateTime<Utc>>,
    /// The deadline an extension replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_until: Option<DateTime<Utc>>,
    /// The length a start, an extension or a refused request asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_seconds: Option<i64>,
    /// Why a refused request was refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<Refusal>,
    /// When an expiry was written down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<DateTime<Utc>>,
    /// The scheduled occurrence a record decides, started or concerned: the
    /// instant it was scheduled to start, UTC (#17559). One record per
    /// occurrence, whatever it came to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<String>,
    /// On [`Event::Skipped`]: why the occurrence was not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip: Option<Skip>,
}

/// Who is asking, through what, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    by: String,
    source: String,
    reason: String,
}

impl Request {
    /// A request by `by` through `source`, for `reason`. Each is trimmed.
    ///
    /// # Errors
    /// `by` or `reason` is empty, spans lines (any control character) or is
    /// longer than [`MAX_ACTOR_CHARS`] / [`MAX_REASON_CHARS`]: both are shown
    /// on one line of `burst status` and kept in the history as given.
    pub fn new(by: &str, source: &str, reason: &str) -> Result<Self, String> {
        Ok(Self {
            by: one_line("by", by, MAX_ACTOR_CHARS)?,
            source: one_line("source", source, MAX_ACTOR_CHARS)?,
            reason: one_line("reason", reason, MAX_REASON_CHARS)?,
        })
    }
}

fn one_line(what: &str, value: &str, max: usize) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err(format!("{what} must not be empty"));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("{what} must be one line of plain text"));
    }
    if value.chars().count() > max {
        return Err(format!("{what} must be at most {max} characters"));
    }
    Ok(value.to_string())
}

/// How an interval ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EndCause {
    /// A request ended it.
    Stopped,
    /// It reached its deadline.
    Expired,
}

impl EndCause {
    /// The stable token.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Expired => "expired",
        }
    }
}

/// The end of an interval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct End {
    pub at: DateTime<Utc>,
    pub cause: EndCause,
    pub by: String,
    pub source: String,
    pub reason: String,
}

/// One accepted extension of an interval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Extension {
    pub at: DateTime<Utc>,
    pub by: String,
    pub source: String,
    pub reason: String,
    pub previous_until: DateTime<Utc>,
    pub until: DateTime<Utc>,
}

/// One burst interval, as the history describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Interval {
    pub id: String,
    pub started_at: DateTime<Utc>,
    /// The absolute deadline: the interval is over at this instant.
    pub until: DateTime<Utc>,
    /// Who started it, through what, and why.
    pub by: String,
    pub source: String,
    pub reason: String,
    pub extensions: Vec<Extension>,
    /// Its end record; `None` while it has none.
    pub ended: Option<End>,
    /// The scheduled occurrence that started it, for one the calendar did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<String>,
}

impl Interval {
    /// Whether the interval is in force at `now`: no end record, and the
    /// deadline not yet reached. At exactly `until` it is over.
    #[must_use]
    pub fn active_at(&self, now: DateTime<Utc>) -> bool {
        self.ended.is_none() && now < self.until
    }
}

/// The burst state at one instant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    pub active: bool,
    /// The interval in force, when [`Self::active`].
    pub interval: Option<Interval>,
    /// The most recent interval, when none is in force.
    pub last_ended: Option<Interval>,
}

/// What a request came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A new interval began.
    Started,
    /// The active interval's deadline moved later, from `previous_until`.
    Extended { previous_until: DateTime<Utc> },
    /// The active interval was ended.
    Stopped,
    /// `off` with no active interval: nothing to end, nothing recorded.
    NotActive,
    /// Refused; nothing changed.
    Refused(Refusal),
    /// A scheduled occurrence was not run; nothing changed.
    Skipped(Skip),
}

/// A decided request: what it came to, the state after it, and the records
/// it appended (an expiry it found unrecorded comes first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub outcome: Outcome,
    pub status: Status,
    pub recorded: Vec<Record>,
}

/// One read of the state, and the expiry record the read appended, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observed {
    pub status: Status,
    pub recorded: Vec<Record>,
}

/// The history replayed: the latest interval, and how many records and
/// intervals there have been.
#[derive(Debug, Default)]
struct State {
    latest: Option<Interval>,
    intervals: u64,
    records: u64,
}

impl State {
    fn replay(records: &[Record]) -> Self {
        let mut state = Self::default();
        for record in records {
            state.records = state.records.max(record.seq);
            state.apply(record);
        }
        state
    }

    fn apply(&mut self, record: &Record) {
        let open = self
            .latest
            .as_mut()
            .filter(|i| i.ended.is_none() && record.interval.as_deref() == Some(i.id.as_str()));
        match (record.event, open) {
            (Event::Started, _) => {
                let (Some(id), Some(until)) = (&record.interval, record.until) else {
                    log::warn!(
                        "fleet burst: start record {} names no interval; skipped",
                        record.seq
                    );
                    return;
                };
                self.intervals += 1;
                self.latest = Some(Interval {
                    id: id.clone(),
                    started_at: record.started_at.unwrap_or(record.at),
                    until,
                    by: record.by.clone(),
                    source: record.source.clone(),
                    reason: record.reason.clone(),
                    extensions: Vec::new(),
                    ended: None,
                    occurrence: record.occurrence.clone(),
                });
            }
            (Event::Extended, Some(interval)) => {
                let Some(until) = record.until else {
                    return;
                };
                interval.extensions.push(Extension {
                    at: record.at,
                    by: record.by.clone(),
                    source: record.source.clone(),
                    reason: record.reason.clone(),
                    previous_until: interval.until,
                    until,
                });
                interval.until = until;
            }
            (Event::Stopped | Event::Expired, Some(interval)) => {
                interval.ended = Some(End {
                    at: record.at,
                    cause: if record.event == Event::Stopped {
                        EndCause::Stopped
                    } else {
                        EndCause::Expired
                    },
                    by: record.by.clone(),
                    source: record.source.clone(),
                    reason: record.reason.clone(),
                });
            }
            // A refusal changes nothing; a record for an interval that is not
            // the open one (or of an unknown kind) has nothing to apply to.
            _ => {}
        }
    }

    fn status(&self, now: DateTime<Utc>) -> Status {
        match &self.latest {
            Some(interval) if interval.active_at(now) => Status {
                active: true,
                interval: Some(interval.clone()),
                last_ended: None,
            },
            latest => Status {
                active: false,
                interval: None,
                last_ended: latest.clone(),
            },
        }
    }

    /// The latest interval when its deadline has passed with no end record.
    fn lapsed(&self, now: DateTime<Utc>) -> Option<&Interval> {
        self.latest
            .as_ref()
            .filter(|i| i.ended.is_none() && now >= i.until)
    }

    fn active(&self, now: DateTime<Utc>) -> Option<&Interval> {
        self.latest.as_ref().filter(|i| i.active_at(now))
    }
}

/// The captain's burst ledger for one fleet. Cheap to build; every call reads
/// the history afresh, so any number of processes may hold one.
#[derive(Debug, Clone)]
pub struct Ledger {
    dir: PathBuf,
}

impl Ledger {
    /// The ledger kept in `dir` ([`ledger_dir`]). Nothing is created until a
    /// record is written.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The history file.
    #[must_use]
    pub fn history_path(&self) -> PathBuf {
        self.dir.join(HISTORY_FILE)
    }

    /// Every readable record, oldest first. Empty when nothing was ever
    /// recorded.
    ///
    /// # Errors
    /// The history exists and cannot be read.
    pub fn history(&self) -> io::Result<Vec<Record>> {
        let text = match std::fs::read_to_string(self.history_path()) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        Ok(text
            .lines()
            .enumerate()
            .filter(|(_, line)| !line.trim().is_empty())
            .filter_map(|(n, line)| match serde_json::from_str::<Record>(line) {
                Ok(record) => Some(record),
                Err(e) => {
                    log::warn!(
                        "fleet burst: {} line {} is unreadable and was skipped: {e}",
                        self.history_path().display(),
                        n + 1
                    );
                    None
                }
            })
            .collect())
    }

    /// The state at `now`. If the latest interval's deadline has passed and
    /// its end is not yet in the history, this records the expiry, once.
    ///
    /// # Errors
    /// The history cannot be read, or the expiry cannot be written.
    pub fn status(&self, now: DateTime<Utc>) -> io::Result<Observed> {
        // The common read takes no lock and writes nothing.
        let state = State::replay(&self.history()?);
        if state.lapsed(now).is_none() {
            return Ok(Observed {
                status: state.status(now),
                recorded: Vec::new(),
            });
        }
        let _lock = self.lock()?;
        let (records, recorded) = self.settled(now)?;
        Ok(Observed {
            status: State::replay(&records).status(now),
            recorded,
        })
    }

    /// `burst on`: start an interval, or extend the active one, of `length`
    /// (the definition's default when `None`), within the definition's
    /// maximum. See the module docs for the bounds.
    ///
    /// # Errors
    /// The history cannot be read or written. A refusal is not an error.
    pub fn on(
        &self,
        definition: &Definition,
        request: &Request,
        length: Option<Duration>,
        now: DateTime<Utc>,
    ) -> io::Result<Decision> {
        let _lock = self.lock()?;
        let (records, recorded) = self.settled(now)?;
        let state = State::replay(&records);
        let length = length.unwrap_or(definition.default_length);
        let at = whole_second(now);
        let active = state.active(now);
        let mut record = blank(state.records, request, at);
        record.requested_seconds = Some(length.num_seconds());
        let outcome = match plan(definition, active, length, at) {
            Plan::Start { until } => {
                record.event = Event::Started;
                record.interval =
                    Some(format!("{}-{}", at.format("%Y%m%dT%H%M%SZ"), state.intervals + 1));
                record.started_at = Some(at);
                record.until = Some(until);
                Outcome::Started
            }
            Plan::Extend { until } => {
                // `plan` returns this only over an active interval.
                let previous_until = active.map_or(until, |i| i.until);
                describe(&mut record, active);
                record.event = Event::Extended;
                record.previous_until = Some(previous_until);
                record.until = Some(until);
                Outcome::Extended { previous_until }
            }
            Plan::Refuse(refusal) => {
                describe(&mut record, active);
                record.refusal = Some(refusal);
                Outcome::Refused(refusal)
            }
        };
        self.decided(outcome, record, records, recorded, now)
    }

    /// `burst off`: end the active interval. With none active nothing is
    /// recorded and the outcome is [`Outcome::NotActive`].
    ///
    /// # Errors
    /// The history cannot be read or written.
    pub fn off(&self, request: &Request, now: DateTime<Utc>) -> io::Result<Decision> {
        // Nothing running and nothing to write down: no lock, no file.
        let idle = State::replay(&self.history()?);
        if idle.active(now).is_none() && idle.lapsed(now).is_none() {
            return Ok(Decision {
                outcome: Outcome::NotActive,
                status: idle.status(now),
                recorded: Vec::new(),
            });
        }
        let _lock = self.lock()?;
        let (records, recorded) = self.settled(now)?;
        let state = State::replay(&records);
        let Some(active) = state.active(now) else {
            return Ok(Decision {
                outcome: Outcome::NotActive,
                status: state.status(now),
                recorded,
            });
        };
        let mut record = blank(state.records, request, whole_second(now));
        describe(&mut record, Some(active));
        record.event = Event::Stopped;
        self.decided(Outcome::Stopped, record, records, recorded, now)
    }

    /// Decide the scheduled `occurrence` at `now` (#17559), within the
    /// store's `max_length`: start it, or record why it is not run. `observe`
    /// weighs the pool when, and only
    /// when, the occurrence carries a gate and every rule before the gate
    /// passed.
    ///
    /// `Ok(None)` when the occurrence was already decided, by this process or
    /// an earlier one: nothing is appended. That is what makes an occurrence
    /// singular. The check is made under the ledger lock, after a re-read,
    /// so repeated, concurrent and restarted evaluations add nothing.
    ///
    /// The rules, in order. An occurrence is refused when its length passes
    /// the store's maximum; skipped once the captain reaches it past its
    /// window; skipped over a running burst, whatever started it, which is
    /// left exactly as it is; skipped inside the schedule's cooldown; then
    /// weighed by its gate. A start ends at the window's end, whenever in
    /// the window it began.
    ///
    /// # Errors
    /// The history cannot be read or written.
    pub fn schedule(
        &self,
        max_length: Duration,
        occurrence: &Occurrence,
        observe: &dyn Fn(&Gate) -> Verdict,
        now: DateTime<Utc>,
    ) -> io::Result<Option<Decision>> {
        let _lock = self.lock()?;
        let id = occurrence.id();
        // Read under the lock, so the answer is final whatever another
        // process is doing. A decided occurrence costs nothing more: not
        // even the settling read, which the caller's own status sweep makes.
        if self
            .history()?
            .iter()
            .any(|r| r.occurrence.as_deref() == Some(id.as_str()))
        {
            return Ok(None);
        }
        let (records, recorded) = self.settled(now)?;
        let state = State::replay(&records);
        let at = whole_second(now);
        let until = occurrence.until();
        let request = Request {
            by: SCHEDULE_ACTOR.to_string(),
            source: SOURCE_SCHEDULE.to_string(),
            reason: String::new(),
        };
        let mut record = blank(state.records, &request, at);
        record.occurrence = Some(id);
        record.requested_seconds = Some(occurrence.schedule.length.num_seconds());
        let active = state.active(now);
        let last_ended = state
            .latest
            .as_ref()
            .and_then(|i| i.ended.as_ref())
            .map(|e| e.at);
        let cooldown = occurrence.schedule.cooldown;
        let (step, why) = if occurrence.schedule.length > max_length {
            (
                Step::Refuse(Refusal::OverMaximum),
                format!(
                    "the scheduled length {} is longer than the store's maximum {}",
                    plain_length(occurrence.schedule.length),
                    plain_length(max_length)
                ),
            )
        } else if now >= until {
            (
                Step::Skip(Skip::WindowMissed),
                format!("its window ended at {} before the captain reached it", stamp(until)),
            )
        } else if let Some(running) = active {
            (
                Step::Skip(Skip::BurstActive),
                format!(
                    "a burst is active until {}, started by {}",
                    stamp(running.until),
                    running.by
                ),
            )
        } else if let Some(ended) = last_ended.filter(|ended| *ended + cooldown > now) {
            (
                Step::Skip(Skip::Cooldown),
                format!(
                    "a burst ended {} ago, and the schedule waits {}",
                    plain_length(now - ended),
                    plain_length(cooldown)
                ),
            )
        } else {
            match occurrence.schedule.gate.as_ref().map(observe) {
                Some(Verdict::Skip(skip, why)) => (Step::Skip(skip), why),
                Some(Verdict::Run) | None => {
                    (Step::Start, format!("scheduled: every {} UTC", occurrence.weekly.describe()))
                }
            }
        };
        record.reason = why;
        let outcome = match step {
            Step::Start => {
                record.event = Event::Started;
                record.interval =
                    Some(format!("{}-{}", at.format("%Y%m%dT%H%M%SZ"), state.intervals + 1));
                record.started_at = Some(at);
                record.until = Some(until);
                Outcome::Started
            }
            Step::Skip(skip) => {
                describe(&mut record, active);
                record.event = Event::Skipped;
                record.skip = Some(skip);
                Outcome::Skipped(skip)
            }
            Step::Refuse(refusal) => {
                describe(&mut record, active);
                record.event = Event::Refused;
                record.refusal = Some(refusal);
                Outcome::Refused(refusal)
            }
        };
        self.decided(outcome, record, records, recorded, now)
            .map(Some)
    }

    /// Record a refusal decided before the ledger was asked (the store
    /// defines no burst, or a malformed one): `length` is what was asked for.
    ///
    /// # Errors
    /// The history cannot be read or written.
    pub fn refuse(
        &self,
        request: &Request,
        refusal: Refusal,
        length: Option<Duration>,
        now: DateTime<Utc>,
    ) -> io::Result<Decision> {
        let _lock = self.lock()?;
        let (records, recorded) = self.settled(now)?;
        let state = State::replay(&records);
        let mut record = blank(state.records, request, whole_second(now));
        describe(&mut record, state.active(now));
        record.requested_seconds = length.map(|l| l.num_seconds());
        record.refusal = Some(refusal);
        self.decided(Outcome::Refused(refusal), record, records, recorded, now)
    }

    /// Append `record` to the `records` read under the lock, and report the
    /// state it leaves. Lock held.
    fn decided(
        &self,
        outcome: Outcome,
        record: Record,
        mut records: Vec<Record>,
        mut recorded: Vec<Record>,
        now: DateTime<Utc>,
    ) -> io::Result<Decision> {
        self.append(&record)?;
        records.push(record.clone());
        recorded.push(record);
        Ok(Decision {
            outcome,
            status: State::replay(&records).status(now),
            recorded,
        })
    }

    /// The history with any passed deadline recorded, and that expiry record
    /// when this call wrote it. Lock held: the history is re-read here, so an
    /// expiry another process recorded first is seen, not repeated.
    fn settled(&self, now: DateTime<Utc>) -> io::Result<(Vec<Record>, Vec<Record>)> {
        let mut records = self.history()?;
        let state = State::replay(&records);
        let Some(lapsed) = state.lapsed(now) else {
            return Ok((records, Vec::new()));
        };
        let expiry = Record {
            seq: state.records + 1,
            event: Event::Expired,
            at: lapsed.until,
            by: EXPIRY_ACTOR.to_string(),
            source: SOURCE_DEADLINE.to_string(),
            reason: EXPIRY_REASON.to_string(),
            interval: Some(lapsed.id.clone()),
            started_at: Some(lapsed.started_at),
            until: Some(lapsed.until),
            previous_until: None,
            requested_seconds: None,
            refusal: None,
            recorded_at: Some(whole_second(now)),
            occurrence: lapsed.occurrence.clone(),
            skip: None,
        };
        self.append(&expiry)?;
        records.push(expiry.clone());
        Ok((records, vec![expiry]))
    }

    fn lock(&self) -> io::Result<FileLock> {
        FileLock::lock_exclusive(&self.dir.join(LOCK_FILE))
    }

    /// Append one line and flush it to disk. Lock held.
    fn append(&self, record: &Record) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let path = self.history_path();
        let existing = std::fs::read(&path).unwrap_or_default();
        let mut line = String::new();
        // A write cut short left no newline: keep this record off that line.
        if existing.last().is_some_and(|b| *b != b'\n') {
            line.push('\n');
        }
        line.push_str(&serde_json::to_string(record).map_err(io::Error::other)?);
        line.push('\n');
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        file.write_all(line.as_bytes())?;
        file.sync_all()?;
        if existing.is_empty() {
            // A new file is durable once its directory entry is.
            if let Ok(dir) = std::fs::File::open(&self.dir) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    }
}

/// What the calendar came to for one occurrence.
enum Step {
    Start,
    Skip(Skip),
    Refuse(Refusal),
}

/// One occurrence of the store's calendar (#17559): a weekly entry at the
/// instant it last fell due.
#[derive(Debug, Clone, PartialEq)]
pub struct Occurrence {
    /// The entry it is an occurrence of.
    pub weekly: Weekly,
    /// The instant it was scheduled to start, UTC. Also its identity in the
    /// history ([`Self::id`]).
    pub at: DateTime<Utc>,
    /// The schedule the entry belongs to: its length, cooldown and gate.
    pub schedule: Schedule,
}

impl Occurrence {
    /// The occurrence's stable identity: its scheduled start, written as the
    /// history writes every instant (`2026-12-22T14:00:00Z`).
    #[must_use]
    pub fn id(&self) -> String {
        stamp(self.at)
    }

    /// The end of its window, and of an interval it starts.
    #[must_use]
    pub fn until(&self) -> DateTime<Utc> {
        self.at + self.schedule.length
    }
}

/// Every occurrence of `schedule` that has fallen due by `now` and was not
/// superseded by a later one of its entry: at most one per weekly entry,
/// earliest first. Which of them are still undecided is the ledger's to say.
#[must_use]
pub fn due(schedule: &Schedule, now: DateTime<Utc>) -> Vec<Occurrence> {
    let mut due: Vec<_> = schedule
        .weekly
        .iter()
        .map(|weekly| Occurrence {
            weekly: *weekly,
            at: weekly.latest_at_or_before(now),
            schedule: schedule.clone(),
        })
        .collect();
    due.sort_by_key(|o| o.at);
    due
}

/// What a gate decided about one occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Every weighed account is below the threshold: run it.
    Run,
    /// Skip it: the rule that failed, and the sentence recorded.
    Skip(Skip, String),
}

/// Weigh the pool `observation` against `gate` at `now` (#17559). Pure; the
/// rules and their order are the definition's documentation
/// ([`crate::fleet_store::burst`]). `observation` is what the captain's
/// probe left ([`crate::tokens_pool::ranking_weekly::observe_pool`]).
#[must_use]
pub fn weigh(gate: &Gate, observation: Option<&PoolObservation>, now: DateTime<Utc>) -> Verdict {
    let skip = |skip: Skip, why: String| Verdict::Skip(skip, why);
    let Some(observation) = observation else {
        return skip(
            Skip::NoObservation,
            "the captain's pool has no weekly observation".to_string(),
        );
    };
    let age = now - observation.observed_at;
    if age > gate.max_age {
        return skip(
            Skip::StaleObservation,
            format!(
                "the pool observation is {} old, and the gate allows {}",
                plain_length(age),
                plain_length(gate.max_age)
            ),
        );
    }
    let named: BTreeSet<&str> = gate.accounts.iter().map(String::as_str).collect();
    let selected: BTreeSet<&str> = if named.is_empty() {
        observation
            .accounts
            .iter()
            .map(|a| a.name.as_str())
            .collect()
    } else {
        named
    };
    // Nothing weighed is no evidence: a gate never passes vacuously.
    if selected.is_empty() {
        return skip(
            Skip::NoObservation,
            "the pool observation lists no account to weigh".to_string(),
        );
    }
    for name in selected {
        let account = observation.accounts.iter().find(|a| a.name == name);
        let Some(utilization) = account.and_then(|a| a.weekly_utilization) else {
            return skip(Skip::MissingReading, format!("account {name} has no weekly reading"));
        };
        if gate.weekly_reset_required {
            match account.and_then(|a| a.weekly_reset) {
                Some(reset) if reset > now => {}
                Some(reset) => {
                    return skip(
                        Skip::WeeklyReset,
                        format!("account {name}'s seven-day reset passed at {}", stamp(reset)),
                    )
                }
                None => {
                    return skip(
                        Skip::WeeklyReset,
                        format!("account {name} has no seven-day reset"),
                    )
                }
            }
        }
        if utilization >= gate.utilization_below {
            return skip(
                Skip::Utilization,
                format!(
                    "account {name}'s weekly utilisation is {utilization:.2}, and the gate runs \
                     only below {:.2}",
                    gate.utilization_below
                ),
            );
        }
    }
    Verdict::Run
}

/// An instant as the history writes it: RFC 3339, UTC, seconds.
fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// A length as its largest whole unit: `48h`, `45m` or `30s`.
fn plain_length(d: Duration) -> String {
    let s = d.num_seconds().max(0);
    [(s / 3600, "h"), (s % 3600 / 60, "m"), (s % 60, "s")]
        .into_iter()
        .find(|(n, _)| *n > 0)
        .map_or_else(|| "0s".to_string(), |(n, unit)| format!("{n}{unit}"))
}

/// What the store says about the burst definition.
#[derive(Debug, Clone, PartialEq)]
pub enum Defined {
    /// The store's definition.
    Yes(Definition),
    /// The store has no `burst` block (or no `fleet.json`).
    No,
    /// The store has one this reader cannot accept.
    Invalid(String),
    /// The store could not be read at all.
    Unreadable(String),
}

impl Defined {
    /// The definition, or the refusal and its wording when the store gives
    /// this fleet none to use.
    ///
    /// # Errors
    /// The store could not be read, so neither answer is known.
    pub fn usable(self) -> Result<Result<Definition, (Refusal, String)>, String> {
        match self {
            Self::Yes(definition) => Ok(Ok(definition)),
            Self::No => Ok(Err((Refusal::NoDefinition, NO_DEFINITION.to_string()))),
            Self::Invalid(why) => Ok(Err((
                Refusal::InvalidDefinition,
                format!("the fleet store's burst definition is not usable: {why}."),
            ))),
            Self::Unreadable(why) => Err(why),
        }
    }
}

/// The store defines no burst: every verb's refusal.
pub const NO_DEFINITION: &str =
    "the fleet store defines no burst (no `burst` block in fleet.json).";

/// What one store snapshot says about the burst definition.
#[must_use]
pub fn defined_in(snapshot: &fetch::Snapshot) -> Defined {
    match crate::fleet_store::compiled::from_snapshot(snapshot).and_then(|doc| match doc {
        Some(doc) => definition::from_compiled(&doc),
        None => Ok(None),
    }) {
        Ok(Some(definition)) => Defined::Yes(definition),
        Ok(None) => Defined::No,
        Err(e) => Defined::Invalid(format!("{e:#}")),
    }
}

/// What `on` should do.
enum Plan {
    Start { until: DateTime<Utc> },
    Extend { until: DateTime<Utc> },
    Refuse(Refusal),
}

/// Decide an `on` of `length` at `at`, over `active` when there is one.
fn plan(
    definition: &Definition,
    active: Option<&Interval>,
    length: Duration,
    at: DateTime<Utc>,
) -> Plan {
    if length <= Duration::zero() {
        return Plan::Refuse(Refusal::InvalidLength);
    }
    let Some(until) = at.checked_add_signed(length) else {
        return Plan::Refuse(Refusal::OverMaximum);
    };
    match active {
        None if length > definition.max_length => Plan::Refuse(Refusal::OverMaximum),
        None => Plan::Start { until },
        Some(interval) if until <= interval.until => Plan::Refuse(Refusal::NotLater),
        Some(interval) if until - interval.started_at > definition.max_length => {
            Plan::Refuse(Refusal::OverMaximum)
        }
        Some(_) => Plan::Extend { until },
    }
}

/// The record of a request the captain gate turned away: `refusal` is
/// [`Refusal::NotCaptain`] or [`Refusal::NoCaptain`]. It is exported as a
/// span and never written to a ledger (the refusing host does not own one),
/// so it has no place in a history: `seq` is `0`.
#[must_use]
pub fn refused_at_gate(
    request: &Request,
    refusal: Refusal,
    length: Option<Duration>,
    now: DateTime<Utc>,
) -> Record {
    let mut record = blank(0, request, now);
    record.seq = 0;
    record.requested_seconds = length.map(|l| l.num_seconds());
    record.refusal = Some(refusal);
    record
}

/// A refusal record for `request` at `at`, numbered after the `last` record
/// of the history; the caller fills in the rest.
fn blank(last: u64, request: &Request, at: DateTime<Utc>) -> Record {
    Record {
        seq: last + 1,
        event: Event::Refused,
        at,
        by: request.by.clone(),
        source: request.source.clone(),
        reason: request.reason.clone(),
        interval: None,
        started_at: None,
        until: None,
        previous_until: None,
        requested_seconds: None,
        refusal: None,
        recorded_at: None,
        occurrence: None,
        skip: None,
    }
}

/// Name the interval a record concerns, with the deadline that stands.
fn describe(record: &mut Record, interval: Option<&Interval>) {
    if let Some(interval) = interval {
        record.interval = Some(interval.id.clone());
        record.started_at = Some(interval.started_at);
        record.until = Some(interval.until);
    }
}

/// `now` to the whole second below it, so every recorded start and deadline
/// reads the same in the history, in `status` and in `status --json`.
fn whole_second(now: DateTime<Utc>) -> DateTime<Utc> {
    now.duration_trunc(Duration::seconds(1)).unwrap_or(now)
}

#[cfg(test)]
#[path = "fleet_burst/tests.rs"]
mod tests;
