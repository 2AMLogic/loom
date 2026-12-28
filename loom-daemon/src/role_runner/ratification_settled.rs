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
//! [`ratification::scan_complete`] is a pure function of the files at the PR's head
//! and the hold's detector config, so its verdict for one `(repo, pr, head,
//! base)` under one config is kept in process memory ([`SettledMemo`], inside
//! [`LaneMemory`]) and answered from there ([`Recall`]):
//!
//! - **Clear**: nothing is read for the PR, until its thread moves — an
//!   operator's key request can select even a Clear PR (#17493), so the
//!   comment history is read once whenever the listing's `updated_at` says
//!   something was added to the thread since the last read, and then not
//!   again until it moves once more.
//! - **Hold**: the scanned files are kept, so the file list and head content
//!   are not read again. The comment history still is, on every tick: whether
//!   a key is missing, capped or backed off changes with time, not with the
//!   head.
//! - **Complete**: both keys are marked at this head, even when the files
//!   declare no obligation and an operator requested the reviews. The thread
//!   is read again when it moves or the completion expires. The file verdict
//!   can still be reused.
//!
//! A new head, a retargeted base or a changed detector config is a different
//! question and is read from the forge: `pulls/{n}/files` is `base..head`, so
//! a PR moved to another base without a push changes its own file list while
//! its head stays the same. A PR the listing shows **without a base ref** is
//! never answered from memory, either way: it is kept eligible (its head is
//! known, so dropping it would skip its review), read fresh on every tick,
//! and settles nothing — there is no base to key a verdict on (#15877).
//!
//! A verdict is also read again after
//! [`VERDICT_HOURS`] (plus a per-PR spread, so the PRs a daemon start read
//! together do not all expire in one tick), and a Complete after
//! [`COMPLETE_MINUTES`]: a deleted marker or a changed trust policy heals
//! without a restart. The memory resets with the daemon, so a new build never
//! answers from an older build's verdicts.
//!
//! # Fail closed
//!
//! Only a positively read answer is kept. A file list that could not be
//! read, a candidate file whose head content could not be read
//! ([`Verdict::Unreadable`]), a comment history that could not be read and a
//! PR listed without a head or a base keep nothing, so they are read again on
//! the next tick. A Hold with a key still missing is never Complete. The lane
//! session that built a PR is refused on every tick as before: its PR is not
//! marked Complete under that session.

use super::ratification_attempts::{lock, LaneMemory};
use super::ratification_lane::{
    builder_sessions, missing_keys_with, OpenPr, PrSource, Review, ReviewApps, Settled,
};
use crate::champion_hold::ratification::{self, ChangedFile, Comment, Verdict};
use chrono::{DateTime, TimeDelta, Utc};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

/// How long a file verdict for `(repo, pr, head, base)` is answered from
/// memory before the forge is read again.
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
    /// Both keys are marked at this head.
    Complete,
    /// The files are Clear, but the cached completion expired.
    RefreshThread,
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

/// What a verdict answers for: one PR of one repo, at its head and the base
/// it targets. `base_ref` is `None` when the listing showed no base ref —
/// such a PR is never answered from memory and settles nothing (#15877).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrAt<'a> {
    pub repo: &'a str,
    pub pr: u64,
    pub head_sha: &'a str,
    pub base_ref: Option<&'a str>,
}

impl<'a> PrAt<'a> {
    /// The base as a key holds it: `None` for an absent or blank ref.
    fn base(&self) -> Option<&'a str> {
        self.base_ref.map(str::trim).filter(|b| !b.is_empty())
    }
}

/// The remembered verdicts, by `(repo, pr, head, base)` (head lowercase, the
/// base ref as the forge lists it — a branch name is case-sensitive). A base
/// is always present in a key: a PR listed without one settles nothing.
#[derive(Debug, Default)]
pub struct SettledMemo {
    entries: HashMap<(String, u64, String, String), Entry>,
}

fn id(at: &PrAt<'_>, base: &str) -> (String, u64, String, String) {
    (at.repo.to_string(), at.pr, at.head_sha.to_ascii_lowercase(), base.to_string())
}

