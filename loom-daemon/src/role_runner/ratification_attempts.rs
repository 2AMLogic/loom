//! The ratification lane's attempt bound (#15315).
//!
//! # The loop this bounds
//!
//! A withheld key posts no marker, so the key is still missing on the next
//! tick and is dispatched again at the same head — on every host, every
//! [`super::ratification_lane::STEP_TICK_INTERVAL`] and after every Champion
//! role run. When the session can never produce a parseable review for that
//! PR (or a host fault refuses every launch) the same head is reviewed
//! without end. Selection must not change (#15315), so the bound sits
//! between selection and dispatch.
//!
//! # Counted attempts: the host-local ledger
//!
//! An attempt that left no posted review — [`WithheldClass::OutputMissing`],
//! [`WithheldClass::VerdictInvalid`], [`WithheldClass::VerdictPlaceholder`],
//! a [`WithheldClass::VerdictTooLong`] review (too long to post whole), a
//! launched [`WithheldClass::InvocationFailed`] whose class the PR may
//! have caused (a timeout, an exit code, a refusal; [`counts_toward_cap`]), or
//! a [`WithheldClass::PostFailed`] key (#15329) — is one **counted attempt**
//! for its `(repo, pr, head, key)`. At
//! most [`MAX_COUNTED_ATTEMPTS_PER_WINDOW`] counted attempts are dispatched
//! per `(repo, pr, head, key)` in any trailing [`ATTEMPT_WINDOW_HOURS`]: once
//! that many are on record the key is **capped** and not dispatched until the
//! oldest of them ages out, or at once on a new head (records name the head
//! they were counted at). A [`WithheldClass::NoVerdict`] review (#17687) —
//! the reviewer wrote a review and gave no verdict — is counted too, and
//! holds the key on its own: one such attempt in the window caps the key
//! until it ages out ([`MAX_NO_VERDICT_PER_WINDOW`]), since a re-run of the
//! same head mostly gives no verdict again. The ledger is a small JSON file per workspace,
//! [`ledger_path`], written atomically. Nothing is posted to the PR.
//!
//! It is an efficiency guard, not a safety gate: an unreadable or corrupt
//! ledger is treated as empty (logged once) and never blocks dispatch. It is
//! per host by construction, like the rest of `.loom/state/`; deleting the
//! file is the manual reset. A ledger written under other parse rules
//! ([`LEDGER_RULES`]) counts nothing, so a parser fix releases every cap.
//!
//! # Not counted: backoffs in process memory
//!
//! A failure the PR did not cause is never a counted attempt. It instead
//! delays the next try by [`BACKOFF_MINUTES`] ([`Backoff`]):
//!
//! - a pinned-instruction read that failed (the `reader budget low` shed,
//!   say): that pin, process-wide — every root on the host shares the reader
//!   budget and the pin (critique A9);
//! - a launch refused before its CLI ran ([`WithheldClass::PreLaunchFailed`]),
//!   a launched session that failed with an account, pool, credential or
//!   host class ([`is_host_failure_class`]), or one the role timeout stopped
//!   on a saturated host ([`AttemptFailure::HostLoad`]): the key, for that
//!   repo.
//!
//! A post failure ([`WithheldClass::PostFailed`]) is a counted attempt
//! instead (#15329, reversing amendment D1): a parsed review the forge would
//! not take costs its session again on every retry, and a dispatch withheld
//! on a re-read the forge refused is the same class.
//!
//! A re-read that was **shed** ([`WithheldClass::ReadShed`], #17855) is
//! neither: no request was sent, so the forge refused nothing. It counts no
//! attempt, starts no backoff, and a review that parsed is kept on the host
//! ([`super::ratification_kept`]) for a pass whose reads are served.
//!
//! A version roll stopping a session is neither counted nor backed off.
//! Backoffs reset with the daemon.

