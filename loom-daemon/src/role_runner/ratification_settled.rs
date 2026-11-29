//! What the ratification lane remembers about a PR at a head (#15864).
//!
//! # The reads this removes
//!
//! Selection ([`super::ratification_lane::find_candidates_counted`]) reads
//! every open PR's file list, and the head content of each file the hold
//! would scan, before it can tell that the PR is not a ratification PR; and
//! a held PR's whole comment history before it can tell that both keys are
//! already posted. It kept nothing between ticks, so every tick of every
//! root on every host read all of it again for PRs that had not changed: the
//! cost followed `open PRs x ticks x hosts`, and a tick that ended
//! `nothing_to_do` had still paid for all of it.
//!
//! # What is remembered
//!
//! [`ratification::scan`] is a pure function of the files at the PR's head
//! and the hold's detector config, so its verdict for one `(repo, pr, head)`
//! under one config is kept in process memory ([`SettledMemo`], inside
//! [`LaneMemory`]) and answered from there ([`Recall`]):
//!
//! - **Clear**: nothing is read for the PR.
//! - **Hold**: the scanned files are kept, so the file list and head content
//!   are not read again. The comment history still is, on every tick: whether
//!   a key is missing, capped or backed off changes with time, not with the
//!   head.
//! - **Complete**: a Hold whose keys are both marked at this head. Nothing is
//!   read.
//!
//! A new head or a changed detector config is a different question and is
//! read from the forge. A verdict is also read again after
//! [`VERDICT_HOURS`] (plus a per-PR spread, so the PRs a daemon start read
//! together do not all expire in one tick), and a Complete after
//! [`COMPLETE_MINUTES`]: a retargeted base, a deleted marker or a changed
//! trust policy heals without a restart. The memory resets with the daemon,
//! so a new build never answers from an older build's verdicts.
//!
//! # Fail closed
//!
//! Only a positively read answer is kept. A file list that could not be
//! read, a candidate file whose head content could not be read
//! ([`Verdict::Unreadable`]), a comment history that could not be read and a
//! PR listed without a head keep nothing, so they are read again on the next
//! tick. A Hold with a key still missing is never Complete. The lane session
//! that built a PR is refused on every tick as before: its PR is not marked
//! Complete under that session.

use super::ratification_attempts::{lock, LaneMemory};
use super::ratification_lane::{builder_sessions, missing_keys, OpenPr, PrSource};
use crate::champion_hold::ratification::{self, ChangedFile, Comment, Verdict};
use chrono::{DateTime, TimeDelta, Utc};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

/// How long a file verdict for `(repo, pr, head)` is answered from memory
/// before the forge is read again.
pub const VERDICT_HOURS: i64 = 24;

/// The verdict lifetime is spread over this many five-minute steps by PR
/// number, so verdicts settled in one tick expire across six hours of ticks.
pub const VERDICT_SPREAD_STEPS: u64 = 72;

/// How long a PR with both keys marked is left unread before its comment
/// history is checked again.
pub const COMPLETE_MINUTES: i64 = 60;

/// When a verdict settled at `now` for `pr` is read again.
#[must_use]
pub fn verdict_until(pr: u64, now: DateTime<Utc>) -> DateTime<Utc> {
    let spread = i64::try_from(pr % VERDICT_SPREAD_STEPS).unwrap_or(0);
    now + TimeDelta::hours(VERDICT_HOURS) + TimeDelta::minutes(5 * spread)
}

/// What memory holds for a PR at a head under a detector config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recall {
    /// Nothing usable: read the forge.
    Unknown,
    /// The files at this head declare no ratification-by-merge.
    Clear,
    /// They do; these are the files the hold scanned.
    Hold(Vec<ChangedFile>),
    /// They do, and both keys are marked at this head.
    Complete,
}

/// One remembered verdict.
#[derive(Debug)]
struct Entry {
    /// The detector config the verdict was read under.
    hold: ratification::Config,
    /// `None` is Clear; `Some` is Hold, with the files the hold scanned.
    held: Option<Vec<ChangedFile>>,
    /// When the verdict is read again.
    until: DateTime<Utc>,
    /// Both keys were marked at this head, until when.
    complete_until: Option<DateTime<Utc>>,
}