impl SettledMemo {
    /// What is remembered for `at` under `hold` at `now`. Without a base
    /// there is nothing to key a verdict on, so the answer is
    /// [`Recall::Unknown`] without a lookup.
    #[must_use]
    pub fn recall(&self, at: &PrAt<'_>, hold: &ratification::Config, now: DateTime<Utc>) -> Recall {
        let Some(base) = at.base() else {
            return Recall::Unknown;
        };
        let Some(entry) = self.entries.get(&id(at, base)) else {
            return Recall::Unknown;
        };
        if entry.hold != *hold || entry.until <= now {
            return Recall::Unknown;
        }
        if entry.complete_until.is_some_and(|u| u > now) {
            return Recall::Complete;
        }
        match &entry.held {
            Some(files) => Recall::Hold(files.clone()),
            None if entry.complete_until.is_some() => Recall::RefreshThread,
            None => Recall::Clear,
        }
    }

    /// Remember the verdict of a successfully read file list. An
    /// [`Verdict::Unreadable`] list is not a verdict: it keeps nothing and
    /// drops whatever was kept. A PR without a base keeps nothing either: it
    /// is read again on every tick. Returns whether a verdict was kept.
    pub fn settle(
        &mut self,
        at: &PrAt<'_>,
        hold: &ratification::Config,
        files: &[ChangedFile],
        now: DateTime<Utc>,
    ) -> bool {
        let held = match ratification::scan_complete(files, hold) {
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
                if let Some(base) = at.base() {
                    self.entries.remove(&id(at, base));
                }
                return false;
            }
        };
        let Some(base) = at.base() else {
            return false;
        };
        self.entries.insert(
            id(at, base),
            Entry {
                hold: hold.clone(),
                held,
                until: verdict_until(at.pr, now),
                complete_until: None,
            },
        );
        true
    }

    /// Remember both keys for a live file verdict at this head.
    pub fn complete(&mut self, at: &PrAt<'_>, now: DateTime<Utc>) {
        let Some(base) = at.base() else {
            return;
        };
        if let Some(entry) = self
            .entries
            .get_mut(&id(at, base))
            .filter(|entry| entry.until > now)
        {
            entry.complete_until = Some(now + TimeDelta::minutes(COMPLETE_MINUTES));
        }
    }

    /// A changed thread can remove or replace a marker without changing
    /// the PR files. Keep the detector verdict and recheck completion.
    fn forget_completion(&mut self, at: &PrAt<'_>) -> bool {
        at.base()
            .and_then(|base| self.entries.get_mut(&id(at, base)))
            .is_some_and(|entry| entry.complete_until.take().is_some())
    }

    /// Drop expired verdicts and, when `current` is given, `repo`'s verdicts
    /// whose `(pr, head, base)` is not in it: a closed PR, a replaced head or
    /// a retargeted base.
    pub fn prune(
        &mut self,
        repo: &str,
        now: DateTime<Utc>,
        current: Option<&HashSet<(u64, String, Option<String>)>>,
    ) {
        self.entries.retain(|(r, pr, head, base), entry| {
            entry.until > now
                && (r != repo
                    || current.is_none_or(|c| c.contains(&(*pr, head.clone(), Some(base.clone())))))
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
/// what it reads. It also keeps the `(pr, head, base)` of every PR its
/// listing served, so a pass can tell a PR the forge no longer lists open at
/// that head and base from one it merely could not read.
pub(super) struct Remembered<'a> {
    inner: &'a dyn PrSource,
    memory: &'a Mutex<LaneMemory>,
    repo: &'a str,
    lane_session: Option<&'a str>,
    clock: &'a dyn Fn() -> DateTime<Utc>,
    /// Which forms of a key's review count (#17858): a PR settles Complete
    /// only when selection, reading the same forms, would find it so.
    apps: &'a ReviewApps,
    /// `pr` -> the formal review history read beside the thread's last
    /// read, or why it could not be (#17858): one review read per comment
    /// read, shared by the settle check and the caller that asks for the
    /// reviews right after it. Never filled under `Comments`, which reads
    /// none.
    reviews: RefCell<HashMap<u64, Result<Vec<Review>, String>>>,
    /// `pr -> (head lowercase, base)` of every PR the listing served this
    /// pass; a blank base is `None`.
    listed: RefCell<HashMap<u64, (String, Option<String>)>>,
    /// `pr` -> the listing's `updated_at` this pass (`None`: the listing
    /// showed none), the signal a Clear PR's thread is read on (#17493).
    updated: RefCell<HashMap<u64, Option<String>>>,
    /// PRs answered from memory with no forge read this pass.
    settled: Cell<usize>,
    /// PRs with at least one forge read this pass.
    read: RefCell<HashSet<u64>>,
    /// `pr` -> what memory answered its file list with this pass, with no
    /// forge read (#17492). Selection reads an empty list for a settled
    /// `Clear` and a settled `Complete` alike; this is what tells them apart.
    answered: RefCell<HashMap<u64, Settled>>,
}

impl<'a> Remembered<'a> {
    pub(super) fn new(
        inner: &'a dyn PrSource,
        memory: &'a Mutex<LaneMemory>,
        repo: &'a str,
        lane_session: Option<&'a str>,
        clock: &'a dyn Fn() -> DateTime<Utc>,
        apps: &'a ReviewApps,
    ) -> Self {
        Self {
            inner,
            memory,
            repo,
            lane_session,
            clock,
            apps,
            reviews: RefCell::default(),
            listed: RefCell::default(),
            updated: RefCell::default(),
            settled: Cell::new(0),
            read: RefCell::default(),
            answered: RefCell::default(),
        }
    }

    /// The `(pr, head)` (head lowercase) of every PR the listing served —
    /// what the attempt ledger and the backoffs are keyed on.
    pub(super) fn listed(&self) -> HashSet<(u64, String)> {
        self.listed
            .borrow()
            .iter()
            .map(|(pr, (head, _))| (*pr, head.clone()))
            .collect()
    }

    /// The `(pr, head, base)` of every PR the listing served — what the
    /// settled verdicts are keyed on.
    pub(super) fn listed_at_bases(&self) -> HashSet<(u64, String, Option<String>)> {
        self.listed
            .borrow()
            .iter()
            .map(|(pr, (head, base))| (*pr, head.clone(), base.clone()))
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

    /// Where `pr` was listed this pass: its head (never blank) and its base
    /// (`None`: the listing showed no base ref, #15877). `None` when it was
    /// not listed or was listed without a head — nothing to key a verdict on.
    fn listed_at(&self, pr: u64) -> Option<(String, Option<String>)> {
        self.listed
            .borrow()
            .get(&pr)
            .filter(|(head, _)| !head.is_empty())
            .cloned()
    }

    /// The listing's `updated_at` for `pr` this pass; `None` when the
    /// listing showed none.
    fn updated_at(&self, pr: u64) -> Option<String> {
        self.updated.borrow().get(&pr).cloned().flatten()
    }
}

impl PrSource for Remembered<'_> {
    fn live_head(&self, pr: u64) -> Result<String, String> {
        self.inner.live_head(pr)
    }

    fn open_prs(&self) -> Vec<OpenPr> {
        let prs = self.inner.open_prs();
        self.listed.borrow_mut().extend(prs.iter().map(|p| {
            (
                p.number,
                (
                    p.head_sha.to_ascii_lowercase(),
                    p.base_ref
                        .as_deref()
                        .map(str::trim)
                        .filter(|b| !b.is_empty())
                        .map(str::to_string),
                ),
            )
        }));
        self.updated
            .borrow_mut()
            .extend(prs.iter().map(|p| (p.number, p.updated_at.clone())));
        prs
    }

    fn files(&self, at: PrAt<'_>, hold: &ratification::Config) -> Result<Vec<ChangedFile>, String> {
        let pr = at.pr;
        if at.head_sha.is_empty() {
            self.read.borrow_mut().insert(pr);
            self.answered.borrow_mut().remove(&pr);
            return Err("the listed PR has no head SHA".to_owned());
        }
        let now = (self.clock)();
        let at = PrAt {
            repo: self.repo,
            ..at
        };
        let thread_moved = self.thread_moved(pr);
        let recalled = {
            let mut memory = lock(self.memory);
            if thread_moved {
                memory.settled.forget_completion(&at);
            }
            let recalled = memory.settled.recall(&at, hold, now);
            if matches!(recalled, Recall::RefreshThread | Recall::Unknown)
                && memory.settled.forget_completion(&at)
            {
                // Even with the same listing timestamp, refresh the thread
                // when its completion or the associated file verdict expires.
                memory.thread_read_at.remove(&(
                    self.repo.to_string(),
                    pr,
                    at.head_sha.to_ascii_lowercase(),
                ));
            }
            recalled
        };
        match recalled {
            // A clear PR may have gained an operator request. Count it as
            // settled only when selection can also skip the thread read.
            Recall::Clear | Recall::Complete => {
                if !thread_moved {
                    self.settled.set(self.settled.get() + 1);
                }
                let verdict = if recalled == Recall::Complete {
                    Settled::Complete
                } else {
                    Settled::Clear
                };
                self.answered.borrow_mut().insert(pr, verdict);
                return Ok(Vec::new());
            }
            Recall::RefreshThread => return Ok(Vec::new()),
            Recall::Hold(files) => return Ok(files),
            Recall::Unknown => {}
        }
        self.read.borrow_mut().insert(pr);
        self.answered.borrow_mut().remove(&pr);
        // An `Err` returns here with nothing kept; so does a PR without a
        // base (`settle` keeps nothing it cannot key).
        let files = self.inner.files(at, hold)?;
        lock(self.memory).settled.settle(&at, hold, &files, now);
        Ok(files)
    }

    fn trusted_comments(&self, pr: u64) -> Result<Vec<Comment>, String> {
        self.read.borrow_mut().insert(pr);
        // Each thread read opens a fresh snapshot: the reviews read beside
        // it (#17858) are read again too, once, and the caller that reads
        // them right after gets that read.
        self.reviews.borrow_mut().remove(&pr);
        // An `Err` returns here with nothing kept.
        let comments = self.inner.trusted_comments(pr)?;
        let Some((head, base)) = self.listed_at(pr) else {
            return Ok(comments);
        };
        let built_here = self
            .lane_session
            .is_some_and(|lane| builder_sessions(&comments).iter().any(|b| b == lane));
        // The same `block=` identity selection uses, so a PR is settled
        // as complete only when selection would also find it complete —
        // under the forms that count (#17858). An unread review history
        // settles nothing: the comments go back, and the caller that reads
        // the reviews beside them gets the failure.
        let block_id = format!("{}#{}", self.inner.nwo().unwrap_or(""), pr);
        let missing = match self.reviews(pr) {
            Ok(reviews) => missing_keys_with(self.apps, &comments, Ok(&reviews), &head, &block_id)?,
            Err(_) => return Ok(comments),
        };
        let requests = super::ratification_request::on_thread(&comments, &head);
        let pending = requests
            .standing
            .iter()
            .any(|request| request.keys.iter().any(|key| missing.contains(key)));
        let memo_key = (self.repo.to_string(), pr, head.clone());
        if pending {
            // Backoff, failed claims and pre-launch refusals can end without
            // changing the listing timestamp. Revisit until every key settles.
            lock(self.memory).thread_read_at.remove(&memo_key);
        } else if let Some(updated) = self.updated_at(pr) {
            lock(self.memory)
                .thread_read_at
                .insert(memo_key, (updated, self.apps.policy_key()));
        }
        // With no base there is nothing to mark complete: the PR is read
        // again next tick.
        if !built_here && missing.is_empty() {
            let at = PrAt {
                repo: self.repo,
                pr,
                head_sha: &head,
                base_ref: base.as_deref(),
            };
            lock(self.memory).settled.complete(&at, (self.clock)());
        }
        Ok(comments)
    }

    fn read_failure(&self, pr: u64, path: &str) -> Option<String> {
        self.inner.read_failure(pr, path)
    }

    /// The formal reviews read beside the thread's last read (#17858), once
    /// per thread read: an empty history under `Comments`, which reads none.
    fn reviews(&self, pr: u64) -> Result<Vec<Review>, String> {
        if !self.apps.reads_reviews() {
            return Ok(Vec::new());
        }
        if let Some(read) = self.reviews.borrow().get(&pr) {
            return read.clone();
        }
        self.read.borrow_mut().insert(pr);
        let read = self.inner.reviews(pr);
        self.reviews.borrow_mut().insert(pr, read.clone());
        read
    }

    fn settled(&self, pr: u64) -> Option<Settled> {
        self.answered.borrow().get(&pr).copied()
    }

    fn nwo(&self) -> Option<&str> {
        self.inner.nwo()
    }

    /// The thread moved unless the PR's comments were last read under the
    /// `updated_at` this pass's listing shows (#17493). A PR never read, or
    /// a listing without `updated_at`, cannot vouch for its own thread.
    fn thread_moved(&self, pr: u64) -> bool {
        let Some(updated) = self.updated_at(pr) else {
            return true;
        };
        let Some((head, _)) = self.listed_at(pr) else {
            return true;
        };
        let read_at = lock(self.memory)
            .thread_read_at
            .get(&(self.repo.to_string(), pr, head))
            .cloned();
        read_at != Some((updated, self.apps.policy_key()))
    }
}