use super::ratification_dispatch::{AttemptFailure, InstructionSource};
use super::ratification_lane::{Key, Pin, WithheldClass};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The most counted attempts dispatched per `(repo, pr, head, key)` in any
/// trailing [`ATTEMPT_WINDOW_HOURS`] — the Judge backstop's
/// `MAX_PER_WINDOW` (#11855) on the same window.
pub const MAX_COUNTED_ATTEMPTS_PER_WINDOW: usize = 3;

/// The most `no_verdict` reviews dispatched per `(repo, pr, head, key)` in
/// any trailing [`ATTEMPT_WINDOW_HOURS`] (#17687). One is the limit: a
/// reviewer who wrote a review and gave no verdict mostly does so again at
/// the same head (71 of 100 re-runs in the #17687 sample), so a second
/// session would spend a reviewer to learn nothing. A new head or an
/// operator's request still dispatches the key.
pub const MAX_NO_VERDICT_PER_WINDOW: usize = 1;

/// The trailing window counted attempts are read in.
pub const ATTEMPT_WINDOW_HOURS: i64 = 24;

/// How long a failure the PR did not cause delays the next try — the Judge
/// backstop's refused cooldown.
pub const BACKOFF_MINUTES: i64 = 15;

/// The parse rules ([`super::ratification_lane::parse_review`]) the ledger's
/// records were counted under. Bump it whenever those rules change: a ledger
/// written under other rules counts nothing.
pub const LEDGER_RULES: u32 = 3;

/// [`ATTEMPT_WINDOW_HOURS`] as a duration.
#[must_use]
pub fn attempt_window() -> TimeDelta {
    TimeDelta::hours(ATTEMPT_WINDOW_HOURS)
}

/// [`BACKOFF_MINUTES`] as a duration.
#[must_use]
pub fn backoff() -> TimeDelta {
    TimeDelta::minutes(BACKOFF_MINUTES)
}

/// `<root>/.loom/state/ratification-lane/attempts.json` — per host, never
/// git-tracked (`.loom/state/*` is ignored, `init/post_init.rs`).
#[must_use]
pub fn ledger_path(root: &Path) -> PathBuf {
    root.join(".loom")
        .join("state")
        .join("ratification-lane")
        .join("attempts.json")
}

/// Whether a withheld key is a counted attempt. That is every
/// [`WithheldClass::OutputMissing`], [`WithheldClass::VerdictInvalid`] and
/// [`WithheldClass::VerdictPlaceholder`], every [`WithheldClass::VerdictTooLong`]
/// (a review too long to post whole is one the PR will likely get again,
/// #16143), every [`WithheldClass::NoVerdict`] (#17687: counted, and held
/// on its own by [`MAX_NO_VERDICT_PER_WINDOW`]), an [`WithheldClass::InvocationFailed`] session that launched and
/// failed with a class the PR may have caused — `timeout-ceiling`, an
/// `exit-<n>`, `runtime-fatal`, `model-refusal`, `killed-by-signal`, an
/// unclassified failure — so a head whose session always fails that way is
/// still bounded (#15315 scope 4), and every [`WithheldClass::PostFailed`]
/// (#15329): a parsed review the forge would not take costs its session
/// again on every retry, and a dispatch withheld on a re-read the forge
/// refused is the same class. Never counted: launch refusals and pre-launch
/// failures, a launched host failure ([`is_host_failure_class`]), a timeout on
/// a saturated host ([`AttemptFailure::HostLoad`]), a version-roll stop, and a
/// re-read the router shed ([`WithheldClass::ReadShed`], #17855) — nothing
/// was sent, so the forge refused nothing.
#[must_use]
pub fn counts_toward_cap(class: WithheldClass, failure: Option<&AttemptFailure>) -> bool {
    match class {
        WithheldClass::OutputMissing
        | WithheldClass::VerdictInvalid
        | WithheldClass::VerdictPlaceholder
        | WithheldClass::VerdictTooLong
        | WithheldClass::NoVerdict
        | WithheldClass::PostFailed => true,
        WithheldClass::ReadShed => false,
        WithheldClass::InvocationFailed => matches!(
            failure,
            Some(AttemptFailure::Launched(c)) if !c.as_deref().is_some_and(is_host_failure_class)
        ),
        WithheldClass::PreLaunchFailed => false,
    }
}