/// The remembered verdicts, by `(repo, pr, head)` (head lowercase).
#[derive(Debug, Default)]
pub struct SettledMemo {
    entries: HashMap<(String, u64, String), Entry>,
}

fn id(repo: &str, pr: u64, head_sha: &str) -> (String, u64, String) {
    (repo.to_string(), pr, head_sha.to_ascii_lowercase())
}

impl SettledMemo {
    /// What is remembered for `(repo, pr, head)` under `hold` at `now`.
    #[must_use]
    pub fn recall(
        &self,
        repo: &str,
        pr: u64,
        head_sha: &str,
        hold: &ratification::Config,
        now: DateTime<Utc>,
    ) -> Recall {
        let Some(entry) = self.entries.get(&id(repo, pr, head_sha)) else {
            return Recall::Unknown;
        };
        if entry.hold != *hold || entry.until <= now {
            return Recall::Unknown;
        }
        match &entry.held {
            None => Recall::Clear,
            Some(_) if entry.complete_until.is_some_and(|u| u > now) => Recall::Complete,
            Some(files) => Recall::Hold(files.clone()),
        }
    }

    /// Remember the verdict of a successfully read file list. An
    /// [`Verdict::Unreadable`] list is not a verdict: it keeps nothing and
    /// drops whatever was kept. Returns whether a verdict was kept.
    pub fn settle(
        &mut self,
        repo: &str,
        pr: u64,
        head_sha: &str,
        hold: &ratification::Config,
        files: &[ChangedFile],
        now: DateTime<Utc>,
    ) -> bool {
        let held = match ratification::scan(files, hold) {
            Verdict::Clear => None,
            // Exactly the files `scan` reads, so the kept list scans to the
            // same verdict.
            Verdict::Hold(_) => Some(
                files
                    .iter()
                    .filter(|f| f.status != "removed" && ratification::is_candidate(f, hold))
                    .cloned()
                    .collect(),
            ),
            Verdict::Unreadable(_) => {
                self.entries.remove(&id(repo, pr, head_sha));
                return false;
            }
        };
        self.entries.insert(
            id(repo, pr, head_sha),
            Entry {
                hold: hold.clone(),
                held,
                until: verdict_until(pr, now),
                complete_until: None,
            },
        );
        true
    }

    /// Remember that both keys are marked at this head. Only a live Hold can
    /// be complete; anything else keeps nothing.
    pub fn complete(&mut self, repo: &str, pr: u64, head_sha: &str, now: DateTime<Utc>) {
        if let Some(entry) = self.entries.get_mut(&id(repo, pr, head_sha)) {
            if entry.held.is_some() && entry.until > now {
                entry.complete_until = Some(now + TimeDelta::minutes(COMPLETE_MINUTES));
            }
        }
    }

    /// Drop expired verdicts and, when `current` is given, `repo`'s verdicts
    /// whose `(pr, head)` is not in it: a closed PR or a replaced head.
    pub fn prune(
        &mut self,
        repo: &str,
        now: DateTime<Utc>,
        current: Option<&HashSet<(u64, String)>>,
    ) {
        self.entries.retain(|(r, pr, head), entry| {
            entry.until > now
                && (r != repo || current.is_none_or(|c| c.contains(&(*pr, head.clone()))))
        });
    }

    /// How many verdicts are kept.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no verdict is kept.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// A [`PrSource`] that answers from [`SettledMemo`] where it can and settles
/// what it reads. It also keeps the `(pr, head)` of every PR its listing
/// served, so a pass can tell a PR the forge no longer lists open at that
/// head from one it merely could not read.
pub(super) struct Remembered<'a> {
    inner: &'a dyn PrSource,
    memory: &'a Mutex<LaneMemory>,
    repo: &'a str,
    lane_session: Option<&'a str>,
    clock: &'a dyn Fn() -> DateTime<Utc>,
    /// `pr -> head` (lowercase) of every PR the listing served this pass.
    heads: RefCell<HashMap<u64, String>>,
    /// PRs answered from memory with no forge read this pass.
    settled: Cell<usize>,
    /// PRs with at least one forge read this pass.
    read: RefCell<HashSet<u64>>,
}