/// Whether a launched session's `loom.failure_class` names an account, pool,
/// credential or host fault rather than anything about the PR (critique A1):
/// `account-pool-exhausted` (claude-wrapper exits 78 after its CLI started),
/// `account-exhausted:*`, `no-usable-account`, `session-limit`,
/// `credential-expired`, `runtime-timeout`, `sandbox-unavailable`,
/// `cwd-deleted`, every launch-refusal class, and the daemon's own
/// `launch-failed` (no child was spawned) and `wait-failed` (its exit was
/// never observed).
#[must_use]
pub fn is_host_failure_class(class: &str) -> bool {
    class.starts_with("account-exhausted:")
        || matches!(
            class,
            "account-pool-exhausted"
                | "no-usable-account"
                | "session-limit"
                | "credential-expired"
                | "runtime-timeout"
                | "sandbox-unavailable"
                | "cwd-deleted"
                | "launch-failed"
                | "wait-failed"
        )
        || super::ratification_dispatch::LAUNCH_REFUSAL_CLASSES.contains(&class)
}

/// What an uncounted withheld key delays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backoff {
    /// Nothing: a counted attempt, or a version roll.
    None,
    /// The key's pinned instructions, process-wide.
    Pin,
    /// The key, for the target repo.
    Key,
    /// That `(repo, pr, head, key)` only.
    Pr,
}

/// The backoff a withheld `class` earns, given why the attempt failed: none
/// for a counted attempt ([`counts_toward_cap`]), a version roll, or a
/// re-read the router shed ([`WithheldClass::ReadShed`], #17855): the next
/// pass reads again, as it does after every other shed read.
#[must_use]
pub fn backoff_for(class: WithheldClass, failure: Option<&AttemptFailure>) -> Backoff {
    if counts_toward_cap(class, failure) {
        return Backoff::None;
    }
    match class {
        WithheldClass::PreLaunchFailed => match failure {
            Some(AttemptFailure::Pin) => Backoff::Pin,
            _ => Backoff::Key,
        },
        WithheldClass::InvocationFailed => match failure {
            Some(AttemptFailure::Rolled) => Backoff::None,
            Some(AttemptFailure::HostLoad | AttemptFailure::Launched(Some(_))) => Backoff::Key,
            _ => Backoff::Pr,
        },
        WithheldClass::PostFailed
        | WithheldClass::ReadShed
        | WithheldClass::OutputMissing
        | WithheldClass::VerdictInvalid
        | WithheldClass::VerdictPlaceholder
        | WithheldClass::VerdictTooLong
        | WithheldClass::NoVerdict => Backoff::None,
    }
}

/// One counted attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptRecord {
    /// The target repo (`owner/name`).
    pub repo: String,
    pub pr: u64,
    /// The full 40-hex head the attempt reviewed.
    pub head_sha: String,
    /// `ee` | `market`.
    pub key: String,
    /// The withheld class's wire name ([`WithheldClass::wire`]); never the
    /// reason text.
    pub class: String,
    pub at: DateTime<Utc>,
    /// Why the session ended with no posted review, where `class` alone does
    /// not say (#18106, [`super::ratification_lane::key_session`]): a closed
    /// token. Absent on a record an earlier daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    /// The session's wall time in milliseconds (#18106). Absent when no
    /// session ran, or on a record an earlier daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_ms: Option<u64>,
}

impl AttemptRecord {
    fn is(&self, repo: &str, pr: u64, head_sha: &str, key: Key) -> bool {
        self.pr == pr
            && self.key == key.wire()
            && self.repo.eq_ignore_ascii_case(repo)
            && self.head_sha.eq_ignore_ascii_case(head_sha)
    }

    fn in_window(&self, now: DateTime<Utc>) -> bool {
        self.at + attempt_window() > now
    }

    /// How many counted attempts at this head it takes for this record's
    /// class to hold the key: [`MAX_NO_VERDICT_PER_WINDOW`] for a
    /// `no_verdict` review, which holds the key on its own (#17687), and the
    /// shared [`MAX_COUNTED_ATTEMPTS_PER_WINDOW`] for every other class.
    fn limit(&self) -> usize {
        if self.class == WithheldClass::NoVerdict.wire() {
            MAX_NO_VERDICT_PER_WINDOW
        } else {
            MAX_COUNTED_ATTEMPTS_PER_WINDOW
        }
    }
}

/// The ledger file's contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    /// [`LEDGER_RULES`] when the records were counted.
    pub rules: u32,
    pub attempts: Vec<AttemptRecord>,
}

impl Default for Ledger {
    fn default() -> Self {
        Self {
            rules: LEDGER_RULES,
            attempts: Vec::new(),
        }
    }
}

impl Ledger {
    /// The counted attempts for `(repo, pr, head, key)` inside the window
    /// ending at `now`, oldest first.
    #[must_use]
    pub fn counted(
        &self,
        repo: &str,
        pr: u64,
        head_sha: &str,
        key: Key,
        now: DateTime<Utc>,
    ) -> Vec<&AttemptRecord> {
        let mut out: Vec<&AttemptRecord> = self
            .attempts
            .iter()
            .filter(|r| r.is(repo, pr, head_sha, key) && r.in_window(now))
            .collect();
        out.sort_by_key(|r| r.at);
        out
    }

    /// When a capped key becomes dispatchable again — the moment every record
    /// holding it has aged out of the window — or `None` while none does. A
    /// record holds the key once enough attempts at or after it are on
    /// record ([`AttemptRecord::limit`]): the oldest of the last three of any
    /// class, and every `no_verdict` record on its own (#17687). The release
    /// is the latest of those, so one `no_verdict` review holds a key for its
    /// whole window while fewer than three attempts are counted, and three
    /// other attempts never release it early.
    #[must_use]
    pub fn capped_until(
        &self,
        repo: &str,
        pr: u64,
        head_sha: &str,
        key: Key,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        let counted = self.counted(repo, pr, head_sha, key, now);
        let after = counted.len();
        counted
            .iter()
            .enumerate()
            .filter(|&(older, r)| after - older >= r.limit())
            .map(|(_, r)| r.at + attempt_window())
            .max()
    }

    /// Record one counted attempt.
    pub fn record(&mut self, record: AttemptRecord) {
        self.attempts.push(record);
    }

    /// Add `records` not already present (exact match).
    pub fn merge(&mut self, records: &[AttemptRecord]) {
        for r in records {
            if !self.attempts.contains(r) {
                self.attempts.push(r.clone());
            }
        }
    }

    /// Drop records that have aged out of the window and, when `current` is
    /// given, records whose `(pr, head)` (head lowercase) is not in it.
    /// Returns whether anything was dropped.
    pub fn prune(&mut self, now: DateTime<Utc>, current: Option<&HashSet<(u64, String)>>) -> bool {
        let before = self.attempts.len();
        self.attempts.retain(|r| {
            r.in_window(now)
                && current.is_none_or(|c| c.contains(&(r.pr, r.head_sha.to_ascii_lowercase())))
        });
        self.attempts.len() != before
    }
}

/// Read the ledger at `path`. A missing file is an empty ledger; a ledger
/// written under other [`LEDGER_RULES`] counts nothing (empty).
///
/// # Errors
///
/// The file exists but cannot be read or does not parse; the caller treats
/// that as empty (fail open) and logs it.
pub fn load(path: &Path) -> Result<Ledger, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Ledger::default()),
        Err(e) => return Err(format!("{} could not be read: {e}", path.display())),
    };
    let ledger: Ledger = serde_json::from_str(&text)
        .map_err(|e| format!("{} did not parse: {e}", path.display()))?;
    Ok(if ledger.rules == LEDGER_RULES {
        ledger
    } else {
        Ledger::default()
    })
}