impl<'a> Remembered<'a> {
    pub(super) fn new(
        inner: &'a dyn PrSource,
        memory: &'a Mutex<LaneMemory>,
        repo: &'a str,
        lane_session: Option<&'a str>,
        clock: &'a dyn Fn() -> DateTime<Utc>,
    ) -> Self {
        Self {
            inner,
            memory,
            repo,
            lane_session,
            clock,
            heads: RefCell::default(),
            settled: Cell::new(0),
            read: RefCell::default(),
        }
    }

    /// The `(pr, head)` (head lowercase) of every PR the listing served.
    pub(super) fn listed(&self) -> HashSet<(u64, String)> {
        self.heads
            .borrow()
            .iter()
            .map(|(pr, head)| (*pr, head.clone()))
            .collect()
    }

    /// PRs answered from memory this pass with no forge read.
    pub(super) fn settled(&self) -> usize {
        self.settled.get()
    }

    /// PRs with at least one forge read this pass: a file list (with the
    /// head content it leads to) or a comment history.
    pub(super) fn read(&self) -> usize {
        self.read.borrow().len()
    }

    /// The head `pr` was listed at this pass; `None` when it was not listed
    /// or was listed without one (nothing to key a verdict on).
    fn head_of(&self, pr: u64) -> Option<String> {
        self.heads
            .borrow()
            .get(&pr)
            .filter(|h| !h.is_empty())
            .cloned()
    }
}

impl PrSource for Remembered<'_> {
    fn open_prs(&self) -> Vec<OpenPr> {
        let prs = self.inner.open_prs();
        self.heads.borrow_mut().extend(
            prs.iter()
                .map(|p| (p.number, p.head_sha.to_ascii_lowercase())),
        );
        prs
    }

    fn files(&self, pr: u64, hold: &ratification::Config) -> Result<Vec<ChangedFile>, String> {
        let Some(head) = self.head_of(pr) else {
            self.read.borrow_mut().insert(pr);
            return self.inner.files(pr, hold);
        };
        let now = (self.clock)();
        let recalled = lock(self.memory)
            .settled
            .recall(self.repo, pr, &head, hold, now);
        match recalled {
            // No file to scan is `Clear` to selection: the PR is passed over
            // and its comments are not read.
            Recall::Clear | Recall::Complete => {
                self.settled.set(self.settled.get() + 1);
                return Ok(Vec::new());
            }
            Recall::Hold(files) => return Ok(files),
            Recall::Unknown => {}
        }
        self.read.borrow_mut().insert(pr);
        // An `Err` returns here with nothing kept.
        let files = self.inner.files(pr, hold)?;
        lock(self.memory)
            .settled
            .settle(self.repo, pr, &head, hold, &files, now);
        Ok(files)
    }

    fn trusted_comments(&self, pr: u64) -> Result<Vec<Comment>, String> {
        self.read.borrow_mut().insert(pr);
        // An `Err` returns here with nothing kept.
        let comments = self.inner.trusted_comments(pr)?;
        if let Some(head) = self.head_of(pr) {
            let built_here = self
                .lane_session
                .is_some_and(|lane| builder_sessions(&comments).iter().any(|b| b == lane));
            // The same `block=` identity selection uses, so a PR is settled
            // as complete only when selection would also find it complete.
            let block_id = format!("{}#{}", self.inner.nwo().unwrap_or(""), pr);
            if !built_here && missing_keys(&comments, &head, &block_id).is_empty() {
                lock(self.memory)
                    .settled
                    .complete(self.repo, pr, &head, (self.clock)());
            }
        }
        Ok(comments)
    }

    fn read_failure(&self, pr: u64, path: &str) -> Option<String> {
        self.inner.read_failure(pr, path)
    }

    fn nwo(&self) -> Option<&str> {
        self.inner.nwo()
    }
}