/// Write the ledger to `path` atomically (temp file, fsync, rename).
///
/// # Errors
///
/// Any I/O failure; the caller keeps the records in process memory.
pub fn save(path: &Path, ledger: &Ledger) -> Result<(), String> {
    let text = serde_json::to_vec_pretty(ledger).map_err(|e| e.to_string())?;
    crate::fs_util::write_atomic(path, &text, crate::fs_util::AtomicOpts::default())
        .map_err(|e| format!("{} could not be written: {e}", path.display()))
}

/// The pinned-instruction identity a cache entry and a pin backoff key on.
type PinId = (String, String, String);

fn pin_id(pin: &Pin) -> PinId {
    (pin.repo.clone(), pin.path.clone(), pin.commit.clone())
}

/// What the lane remembers between passes, in process memory: the
/// pinned-instruction cache, the backoffs, ledger records and kept reviews
/// whose save failed, and what selection settled about each PR at its head
/// ([`super::ratification_settled`], #15864). One per process
/// ([`process_memory`]), shared by every root and locked only briefly, never
/// across a session or a forge read (critique A9).
#[derive(Debug, Default)]
pub struct LaneMemory {
    /// Pinned instruction bodies: content at a full 40-hex commit never
    /// changes, so each is read once per process.
    pins: HashMap<PinId, String>,
    /// Pins whose read failed, until when.
    pin_backoff: HashMap<PinId, DateTime<Utc>>,
    /// `(repo, key)` after a launch refusal or a host failure, until when.
    key_backoff: HashMap<(String, Key), DateTime<Utc>>,
    /// `(repo, pr, head, key)` after an uncounted session failure with no
    /// evidence of how it failed ([`Backoff::Pr`]), until when.
    pr_backoff: HashMap<(String, u64, String, Key), DateTime<Utc>>,
    /// Ledger records whose save failed, by ledger path: merged into the
    /// next load so a host still stops at the cap when the disk refuses.
    unsaved: HashMap<PathBuf, Vec<AttemptRecord>>,
    /// Kept reviews ([`super::ratification_kept`]) whose save failed, by
    /// their file's path: merged into the next load so a host still posts
    /// them when the disk refuses (#17855).
    kept_unsaved: HashMap<PathBuf, super::ratification_kept::Kept>,
    /// What selection settled about each `(repo, pr, head)`, so an unchanged
    /// PR is not read again on every tick (#15864).
    pub(super) settled: super::ratification_settled::SettledMemo,
    /// The selection decision last recorded for each `(repo, pr, head)`, and
    /// when: its `ratification_lane.select` span goes out on a change and at
    /// a refresh ([`Self::record_decision`]), not on every tick (#17492).
    decisions: HashMap<(String, u64, String), (String, DateTime<Utc>)>,
    /// `(repo, pr, head)` -> the listing's `updated_at` the PR's comments were last
    /// read under (#17493): a PR the predicate passed over is read for an
    /// operator's request again once the listing shows a later one.
    pub(super) thread_read_at: HashMap<(String, u64, String), String>,
    /// Idempotent terminal records the forge has not acknowledged yet.
    pub(super) request_receipts: HashMap<(String, u64, String), Vec<String>>,
}

/// How long a PR's unchanged selection decision goes unrecorded before its
/// `ratification_lane.select` span is emitted again (#17492).
pub const DECISION_REFRESH_HOURS: i64 = 6;

/// One key of one candidate PR, as the backoffs key it.
#[derive(Debug, Clone, Copy)]
pub struct KeySlot<'a> {
    /// The target repo (`owner/name`).
    pub repo: &'a str,
    pub pr: u64,
    pub head_sha: &'a str,
    pub key: Key,
    /// The key's pinned instructions.
    pub pin: &'a Pin,
}

impl KeySlot<'_> {
    fn pr_id(&self) -> (String, u64, String, Key) {
        (self.repo.to_string(), self.pr, self.head_sha.to_ascii_lowercase(), self.key)
    }
}

impl LaneMemory {
    /// Whether `slot` is held back by a backoff at `now`.
    #[must_use]
    pub fn deferred(&self, slot: &KeySlot<'_>, now: DateTime<Utc>) -> bool {
        let live = |until: Option<&DateTime<Utc>>| until.is_some_and(|u| *u > now);
        live(self.pin_backoff.get(&pin_id(slot.pin)))
            || live(self.key_backoff.get(&(slot.repo.to_string(), slot.key)))
            || live(self.pr_backoff.get(&slot.pr_id()))
    }

    /// Start `kind` of backoff for `slot` until `now +` [`backoff`].
    pub fn back_off(&mut self, kind: Backoff, slot: &KeySlot<'_>, now: DateTime<Utc>) {
        let until = now + backoff();
        match kind {
            Backoff::None => {}
            Backoff::Pin => {
                self.pin_backoff.insert(pin_id(slot.pin), until);
            }
            Backoff::Key => {
                self.key_backoff
                    .insert((slot.repo.to_string(), slot.key), until);
            }
            Backoff::Pr => {
                self.pr_backoff.insert(slot.pr_id(), until);
            }
        }
    }

    /// Drop expired backoffs and settled verdicts and, when the sets are
    /// given, `repo`'s per-PR backoffs whose `(pr, head)` is not in
    /// `current` and verdicts whose `(pr, head, base)` is not in
    /// `at_bases` (critique A10).
    pub fn prune(
        &mut self,
        repo: &str,
        now: DateTime<Utc>,
        current: Option<&HashSet<(u64, String)>>,
        at_bases: Option<&HashSet<(u64, String, Option<String>)>>,
    ) {
        self.pin_backoff.retain(|_, until| *until > now);
        self.key_backoff.retain(|_, until| *until > now);
        self.pr_backoff.retain(|(r, pr, head, _), until| {
            *until > now && (r != repo || current.is_none_or(|c| c.contains(&(*pr, head.clone()))))
        });
        // A PR the forge no longer lists open is forgotten; its thread is
        // read afresh if it is listed again.
        let still_open = |(r, pr, head): &(String, u64, String)| {
            r != repo || current.is_none_or(|c| c.contains(&(*pr, head.clone())))
        };
        self.thread_read_at.retain(|slot, _| still_open(slot));
        self.request_receipts.retain(|slot, _| still_open(slot));
        self.decisions.retain(|slot, _| still_open(slot));
        self.settled.prune(repo, now, at_bases);
    }

    /// Whether `pr`'s selection `decision` at `head_sha` is to be recorded
    /// at `now`: it differs from the one last recorded, or that record is
    /// [`DECISION_REFRESH_HOURS`] old. Remembers that it was either way.
    pub fn record_decision(
        &mut self,
        repo: &str,
        pr: u64,
        head_sha: &str,
        decision: &str,
        now: DateTime<Utc>,
    ) -> bool {
        let id = (repo.to_string(), pr, head_sha.to_ascii_lowercase());
        let record = match self.decisions.get(&id) {
            Some((last, at)) => {
                last != decision || *at + TimeDelta::hours(DECISION_REFRESH_HOURS) <= now
            }
            None => true,
        };
        if record {
            self.decisions.insert(id, (decision.to_string(), now));
        }
        record
    }

    /// Records kept for `path` because their save failed.
    #[must_use]
    pub fn unsaved(&self, path: &Path) -> &[AttemptRecord] {
        self.unsaved.get(path).map_or(&[], Vec::as_slice)
    }

    /// Remember `records` for `path` after a failed save, or forget them
    /// after a successful one (`records` empty).
    pub fn set_unsaved(&mut self, path: &Path, records: Vec<AttemptRecord>) {
        if records.is_empty() {
            self.unsaved.remove(path);
        } else {
            self.unsaved.insert(path.to_path_buf(), records);
        }
    }

    /// Kept reviews for `path` because their save failed (#17855).
    #[must_use]
    pub fn kept_unsaved(&self, path: &Path) -> Option<&super::ratification_kept::Kept> {
        self.kept_unsaved.get(path)
    }

    /// Remember `kept` for `path` after a failed save, or forget them after
    /// a successful one (`None`).
    pub fn set_kept_unsaved(&mut self, path: &Path, kept: Option<super::ratification_kept::Kept>) {
        if let Some(kept) = kept {
            self.kept_unsaved.insert(path.to_path_buf(), kept);
        } else {
            self.kept_unsaved.remove(path);
        }
    }
}

/// The process-wide [`LaneMemory`] the real lane uses.
pub fn process_memory() -> &'static Mutex<LaneMemory> {
    static MEMORY: std::sync::OnceLock<Mutex<LaneMemory>> = std::sync::OnceLock::new();
    MEMORY.get_or_init(Default::default)
}

/// Lock `memory`, recovering a poisoned lock (the memory is a cache).
pub fn lock(memory: &Mutex<LaneMemory>) -> std::sync::MutexGuard<'_, LaneMemory> {
    memory
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// An [`InstructionSource`] that reads each pinned file once per
/// [`LaneMemory`] (content at a full 40-hex commit is immutable) and each
/// repo's visibility once per pass (critique A9). Only successful reads are
/// cached: a failed read is retried after its backoff.
pub struct CachedInstructions<'a> {
    inner: &'a dyn InstructionSource,
    memory: &'a Mutex<LaneMemory>,
    visibility: RefCell<HashMap<String, Option<bool>>>,
}

impl<'a> CachedInstructions<'a> {
    #[must_use]
    pub fn new(inner: &'a dyn InstructionSource, memory: &'a Mutex<LaneMemory>) -> Self {
        Self {
            inner,
            memory,
            visibility: RefCell::default(),
        }
    }
}

impl InstructionSource for CachedInstructions<'_> {
    fn fetch(&self, pin: &Pin) -> Result<String, String> {
        let id = pin_id(pin);
        if let Some(body) = lock(self.memory).pins.get(&id) {
            return Ok(body.clone());
        }
        let body = self.inner.fetch(pin)?;
        let immutable = pin.commit.len() == 40 && pin.commit.bytes().all(|b| b.is_ascii_hexdigit());
        if immutable {
            lock(self.memory).pins.insert(id, body.clone());
        }
        Ok(body)
    }

    fn repo_is_private(&self, repo: &str) -> Option<bool> {
        if let Some(v) = self.visibility.borrow().get(repo) {
            return *v;
        }
        let v = self.inner.repo_is_private(repo);
        self.visibility.borrow_mut().insert(repo.to_string(), v);
        v
    }

    /// Not cached (#17448): the central rubric is read once per session
    /// launch, and a target rubric once per head — nothing a pass repeats.
    fn blob_sha(&self, repo: &str, commit: &str, path: &str) -> Result<Option<String>, String> {
        self.inner.blob_sha(repo, commit, path)
    }
}

/// One key's attempt state for the status report: its counted attempts in
/// the window at `now`, oldest first, and when it is released if capped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyAttempts {
    pub counted: Vec<AttemptRecord>,
    pub capped_until: Option<DateTime<Utc>>,
}

/// [`KeyAttempts`] for `(repo, pr, head, key)` from `ledger` — the same
/// [`Ledger::counted`] / [`Ledger::capped_until`] the lane gates on.
#[must_use]
pub fn key_attempts(
    ledger: &Ledger,
    repo: &str,
    pr: u64,
    head_sha: &str,
    key: Key,
    now: DateTime<Utc>,
) -> KeyAttempts {
    KeyAttempts {
        counted: ledger
            .counted(repo, pr, head_sha, key, now)
            .into_iter()
            .cloned()
            .collect(),
        capped_until: ledger.capped_until(repo, pr, head_sha, key, now),
    }
}
