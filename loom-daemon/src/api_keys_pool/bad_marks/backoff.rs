//! The local, per-key exponential backoff for a Z.ai key's transient
//! refusals (#16600).
//!
//! A 1302-class 429 names no reset, so
//! [`super::super::reset::resolve_cooldown`] falls back to the
//! classification's flat 60 seconds, and a key the provider keeps refusing is
//! probed at that same rate for as long as the refusals last. For one pool
//! provider ([`PROVIDER`]) this module replaces that fallback with a ladder
//! per key: 30, 60, 120, 240, … seconds nominal, ±20 % jitter, never more than
//! 15 minutes ([`super::super::reset::local_backoff_secs`]).
//!
//! # A function of the events, not of their arrival
//!
//! The egress proxy reports two kinds of event about a key, each stamped with
//! the instant the provider answered, in milliseconds: a transient refusal
//! ([`refuse`]) and an admission — a generation request the provider took
//! ([`recover`]). They reach the pool in whatever order the proxy's workers
//! finish; an admission, recorded once its response has streamed, routinely
//! arrives after refusals that came later. So nothing here depends on that
//! order. The streak, each refusal's step and the hold the marks carry are
//! recomputed on every insertion from the set of events, in event time:
//!
//! * **An admission resets the streak of the scopes its success speaks for**
//!   — the store's own rule for a release ([`recovery_covers`]): the
//!   refusals of the class the admitted request ran on, and the account-wide
//!   ones, are dropped when they came before it; they hold nothing and count
//!   for nothing. A refusal of another class is not that success's to prove
//!   over: it stays counted and its hold stands, until it lapses, until a
//!   success on its own class or until a recorded release (#17764). A
//!   refusal in the same millisecond as an admission is *after* it — kept,
//!   counted and held — at every comparison ([`Streak::recover`], [`refuse`],
//!   the bound): of the two errors a tie can cause, probing a key the
//!   provider refused in that instant is the one not to make. It is also how
//!   the store and the fleet's exchange order a refusal against a success in
//!   one second.
//! * **A refusal's step is its place** among the refusals still counted, of
//!   every class, ordered by instant, then model class, then jitter — one
//!   total order, so two refusals in one millisecond rank the same way
//!   whichever is counted first.
//! * **Its hold** ends at its second plus that step's backoff with its own
//!   jitter, drawn once when it is counted and stored with it.
//! * **A class is held** until the latest of its refusals' holds (a later
//!   refusal never holds less: its step is higher and its second no
//!   earlier), unless a recorded release of the scope came after it.
//!
//! A late admission therefore drops the refusals it speaks for and brings
//! the refusals after them back down to their place, and a late refusal
//! moves later ones up; either way the marks are rewritten to the recomputed
//! holds ([`reconcile`]).
//!
//! # Who may shorten a hold
//!
//! The store's automatic writers never shorten a hold, which is what keeps a
//! replay of old evidence from erasing a newer one. The ladder keeps that
//! rule for every hold it did not write. For its own it is the single
//! authority: it records each hold it published ([`Published`]), and a mark
//! still carrying exactly that deadline and instant is its own to rewrite,
//! shorter as well as longer, to what the event set gives. A provider's
//! deadline is never shortened by it: one longer than the ladder's replaced
//! the ladder's mark and stands as written; one the ladder's longer hold
//! covered is kept as that hold's floor ([`absorbed`]) and the ladder never
//! goes below it, until it lapses or an admission after it proves it over.
//! An operator's hold an automatic mark replaced comes back as itself.
//!
//! # Who counts
//!
//! * The proxy sees: it observes each response once, so every [`refuse`]
//!   is a distinct refusal, two in one millisecond included.
//! * The exit-time log pass over a launch the proxy covered **only replays**
//!   ([`replay`]). It knows the proxy's last refusal of a launch by its
//!   second, adds nothing to the set, and asks for the hold the set gives
//!   that refusal's class — so a duplicate is never counted twice, and a
//!   replay can neither shorten nor erase a hold. It writes nothing for a
//!   refusal whose hold has lapsed, that an admission or a release proved
//!   over, or that the bound let go.
//! * A launch the proxy did not cover is **read** ([`logged`]): its log
//!   reports the refusals and the admissions the harness stamped, in one
//!   locked update. A log is read again by every pass that ingests it, so a
//!   refusal is known by the harness's stamp — one already counted at that
//!   millisecond is the same response read again — and the admissions are
//!   recorded as the proxy records them, on the launch's class, so the
//!   events order themselves in time whatever order a pass reads them in.
//! * A recorded release of a scope ([`superseding_release`]: an operator's
//!   `unblock`, a success another path saw) decides whether a hold is
//!   written, never the streak: a refusal it proves over is still counted.
//!
//! # The bound
//!
//! A streak keeps at most [`STREAK_BOUND`] refusals, and only the first
//! [`CAP_STEP`] steps differ — every later one
//! is the cap. Past the bound the oldest refusal *after* those first steps is
//! let go: it is at the cap whatever is counted later, so it is remembered
//! as a count, the range of instants it falls in and, per class, the latest
//! instant (its hold is that second plus the cap). The first steps are never
//! let go. So with refusals only, the result is the same set function at any
//! size. An admission is exact whenever it falls after every refusal let go
//! of the classes it speaks for (they are all dropped, and the refusals
//! after it are all kept); one that falls before some of them — a key
//! refused more than [`STREAK_BOUND`] times since its last admission on that
//! class, and that admission arriving later than the refusals let go —
//! cannot rank what it did not keep, so it keeps them and holds every
//! refusal after them at the cap: never shorter than the exact answer, so a
//! still-refused key never looks fresh. The refusals let go of a class the
//! admission does not speak for stay let go, and that class at the cap.
//! What a streak read from an earlier shape let go is remembered as its
//! range alone, of no known class: no admission before the range's end is
//! exact for it, whatever classes it speaks for, and any past it is.
//!
//! # Storage
//!
//! [`BACKOFF_FILE`] holds every key's streak. It is read and written only
//! here, under the same marks lock as the holds it sizes: an insertion, the
//! marks it rewrites and the streak are one locked update, the marks written
//! first. A daemon that predates the backoff ignores the file and reads the
//! marks array as before. A file from before this shape — refusals with a
//! stored `until`, the bound's `evicted_through_ms`, one `last_success_ms`
//! of no known class — is read and migrated: its marks are not recorded as
//! the ladder's, so they stand until they expire, refusals it had let go
//! keep the key at the cap until an admission is past their end, and its
//! one admission speaks for the account alone, so nothing it would have
//! proved over is held for less. When the file cannot be read the caller
//! marks with the flat default instead, so a key is never left without a
//! hold.
//!
//! A clock stepped backwards leaves an admission in the future, and every
//! refusal of its scope until the clock catches up is before it and holds
//! nothing, as with the store's releases.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::super::classify::Classification;
use super::super::paths::{provider_dir, validate_account};
use super::super::registry::{restrict_dir, write_secret};
use super::super::reset::{self, CooldownSource};
use super::{
    epoch_now, is_registered, lock_registered, normalized_class, read_marks, recovery_covers,
    superseding_release, write_mark_locked, write_marks, BadMark, Horizon, MarkWrite, Writer,
    BACKOFF_FILE,
};

/// The one pool provider whose transient refusals back off.
pub const PROVIDER: &str = "zai";

/// How a hold sized here names itself, in the mark's reason and the
/// operator's detail line.
pub const LABEL: &str = "local Z.ai exponential backoff";

/// The most refusals a key's streak keeps since its latest admission. Far
/// more than the [`CAP_STEP`] that reach the cap: a key at the cap is held
/// for 15 minutes a refusal, so only requests already in flight add to it.
pub(crate) const STREAK_BOUND: usize = 64;

/// The first step whose backoff is the cap for every jitter: the steps
/// before it are the only ones a refusal's exact place changes.
const CAP_STEP: usize = reset::LOCAL_BACKOFF_LADDER_LEN;

/// Whether the local backoff sizes a hold: a plain request rate limit —
/// [`Classification::RateLimited`] — on a Z.ai key, where the provider named
/// no deadline ([`CooldownSource::Default`]). A provider-directed horizon
/// (`Retry-After`, a 1310/1308 reset) keeps its own, and so does every other
/// provider's fallback.
#[must_use]
pub fn applies(provider: &str, classification: Classification, source: CooldownSource) -> bool {
    provider == PROVIDER
        && classification == Classification::RateLimited
        && source == CooldownSource::Default
}

/// What became of one refusal [`refuse`] counted or [`replay`] asked about.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The refusal's class is held: the store's answer for that class's
    /// hold, and this refusal's own hold in seconds.
    Held { mark: MarkWrite, cooldown: u64 },
    /// The refusal's own hold had already ended. The caller writes nothing.
    Lapsed { cooldown: u64 },
    /// The provider admitted a request on the key for this refusal's scope
    /// after it — the proxy saw it, or a release of the scope is recorded.
    /// Nothing is held for it.
    ProvedOver,
    /// The bound let the refusal go: it is at the cap, and its class's hold
    /// already counts it. Nothing more to write.
    Evicted,
    /// [`replay`] only: the ladder never counted a refusal in that second.
    /// The caller decides as it would without a ladder.
    Uninvolved,
}

/// What [`refuse`] or [`replay`] did.
#[derive(Debug)]
pub(crate) struct Refused {
    pub(crate) outcome: Outcome,
    /// Holds of other classes this refusal moved up a step: the marks
    /// written for them.
    pub(crate) resized: Vec<MarkWrite>,
}

impl From<Outcome> for Refused {
    fn from(outcome: Outcome) -> Self {
        Self {
            outcome,
            resized: Vec::new(),
        }
    }
}

/// One thing a launch's log says the provider did with a request on a Z.ai
/// key, stamped by the harness to the millisecond ([`logged`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Logged {
    /// A transient refusal: a rate-limit error event.
    Refused { at_ms: u64 },
    /// A request the provider admitted: one of the launch's, so on its class.
    Admitted { at_ms: u64 },
}

/// Where one refusal sits in the streak's total order: instant, then model
/// class, then jitter.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
struct Key {
    at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    class: Option<String>,
    jitter: i32,
}

/// One transient refusal counted against a key.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Counted {
    /// When the provider's refusal was seen, Unix milliseconds.
    at_ms: u64,
    /// When its own hold ends, Unix seconds: its second plus the jittered
    /// step of its place on the streak. Recomputed on every insertion.
    #[serde(default)]
    until: u64,
    /// The jitter drawn for this refusal, percent, once.
    jitter: i32,
    /// The model class its hold is scoped to; `None` is account-wide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    class: Option<String>,
}

impl Counted {
    fn second(&self) -> u64 {
        self.at_ms / 1000
    }

    fn key(&self) -> Key {
        Key {
            at_ms: self.at_ms,
            class: self.class.clone(),
            jitter: self.jitter,
        }
    }
}

/// The latest instant of a class among the refusals the bound let go.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct EvictedClass {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    class: Option<String>,
    at_ms: u64,
}

/// The provider admitted a request on one scope of the key, stamped with the
/// instant it answered, in milliseconds.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
struct Admission {
    /// The class the admitted request ran on; `None` is a success with no
    /// known class, which speaks only for the account as a whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    class: Option<String>,
    /// When the provider admitted it, Unix milliseconds.
    at_ms: u64,
}

impl Admission {
    /// Whether this admission proves a refusal of `class`, seen at `at_ms`,
    /// over: it speaks for that class — the store's rule for a release —
    /// and the refusal came strictly before it.
    fn proves(&self, class: Option<&str>, at_ms: u64) -> bool {
        at_ms < self.at_ms && recovery_covers(self.class.as_deref(), class)
    }
}

/// Whether any of a key's admissions proves a refusal of `class` seen at
/// `at_ms` over ([`Admission::proves`]).
fn proved_over(admitted: &[Admission], class: Option<&str>, at_ms: u64) -> bool {
    admitted
        .iter()
        .any(|admission| admission.proves(class, at_ms))
}

/// A hold the ladder wrote and still owns: the mark of `class` carrying
/// exactly this deadline and instant is the ladder's to rewrite.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Published {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    class: Option<String>,
    resets_at: u64,
    observed_at: u64,
    /// The longest deadline another automatic writer asked for on this
    /// scope that the ladder's hold covered — a provider's directive — which
    /// the ladder never shortens below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    floor: Option<Floor>,
}

/// Another writer's deadline a ladder hold covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Floor {
    resets_at: u64,
    observed_at: u64,
}

/// One key's streak: the refusals counted since the admissions that speak
/// for their classes, what the bound let go of them, and the holds the
/// ladder published.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Streak {
    /// Counted refusals in [`Key`] order; at most [`STREAK_BOUND`].
    #[serde(default)]
    refusals: Vec<Counted>,
    /// Per scope, the latest admission seen on the key, in class order: the
    /// refusals of the classes each speaks for and came after are dropped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    admitted: Vec<Admission>,
    /// Refusals since that admission the bound has let go.
    #[serde(default)]
    evicted: usize,
    /// While refusals are let go: how many kept refusals are ordered before
    /// all of them — the ones whose exact step is known.
    #[serde(default, skip_serializing_if = "is_zero")]
    head: usize,
    /// The first and last of the refusals let go, in [`Key`] order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evicted_from: Option<Key>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evicted_through: Option<Key>,
    /// Per class, the latest refusal let go: it holds its class at the cap.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    evicted_classes: Vec<EvictedClass>,
    /// The holds the ladder wrote and still owns, one per class.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    published: Vec<Published>,
    /// The bound's single instant before this shape: read to migrate, never
    /// written.
    #[serde(default, rename = "evicted_through_ms", skip_serializing)]
    legacy_evicted_through_ms: Option<u64>,
    /// The key's single latest admission before this shape, of a class it
    /// did not record: read to migrate, never written.
    #[serde(default, rename = "last_success_ms", skip_serializing)]
    legacy_last_success_ms: Option<u64>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

impl Streak {
    /// Read a streak written before this shape: refusals it had let go were
    /// its oldest, of unknown class, so every kept refusal is held at the
    /// cap — never shorter than it was — and the bound stands until an
    /// admission is past their end, of any class ([`Streak::recover`]). Its
    /// one admission names no class, so it speaks for the account alone: a
    /// refusal of a named class it would have proved over is counted
    /// instead, and holds.
    fn migrate(&mut self) {
        let legacy = self.legacy_evicted_through_ms.take();
        if self.evicted > 0 && self.evicted_through.is_none() {
            self.head = 0;
            self.evicted_from = Some(Key {
                at_ms: 0,
                class: None,
                jitter: i32::MIN,
            });
            self.evicted_through = Some(Key {
                at_ms: legacy.unwrap_or(0),
                class: None,
                jitter: i32::MAX,
            });
        }
        if let Some(at_ms) = self.legacy_last_success_ms.take() {
            if self.admitted.is_empty() {
                self.admitted.push(Admission { class: None, at_ms });
            }
        }
    }

    /// Whether an admission on the key proves a refusal of `class`, seen at
    /// `at_ms`, over: one speaks for that class and came strictly after it.
    /// The one tie-break, used everywhere.
    fn proves_over(&self, class: Option<&str>, at_ms: u64) -> bool {
        proved_over(&self.admitted, class, at_ms)
    }

    /// The latest admission that speaks for `class`, Unix milliseconds.
    fn admitted_for(&self, class: Option<&str>) -> Option<u64> {
        self.admitted
            .iter()
            .filter(|admission| recovery_covers(admission.class.as_deref(), class))
            .map(|admission| admission.at_ms)
            .max()
    }

    /// Whether a refusal stamped at `at_ms` is already counted. The proxy
    /// sees each response once; a log is read again and again, and the
    /// harness's stamp is what tells the same response read twice from a
    /// second one.
    fn keeps(&self, at_ms: u64) -> bool {
        self.refusals.iter().any(|counted| counted.at_ms == at_ms)
    }

    /// Whether the bound has let go of a refusal seen in the second of
    /// `at_ms`: it is at the cap, and its class's hold already counts it.
    fn let_go(&self, at_ms: u64) -> bool {
        let seen = at_ms / 1000;
        self.evicted > 0
            && self
                .evicted_from
                .as_ref()
                .is_some_and(|from| from.at_ms / 1000 <= seen)
            && self
                .evicted_through
                .as_ref()
                .is_some_and(|through| seen <= through.at_ms / 1000)
    }

    /// Count `counted`, which the latest admission does not prove over.
    /// Whether it is kept — `false` when the bound let it go at once.
    fn insert(&mut self, counted: Counted) -> bool {
        let key = counted.key();
        let copies = |refusals: &[Counted]| refusals.iter().filter(|c| c.key() == key).count();
        let before = copies(&self.refusals);
        let at = self.refusals.partition_point(|c| c.key() <= key);
        if self.evicted > 0 {
            if self.evicted_from.as_ref().is_some_and(|from| key < *from) {
                // Before everything let go: one of the steps known exactly.
                self.refusals.insert(at, counted);
                self.head += 1;
                if self.head > CAP_STEP {
                    // The last of them is now at the cap: let it go.
                    self.head = CAP_STEP;
                    let moved = self.refusals.remove(CAP_STEP);
                    self.evict(moved);
                }
            } else if self
                .evicted_through
                .as_ref()
                .is_some_and(|through| key <= *through)
            {
                // Among the refusals let go, and at the cap like them.
                self.evict(counted);
                return false;
            } else {
                self.refusals.insert(at, counted);
            }
        } else {
            self.refusals.insert(at, counted);
        }
        while self.refusals.len() > STREAK_BOUND {
            if self.evicted == 0 {
                self.head = CAP_STEP.min(self.refusals.len());
            }
            let gone = self.refusals.remove(self.head);
            self.evict(gone);
        }
        copies(&self.refusals) > before
    }

    fn evict(&mut self, counted: Counted) {
        let key = counted.key();
        self.evicted = self.evicted.saturating_add(1);
        if self.evicted_from.as_ref().is_none_or(|from| key < *from) {
            self.evicted_from = Some(key.clone());
        }
        if self
            .evicted_through
            .as_ref()
            .is_none_or(|through| key > *through)
        {
            self.evicted_through = Some(key);
        }
        match self
            .evicted_classes
            .iter_mut()
            .find(|e| e.class == counted.class)
        {
            Some(latest) => latest.at_ms = latest.at_ms.max(counted.at_ms),
            None => {
                self.evicted_classes.push(EvictedClass {
                    class: counted.class,
                    at_ms: counted.at_ms,
                });
                self.evicted_classes.sort_by(|a, b| a.class.cmp(&b.class));
            }
        }
    }

    /// The provider admitted a request on `admitted`'s scope. Whether the
    /// streak changed: an admission no later than that scope's latest one
    /// changes nothing.
    ///
    /// The kept refusals it proves over are dropped, wherever they sit among
    /// the others; the refusals that remain are re-ranked. So are the ones
    /// the bound let go of the classes it speaks for, each by its latest
    /// instant. Once none is left, and the last of everything let go is
    /// proved over as well — all a streak read from an earlier shape knows
    /// of what it let go ([`Streak::migrate`]) — the bound is exact again
    /// and forgotten. The bound keeps the rest as it was: a refusal it
    /// cannot rank again is never held for less.
    fn recover(&mut self, admitted: Admission) -> bool {
        match self.admitted.iter_mut().find(|a| a.class == admitted.class) {
            Some(latest) if latest.at_ms >= admitted.at_ms => return false,
            Some(latest) => latest.at_ms = admitted.at_ms,
            None => {
                self.admitted.push(admitted);
                self.admitted.sort();
            }
        }
        let proved = |class: Option<&str>, at_ms: u64| proved_over(&self.admitted, class, at_ms);
        if self.evicted > 0 {
            self.evicted_classes
                .retain(|latest| !proved(latest.class.as_deref(), latest.at_ms));
            // The last refusal let go decides too. A streak of this shape
            // records its class, so it is proved over whenever that class's
            // latest is. One read from an earlier shape knows what it let go
            // as a range of no class, ending there: no admission before
            // that end is exact for it, whatever classes are recorded since
            // and proved over (#17772).
            let past_end = self
                .evicted_through
                .as_ref()
                .is_none_or(|through| proved(through.class.as_deref(), through.at_ms));
            if self.evicted_classes.is_empty() && past_end {
                // Exact: every refusal let go came before an admission that
                // speaks for it.
                self.evicted = 0;
                self.head = 0;
                self.evicted_from = None;
                self.evicted_through = None;
                self.refusals
                    .retain(|counted| !proved(counted.class.as_deref(), counted.at_ms));
                return true;
            }
            let head = self.head.min(self.refusals.len());
            let dropped = self.refusals[..head]
                .iter()
                .filter(|counted| proved(counted.class.as_deref(), counted.at_ms))
                .count();
            self.head -= dropped;
        }
        self.refusals
            .retain(|counted| !proved(counted.class.as_deref(), counted.at_ms));
        true
    }

    /// The step of the kept refusal at `index`.
    fn step(&self, index: usize) -> usize {
        if self.evicted > 0 && index >= self.head {
            index.max(CAP_STEP)
        } else {
            index
        }
    }

    /// Recompute every kept refusal's own hold from its place.
    fn size(&mut self) {
        for index in 0..self.refusals.len() {
            let step = self.step(index);
            let counted = &mut self.refusals[index];
            counted.until = counted
                .second()
                .saturating_add(reset::local_backoff_secs(step, counted.jitter));
        }
    }

    /// Each class's hold as the events give it: the deadline and the second
    /// of the refusal that sets it.
    fn class_holds(&self) -> BTreeMap<Option<String>, (u64, u64)> {
        let mut holds: BTreeMap<Option<String>, (u64, u64)> = BTreeMap::new();
        let refusals = self
            .refusals
            .iter()
            .map(|counted| (counted.class.clone(), counted.until, counted.second()));
        let evicted = self.evicted_classes.iter().map(|latest| {
            let second = latest.at_ms / 1000;
            let until = second.saturating_add(reset::local_backoff_secs(CAP_STEP, 0));
            (latest.class.clone(), until, second)
        });
        for (class, until, second) in refusals.chain(evicted) {
            let held = holds.entry(class).or_insert((until, second));
            *held = (*held).max((until, second));
        }
        holds
    }
}

/// Record the transient refusal of the Z.ai key `name` that the egress proxy
/// saw at `observed_at_ms`, recompute the key's holds and write them — one
/// locked update of the streak and the marks.
///
/// Every call is a distinct refusal: the proxy sees each response once, and
/// two in the same millisecond are two refusals. A stronger active mark — an
/// exhaustion, an operator's — is preserved while the streak still counts
/// the refusal.
///
/// # Errors
/// An unregistered account, a pool file that cannot be read, or a write that
/// fails. The caller then marks as it would without a ladder.
pub(crate) fn refuse(
    root: &Path,
    name: &str,
    model_class: Option<&str>,
    observed_at_ms: u64,
    reason: &str,
) -> Result<Refused, String> {
    refuse_jittered(root, name, model_class, observed_at_ms, reason, random_jitter)
}

/// [`refuse`] with the caller's jitter draw.
pub(crate) fn refuse_jittered(
    root: &Path,
    name: &str,
    model_class: Option<&str>,
    observed_at_ms: u64,
    reason: &str,
    jitter: impl Fn() -> i32,
) -> Result<Refused, String> {
    validate_account(name)?;
    let class = normalized_class(model_class)?;
    let seen = observed_at_ms / 1000;
    let _lock = lock_registered(root, PROVIDER, name)?;
    let mut streaks = read_streaks(root, PROVIDER)?;
    let streak = streaks.entry(name.to_owned()).or_default();
    if streak.proves_over(class.as_deref(), observed_at_ms) {
        return Ok(Outcome::ProvedOver.into());
    }
    let counted = Counted {
        at_ms: observed_at_ms,
        until: 0,
        jitter: jitter(),
        class: class.clone(),
    };
    let key = counted.key();
    let kept = streak.insert(counted);
    streak.size();
    // This refusal's own hold; of identical refusals, the later step's.
    let own_until = kept.then(|| {
        streak
            .refusals
            .iter()
            .filter(|counted| counted.key() == key)
            .map(|counted| counted.until)
            .max()
            .unwrap_or(0)
    });
    let mut written = reconcile(root, name, streak, reason)?;
    write_streaks(root, PROVIDER, &streaks)?;
    let own = written.remove(&class).flatten();
    let resized = written
        .into_values()
        .flatten()
        .filter(|write| matches!(write, MarkWrite::Written(_)))
        .collect();
    let outcome = if superseding_release(root, PROVIDER, name, class.as_deref(), seen).is_some() {
        Outcome::ProvedOver
    } else {
        match own_until {
            None => Outcome::Evicted,
            Some(until) if until <= epoch_now() => Outcome::Lapsed {
                cooldown: until.saturating_sub(seen),
            },
            Some(until) => held(own, until - seen),
        }
    };
    Ok(Refused { outcome, resized })
}

/// The outcome for a refusal whose own hold lasts `cooldown` more seconds,
/// given its class's write.
fn held(write: Option<MarkWrite>, cooldown: u64) -> Outcome {
    match write {
        Some(mark @ (MarkWrite::Written(_) | MarkWrite::AlreadyCovered(_))) => {
            Outcome::Held { mark, cooldown }
        }
        Some(MarkWrite::Superseded(_)) => Outcome::ProvedOver,
        None => Outcome::Lapsed { cooldown },
    }
}

/// The exit-time log pass's replay of the refusal the proxy recorded for a
/// launch, known by its second `observed_at` (the launch log's
/// `bad_marked_at`). Adds nothing to the key's events.
///
/// A refusal the ladder counted in that second is answered with its class's
/// hold as the events give it — the store's answer, which is the mark the
/// ladder already wrote — and its own hold's length; nothing while that hold
/// has lapsed. One the provider has since admitted the key over, or that the
/// bound let go, writes nothing. Any other refusal is
/// [`Outcome::Uninvolved`]: the ladder never counted it.
///
/// # Errors
/// As [`refuse`]: the caller then marks as it would without a ladder.
pub(crate) fn replay(
    root: &Path,
    name: &str,
    observed_at: u64,
    reason: &str,
) -> Result<Refused, String> {
    validate_account(name)?;
    let _lock = lock_registered(root, PROVIDER, name)?;
    let mut streaks = read_streaks(root, PROVIDER)?;
    let read = streaks.clone();
    let Some(streak) = streaks.get_mut(name) else {
        return Ok(Outcome::Uninvolved.into());
    };
    let recorded = streak
        .refusals
        .iter()
        .filter(|counted| counted.second() == observed_at)
        .max_by_key(|counted| counted.until)
        .cloned();
    let outcome = match recorded {
        Some(counted)
            if superseding_release(root, PROVIDER, name, counted.class.as_deref(), observed_at)
                .is_some() =>
        {
            Outcome::ProvedOver
        }
        Some(counted) if counted.until <= epoch_now() => Outcome::Lapsed {
            cooldown: counted.until.saturating_sub(observed_at),
        },
        Some(counted) => {
            let mut written = reconcile(root, name, streak, reason)?;
            if streaks != read {
                write_streaks(root, PROVIDER, &streaks)?;
            }
            held(written.remove(&counted.class).flatten(), counted.until - observed_at)
        }
        // Nothing of that second is kept: an admission or the bound says why.
        None => unanswered(streak, observed_at),
    };
    Ok(outcome.into())
}

/// The outcome for a refusal seen in second `observed_at` of which the
/// streak keeps no refusal. A refusal the ladder counted that no admission
/// proved over is kept, so what is left is: proved over — an admission on
/// the key is in or after its second (the replay does not know the refusal's
/// class; the answer writes nothing either way); the bound let it go, and
/// the class's hold already counts it; or — a [`replay`] only — the ladder
/// never counted it.
fn unanswered(streak: &Streak, observed_at: u64) -> Outcome {
    let at_ms = observed_at.saturating_mul(1000);
    if streak
        .admitted
        .iter()
        .any(|admission| admission.at_ms >= at_ms)
    {
        Outcome::ProvedOver
    } else if streak.let_go(at_ms) {
        Outcome::Evicted
    } else {
        Outcome::Uninvolved
    }
}

/// A launch log's report of one launch on the Z.ai key `name`: the refusals
/// and admissions the harness stamped ([`Logged`]), in the log's order, as
/// one locked update of the streak and the marks — the launch-log ingest
/// path (#16600), for a launch the egress proxy did not cover. What became
/// of the log's latest refusal; `None` when it quotes none, or for an
/// account no longer registered.
///
/// A log is read, not seen: every pass that ingests it reads the same lines
/// again. So a refusal is known by the harness's stamp, never by its text —
/// two `1302` bodies are byte-identical — and one already counted at that
/// millisecond is the same response read again: it is asked for its hold
/// and counts nothing more; its jitter was drawn when it was first counted.
/// One the bound has let go stays let go. An admission is [`recover`]'s
/// event on `model_class` — the one class a launch runs on — so the log's
/// class's refusals before it are dropped whichever order a pass reads them
/// in, and a hold of another class is left as it is.
///
/// # Errors
/// As [`refuse`]: the caller then marks as it would without a ladder.
pub(crate) fn logged(
    root: &Path,
    name: &str,
    model_class: Option<&str>,
    events: &[Logged],
    reason: &str,
) -> Result<Option<Refused>, String> {
    logged_jittered(root, name, model_class, events, reason, random_jitter)
}

/// [`logged`] with the caller's jitter draw, for each refusal it counts.
pub(crate) fn logged_jittered(
    root: &Path,
    name: &str,
    model_class: Option<&str>,
    events: &[Logged],
    reason: &str,
    jitter: impl Fn() -> i32,
) -> Result<Option<Refused>, String> {
    validate_account(name)?;
    if events.is_empty() {
        return Ok(None);
    }
    let class = normalized_class(model_class)?;
    if !provider_dir(root, PROVIDER).exists() {
        return Ok(None);
    }
    // As [`recover`] takes it: a completed run of an account removed while
    // it was live has no streak to keep and is not an error.
    let _lock = super::MkdirLock::acquire(&super::lock_path(root, PROVIDER))
        .map_err(|e| format!("cannot lock bad-marks file: {e}"))?;
    if !is_registered(root, PROVIDER, name)? {
        return Ok(None);
    }
    let mut streaks = read_streaks(root, PROVIDER)?;
    let read = streaks.clone();
    let streak = streaks.entry(name.to_owned()).or_default();
    for event in events {
        match *event {
            Logged::Admitted { at_ms } => {
                streak.recover(Admission {
                    class: class.clone(),
                    at_ms,
                });
            }
            Logged::Refused { at_ms } => {
                // Nothing new: counted already, let go already, or proved
                // over by an admission already recorded. Nothing is added,
                // and no hold is drawn anew.
                if streak.proves_over(class.as_deref(), at_ms)
                    || streak.keeps(at_ms)
                    || streak.let_go(at_ms)
                {
                    continue;
                }
                streak.insert(Counted {
                    at_ms,
                    until: 0,
                    jitter: jitter(),
                    class: class.clone(),
                });
            }
        }
    }
    // The latest refusal in time, whichever order the log listed them in.
    let Some(last) = events
        .iter()
        .filter_map(|event| match *event {
            Logged::Refused { at_ms } => Some(at_ms),
            Logged::Admitted { .. } => None,
        })
        .max()
    else {
        if read.get(name) == Some(&*streak) {
            return Ok(None);
        }
        streak.size();
        reconcile(root, name, streak, reason)?;
        write_streaks(root, PROVIDER, &streaks)?;
        return Ok(None);
    };
    streak.size();
    let seen = last / 1000;
    // The last refusal's own hold; of identical refusals, the later step's.
    let recorded = streak
        .refusals
        .iter()
        .filter(|counted| counted.at_ms == last)
        .max_by_key(|counted| counted.until)
        .cloned();
    let mut written = reconcile(root, name, streak, reason)?;
    let own = recorded
        .as_ref()
        .and_then(|counted| written.remove(&counted.class))
        .flatten();
    let resized = written
        .into_values()
        .flatten()
        .filter(|write| matches!(write, MarkWrite::Written(_)))
        .collect();
    let outcome = match recorded {
        Some(counted)
            if superseding_release(root, PROVIDER, name, counted.class.as_deref(), seen)
                .is_some() =>
        {
            Outcome::ProvedOver
        }
        Some(counted) if counted.until <= epoch_now() => Outcome::Lapsed {
            cooldown: counted.until.saturating_sub(seen),
        },
        Some(counted) => held(own, counted.until - seen),
        None => unanswered(streak, seen),
    };
    write_streaks(root, PROVIDER, &streaks)?;
    Ok(Some(Refused { outcome, resized }))
}

/// Whether an automatic mark on the Z.ai account `name` was seen at
/// `observed_at`: a writer without a ladder (a provider-directed horizon at
/// the proxy) has already recorded that response with a horizon of its own.
///
/// # Errors
/// A marks file that cannot be read.
pub(crate) fn marked_elsewhere(root: &Path, name: &str, observed_at: u64) -> Result<bool, String> {
    Ok(read_marks(root, PROVIDER)?
        .iter()
        .any(|mark| mark.name == name && mark.observed_at == Some(observed_at)))
}

/// The provider admitted a request on the Z.ai key `name`, running
/// `model_class` (`None`: no known class, which speaks only for the account
/// as a whole), at `observed_at_ms`: the refusals that success speaks for —
/// its own class's, and the account-wide ones — are dropped, the ones that
/// remain take their steps from the first again, and the holds are rewritten
/// to match — shortened, where only the dropped refusals made them long. A
/// hold on another class is not this success's to release, and stands. The
/// admission is recorded even for a key with no streak yet, so a refusal of
/// that class seen before it and counted later is proved over. Writes
/// nothing for an account no longer registered, or when the admission
/// changes nothing.
///
/// # Errors
/// An unusable model class, a backoff file that cannot be read, or a write
/// that fails. The streak and the holds then stand, which can only hold the
/// key longer.
pub(crate) fn recover(
    root: &Path,
    name: &str,
    model_class: Option<&str>,
    observed_at_ms: u64,
) -> Result<(), String> {
    validate_account(name)?;
    let class = normalized_class(model_class)?;
    if !provider_dir(root, PROVIDER).exists() {
        return Ok(());
    }
    // The marks lock, not [`lock_registered`]: an account removed while a
    // launch of it was still running has no streak to keep, and must not
    // turn its release into an error.
    let _lock = super::MkdirLock::acquire(&super::lock_path(root, PROVIDER))
        .map_err(|e| format!("cannot lock bad-marks file: {e}"))?;
    if !is_registered(root, PROVIDER, name)? {
        return Ok(());
    }
    let mut streaks = read_streaks(root, PROVIDER)?;
    let streak = streaks.entry(name.to_owned()).or_default();
    if !streak.recover(Admission {
        class,
        at_ms: observed_at_ms,
    }) {
        return Ok(());
    }
    streak.size();
    let reason = format!(
        "{} (classified at the egress proxy; {LABEL})",
        Classification::RateLimited.label()
    );
    reconcile(root, name, streak, &reason)?;
    write_streaks(root, PROVIDER, &streaks)
}

/// Bring `name`'s marks in line with `streak` — the one place a backoff hold
/// is written, lengthened or shortened. Per class, the store's answer, or
/// `None` when the ladder holds nothing there.
///
/// Called under the marks lock, with `streak` already holding the
/// insertion; the caller writes the streak afterwards.
fn reconcile(
    root: &Path,
    name: &str,
    streak: &mut Streak,
    reason: &str,
) -> Result<BTreeMap<Option<String>, Option<MarkWrite>>, String> {
    let now = epoch_now();
    let holds = streak.class_holds();
    let mut classes: Vec<Option<String>> = holds
        .keys()
        .cloned()
        .chain(streak.published.iter().map(|p| p.class.clone()))
        .collect();
    classes.sort();
    classes.dedup();
    let mut written = BTreeMap::new();
    for class in classes {
        let wanted = holds.get(&class).copied().filter(|&(until, seen)| {
            until > now
                && superseding_release(root, PROVIDER, name, class.as_deref(), seen).is_none()
        });
        let published = streak
            .published
            .iter()
            .position(|p| p.class == class)
            .map(|at| streak.published.remove(at));
        let scope = Scope {
            root,
            name,
            reason,
            class: class.clone(),
            now,
            admitted: streak
                .admitted_for(class.as_deref())
                .map(|at_ms| at_ms / 1000),
        };
        let (write, owned) = scope.reconcile(wanted, published)?;
        streak.published.extend(owned);
        written.insert(class, write);
    }
    streak.published.sort_by(|a, b| a.class.cmp(&b.class));
    Ok(written)
}

/// One class of one key, as [`reconcile`] rewrites it.
struct Scope<'a> {
    root: &'a Path,
    name: &'a str,
    reason: &'a str,
    class: Option<String>,
    now: u64,
    /// The second of the latest admission that speaks for this class: a
    /// floor seen before it is proved over.
    admitted: Option<u64>,
}

impl Scope<'_> {
    /// Write the ladder's `wanted` hold (deadline, second) for this class:
    /// the store's answer, and the hold the ladder owns afterwards.
    fn reconcile(
        &self,
        wanted: Option<(u64, u64)>,
        published: Option<Published>,
    ) -> Result<(Option<MarkWrite>, Option<Published>), String> {
        let mut marks = read_marks(self.root, PROVIDER)?;
        let at = marks.iter().position(|mark| {
            mark.name == self.name && mark.model_class == self.class && mark.is_active_at(self.now)
        });
        let owned = match (at, published) {
            (Some(at), Some(published))
                if marks[at].resets_at == Some(published.resets_at)
                    && marks[at].observed_at == Some(published.observed_at) =>
            {
                Some((at, published))
            }
            _ => None,
        };
        let Some((at, published)) = owned else {
            return self.claim(wanted, at.map(|at| marks[at].clone()));
        };
        // The ladder's own hold: rewrite it to the events' answer, never
        // below the floor another writer's covered deadline left.
        let floor = published.floor.filter(|floor| {
            floor.resets_at > self.now && self.admitted.is_none_or(|a| floor.observed_at >= a)
        });
        let target = [wanted, floor.map(|f| (f.resets_at, f.observed_at))]
            .into_iter()
            .flatten()
            .reduce(|(until, seen), (other, other_seen)| (until.max(other), seen.max(other_seen)));
        if target == Some((published.resets_at, published.observed_at)) {
            let kept = Published { floor, ..published };
            return Ok((Some(MarkWrite::AlreadyCovered(marks[at].clone())), Some(kept)));
        }
        let operator = marks[at]
            .operator
            .clone()
            .filter(|held| held.is_active_at(self.now));
        let outlasts = |until: u64| {
            operator
                .as_ref()
                .is_some_and(|held| held.resets_at.is_none_or(|reset| reset >= until))
        };
        match target {
            Some((until, seen)) if !outlasts(until) => {
                let mark = &mut marks[at];
                mark.resets_at = Some(until);
                mark.observed_at = Some(seen);
                mark.marked_at = self.now;
                mark.operator = operator;
                let rewritten = mark.clone();
                write_marks(self.root, PROVIDER, &marks)?;
                let owned = Published {
                    class: self.class.clone(),
                    resets_at: until,
                    observed_at: seen,
                    floor,
                };
                Ok((Some(MarkWrite::Written(rewritten)), Some(owned)))
            }
            _ => {
                // Nothing of the ladder's hold is left, or an operator's
                // hold it replaced outlasts what is: that hold comes back.
                marks.remove(at);
                let restored = operator.map(|held| *held);
                marks.extend(restored.clone());
                marks.sort_by(|a, b| {
                    a.name
                        .cmp(&b.name)
                        .then_with(|| a.model_class.cmp(&b.model_class))
                });
                write_marks(self.root, PROVIDER, &marks)?;
                Ok((restored.map(MarkWrite::AlreadyCovered), None))
            }
        }
    }

    /// The class carries no hold the ladder owns: ask for `wanted` through
    /// the store's never-shorten write, as any automatic writer does. The
    /// ladder owns what that writes; an active automatic mark of another
    /// writer it replaces or refreshes, `before`, becomes the floor.
    fn claim(
        &self,
        wanted: Option<(u64, u64)>,
        before: Option<BadMark>,
    ) -> Result<(Option<MarkWrite>, Option<Published>), String> {
        let Some((until, seen)) = wanted else {
            return Ok((None, None));
        };
        let write = write_mark_locked(
            self.root,
            PROVIDER,
            self.name,
            self.reason,
            Horizon::Until(until),
            self.class.clone(),
            Writer::Automatic { observed_at: seen },
        )?;
        let owned = match &write {
            MarkWrite::Written(mark) => {
                mark.resets_at
                    .zip(mark.observed_at)
                    .map(|(resets_at, observed_at)| Published {
                        class: self.class.clone(),
                        resets_at,
                        observed_at,
                        floor: before.and_then(|other| {
                            Some(Floor {
                                resets_at: other.resets_at?,
                                observed_at: other.observed_at?,
                            })
                        }),
                    })
            }
            MarkWrite::AlreadyCovered(_) | MarkWrite::Superseded(_) => None,
        };
        Ok((Some(write), owned))
    }
}

/// Another automatic writer asked for `wanted` on `name`'s `class`, seen at
/// `seen`, and the active mark — deadline `have`, instant `had_seen` — was
/// judged to cover it; the mark now carries `observed_at`. If that mark is
/// a hold the ladder owns, the deadline it covered becomes the hold's floor,
/// so the ladder never shortens below a provider's directive.
///
/// For the store's write path, under the marks lock. Best effort: while the
/// backoff file cannot be read the ladder rewrites nothing at all; a floor
/// that cannot be written is logged.
pub(super) fn absorbed(
    root: &Path,
    name: &str,
    class: Option<&str>,
    (have, had_seen): (u64, u64),
    (wanted, seen): (u64, u64),
    observed_at: u64,
) {
    let Ok(mut streaks) = read_streaks(root, PROVIDER) else {
        return;
    };
    let Some(published) = streaks.get_mut(name).and_then(|streak| {
        streak.published.iter_mut().find(|p| {
            p.class.as_deref() == class && p.resets_at == have && p.observed_at == had_seen
        })
    }) else {
        return;
    };
    let covered = Floor {
        resets_at: wanted.min(have),
        observed_at: seen,
    };
    published.floor = Some(match published.floor {
        Some(floor) if (floor.resets_at, floor.observed_at) >= (covered.resets_at, seen) => floor,
        _ => covered,
    });
    published.observed_at = observed_at;
    if let Err(error) = write_streaks(root, PROVIDER, &streaks) {
        log::warn!("api-keys pool: {PROVIDER}/{name} backoff floor not recorded ({error})");
    }
}

/// Drop `name`'s streak, for `registry::remove` under the marks lock: an
/// account registered later under the same name starts clean. Whether the
/// file changed.
///
/// # Errors
/// A backoff file that cannot be read or rewritten.
pub(super) fn forget(root: &Path, provider: &str, name: &str) -> Result<bool, String> {
    if provider != PROVIDER {
        return Ok(false);
    }
    let mut streaks = read_streaks(root, provider)?;
    if streaks.remove(name).is_none() {
        return Ok(false);
    }
    write_streaks(root, provider, &streaks)?;
    Ok(true)
}

/// Where `provider`'s streaks live, whether or not the file exists yet.
pub(super) fn path(root: &Path, provider: &str) -> PathBuf {
    provider_dir(root, provider).join(BACKOFF_FILE)
}

/// Every key's streak for `provider`. No file means none.
///
/// Unlike [`read_marks`], an unusable file is not a reason to hold a key: the
/// caller then marks with the default cooldown. A file that exists but cannot
/// be read is still an error, so it is never replaced by a shorter one.
fn read_streaks(root: &Path, provider: &str) -> Result<BTreeMap<String, Streak>, String> {
    let file = path(root, provider);
    let body = match std::fs::read_to_string(&file) {
        Ok(body) => body,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("cannot read {} ({:?})", file.display(), e.kind())),
    };
    let mut streaks: BTreeMap<String, Streak> = serde_json::from_str(&body).map_err(|e| {
        format!(
            "{} is not a valid backoff file ({:?} error at line {}, column {}); the backoff \
             streaks for provider {provider:?} are unknown. Repair the JSON, or delete the file \
             to start every key's streak again",
            file.display(),
            e.classify(),
            e.line(),
            e.column()
        )
    })?;
    streaks.values_mut().for_each(Streak::migrate);
    Ok(streaks)
}

fn write_streaks(
    root: &Path,
    provider: &str,
    streaks: &BTreeMap<String, Streak>,
) -> Result<(), String> {
    let dir = provider_dir(root, provider);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    restrict_dir(&dir);
    let body = serde_json::to_string_pretty(streaks).map_err(|e| e.to_string())?;
    write_secret(&path(root, provider), &body)
}

/// `reset::LOCAL_BACKOFF_JITTER_PERCENT` either side of nominal, drawn once
/// per counted refusal.
fn random_jitter() -> i32 {
    #[cfg(test)]
    if let Some(pinned) = test_jitter::pinned() {
        return pinned;
    }
    (uuid::Uuid::new_v4().as_u128() % 41) as i32 - reset::LOCAL_BACKOFF_JITTER_PERCENT
}

/// A per-thread override of [`random_jitter`] for tests: the entry points
/// that draw a refusal's jitter themselves ([`refuse`], [`logged`]) then
/// hold exactly what the test names.
#[cfg(test)]
pub(crate) mod test_jitter {
    use std::cell::Cell;

    thread_local! {
        static PINNED: Cell<Option<i32>> = const { Cell::new(None) };
    }

    pub(crate) fn pinned() -> Option<i32> {
        PINNED.with(Cell::get)
    }

    /// Pins this thread's jitter draws to `percent` until the returned
    /// guard is dropped.
    #[must_use]
    pub(crate) fn pin(percent: i32) -> Pin {
        PINNED.with(|c| c.set(Some(percent)));
        Pin
    }

    pub(crate) struct Pin;

    impl Drop for Pin {
        fn drop(&mut self) {
            PINNED.with(|c| c.set(None));
        }
    }
}

#[cfg(test)]
#[path = "backoff_order_tests.rs"]
mod order_tests;

#[cfg(test)]
mod tests {
    use super::super::test_clock;
    use super::*;
    use crate::api_keys_pool::bad_marks::{
        active_mark_for_class, escalate_bad_until_for_class, mark_bad_for_class, release_for_class,
    };
    use crate::api_keys_pool::registry;
    use crate::api_keys_pool::reset::CooldownSource;

    /// 2026-10-08.
    const T0: u64 = 1_791_500_000;
    const CLASS: Option<&str> = Some("glm-5.3-flash");
    const OTHER: Option<&str> = Some("glm-5.4");

    fn pool(accounts: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("api-keys");
        for account in accounts {
            registry::add(&root, PROVIDER, account, "ZAI_API_KEY", "fake-key", false).unwrap();
        }
        (tmp, root)
    }

    fn ms(second: u64) -> u64 {
        second * 1000
    }

    /// What the ladder did with a refusal seen at `at_ms` on `class`.
    fn refuse_on(
        root: &Path,
        account: &str,
        class: Option<&str>,
        at_ms: u64,
        jitter: i32,
    ) -> Refused {
        refuse_jittered(root, account, class, at_ms, "rate-limited", || jitter).unwrap()
    }

    /// The hold a refusal seen at `at_ms` produced, zero jitter.
    fn step_ms(root: &Path, account: &str, at_ms: u64) -> u64 {
        match refuse_on(root, account, CLASS, at_ms, 0).outcome {
            Outcome::Held { cooldown, .. } => cooldown,
            other => panic!("a refusal just seen holds the key: {other:?}"),
        }
    }

    fn step(root: &Path, account: &str, at: u64) -> u64 {
        step_ms(root, account, ms(at))
    }

    fn held_on(root: &Path, account: &str, class: Option<&str>, at: u64) -> Option<u64> {
        active_mark_for_class(root, PROVIDER, account, class, at)
            .unwrap()
            .map(|mark| mark.resets_at.expect("the ladder's holds end"))
    }

    fn held(root: &Path, account: &str, at: u64) -> Option<u64> {
        held_on(root, account, CLASS, at)
    }

    fn replayed(root: &Path, account: &str, at: u64) -> Outcome {
        replay(root, account, at, "rate-limited").unwrap().outcome
    }

    fn streaks(root: &Path) -> BTreeMap<String, serde_json::Value> {
        serde_json::from_str(&std::fs::read_to_string(path(root, PROVIDER)).unwrap()).unwrap()
    }

    #[test]
    fn a_key_climbs_its_own_ladder_and_keeps_its_streak_after_each_hold_expires() {
        let (_tmp, root) = pool(&["alpha", "beta"]);
        let clock = test_clock::pin(T0);
        let mut now = T0;
        for expected in [30, 60, 120, 240, 480, 900, 900, 900] {
            // The previous hold has expired; only the streak remembers it.
            assert!(held(&root, "alpha", now).is_none(), "eligible at {now}");
            assert_eq!(step(&root, "alpha", now), expected);
            now += expected + 1;
            clock.set(now);
        }
        // Every refusal since the last admission is kept, up to the bound
        // (`order_tests` covers the bound itself).
        assert_eq!(
            streaks(&root)["alpha"]["refusals"]
                .as_array()
                .unwrap()
                .len(),
            8
        );
        // Another key has a streak of its own.
        assert_eq!(step(&root, "beta", now), 30);
        // The provider admits a request on alpha: its ladder starts over,
        // and beta's streak is untouched.
        recover(&root, "alpha", CLASS, ms(now) + 1).unwrap();
        assert_eq!(step_ms(&root, "alpha", ms(now) + 2), 30);
        assert_eq!(step(&root, "beta", now), 60);
    }

    #[test]
    fn the_exit_replay_asks_for_the_recorded_hold_and_counts_nothing() {
        let (_tmp, root) = pool(&["alpha"]);
        let clock = test_clock::pin(T0);
        // One launch, two distinct responses: the proxy sees each once.
        assert_eq!(step(&root, "alpha", T0), 30);
        assert_eq!(step(&root, "alpha", T0 + 1), 60);
        // The launch exits; its log replays the second response by the
        // proxy's second. Nothing advances and the recorded hold stands.
        clock.set(T0 + 2);
        let Outcome::Held { mark, cooldown } = replayed(&root, "alpha", T0 + 1) else {
            panic!("a refusal the ladder recorded is its to replay");
        };
        assert_eq!(cooldown, 60);
        assert!(matches!(mark, MarkWrite::AlreadyCovered(_)), "{mark:?}");
        assert_eq!(held(&root, "alpha", T0 + 2), Some(T0 + 61));
        // Once that hold has lapsed the replay writes nothing.
        clock.set(T0 + 62);
        assert_eq!(replayed(&root, "alpha", T0 + 1), Outcome::Lapsed { cooldown: 60 });
        assert!(held(&root, "alpha", T0 + 62).is_none());
        // The next distinct refusal is the third.
        assert_eq!(step(&root, "alpha", T0 + 62), 120);
    }

    #[test]
    fn a_success_before_the_replay_proves_the_replayed_refusal_over() {
        let (_tmp, root) = pool(&["alpha"]);
        let clock = test_clock::pin(T0);
        assert_eq!(step(&root, "alpha", T0), 30);
        assert_eq!(step(&root, "alpha", T0 + 1), 60);
        // The harness retried and the provider took it.
        clock.set(T0 + 5);
        recover(&root, "alpha", CLASS, ms(T0 + 5)).unwrap();
        // An older success arriving later moves nothing.
        recover(&root, "alpha", CLASS, ms(T0 + 3)).unwrap();
        clock.set(T0 + 6);
        assert_eq!(replayed(&root, "alpha", T0 + 1), Outcome::ProvedOver);
        assert_eq!(step(&root, "alpha", T0 + 6), 30);
    }

    /// Finding 2 of the #16600 review: a first refusal the proxy writes only
    /// after every possible first-step hold has ended is counted, and holds
    /// nothing — it is not handed back to the flat 60 seconds.
    #[test]
    fn a_refusal_written_after_its_hold_ended_is_lapsed_and_still_counted() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0 + 40);
        for jitter in [-20, 0, 20] {
            let (_tmp, root) = pool(&["alpha"]);
            let refused = refuse_on(&root, "alpha", CLASS, ms(T0), jitter);
            assert!(matches!(refused.outcome, Outcome::Lapsed { .. }), "{refused:?}");
            assert!(held(&root, "alpha", T0 + 40).is_none());
        }
        assert!(matches!(
            refuse_on(&root, "alpha", CLASS, ms(T0), 0).outcome,
            Outcome::Lapsed { cooldown: 30 }
        ));
        assert_eq!(step(&root, "alpha", T0 + 40), 60, "the lapsed refusal was counted");
    }

    /// Finding 2 of the #16600 review: an admission between the hold's end
    /// and the exit replay proves the replayed refusal over.
    #[test]
    fn a_replay_after_an_admission_on_the_same_model_writes_nothing() {
        let (_tmp, root) = pool(&["alpha"]);
        let clock = test_clock::pin(T0);
        assert_eq!(step(&root, "alpha", T0), 30);
        clock.set(T0 + 40);
        recover(&root, "alpha", CLASS, ms(T0 + 40)).unwrap();
        clock.set(T0 + 41);
        assert_eq!(replayed(&root, "alpha", T0), Outcome::ProvedOver);
        assert!(held(&root, "alpha", T0 + 41).is_none());
    }

    /// Finding 2 of the #16600 review: a refusal the bounded streak has let
    /// go is not brought back by its replay. The bound keeps the first steps
    /// and lets go the oldest refusal at the cap after them.
    #[test]
    fn a_replay_of_a_refusal_the_streak_let_go_writes_nothing() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0 + 100);
        for n in 0..=STREAK_BOUND as u64 {
            refuse_on(&root, "alpha", OTHER, ms(T0 + n), 0);
        }
        // One past the bound: the seventh refusal, at T0+6, was let go.
        let recorded = &streaks(&root)["alpha"];
        assert_eq!(recorded["refusals"].as_array().unwrap().len(), STREAK_BOUND);
        assert_eq!(recorded["evicted"], 1);
        assert_eq!(recorded["evicted_from"]["at_ms"], ms(T0 + 6));
        let marks = || std::fs::read(root.join(PROVIDER).join(super::super::BAD_MARKS_FILE));
        let before = marks().unwrap();
        assert_eq!(replayed(&root, "alpha", T0 + 6), Outcome::Evicted);
        assert_eq!(marks().unwrap(), before);
        // A refusal after the first steps but older than every one kept
        // after them is let go at once — and still holds its class at the
        // cap, from its own second.
        let late = refuse_on(&root, "alpha", CLASS, ms(T0 + 6) + 500, 0);
        assert_eq!(late.outcome, Outcome::Evicted, "{late:?}");
        assert_eq!(held(&root, "alpha", T0 + 100), Some(T0 + 6 + 900));
    }

    /// Finding 3 of the #16600 review: two refusals delivered in reverse
    /// order are two steps — the later one keeps the key held until its own
    /// second step ends — and the streak is the same as in order.
    #[test]
    fn refusals_counted_out_of_order_take_the_steps_of_their_order_in_time() {
        let draws = [(T0, -20), (T0 + 1, 20)];
        let in_order = {
            let (_tmp, root) = pool(&["alpha"]);
            let _clock = test_clock::pin(T0 + 1);
            for (at, jitter) in draws {
                refuse_on(&root, "alpha", CLASS, ms(at), jitter);
            }
            (held(&root, "alpha", T0 + 1), streaks(&root))
        };
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0 + 1);
        refuse_on(&root, "alpha", CLASS, ms(T0 + 1), 20);
        let late = refuse_on(&root, "alpha", CLASS, ms(T0), -20);
        // The later refusal was moved up a step, and its class's hold with
        // it: written again, longer.
        assert!(
            matches!(
                late.outcome,
                Outcome::Held {
                    mark: MarkWrite::Written(_),
                    cooldown: 24
                }
            ),
            "{late:?}"
        );
        assert_eq!(held(&root, "alpha", T0 + 1), Some(T0 + 1 + 72));
        assert_eq!((held(&root, "alpha", T0 + 1), streaks(&root)), in_order);

        // Zero jitter, the review's case: eligible at T+61, not T+31.
        let (_tmp, root) = pool(&["alpha"]);
        refuse_on(&root, "alpha", CLASS, ms(T0 + 1), 0);
        refuse_on(&root, "alpha", CLASS, ms(T0), 0);
        assert_eq!(held(&root, "alpha", T0 + 1), Some(T0 + 61));
    }

    /// Finding 4 of the #16600 review: an admission answered earlier in the
    /// same second as a refusal, recorded after it, does not clear it.
    #[test]
    fn an_admission_earlier_in_the_same_second_does_not_clear_a_later_refusal() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0);
        assert_eq!(step_ms(&root, "alpha", ms(T0) + 700), 30);
        recover(&root, "alpha", CLASS, ms(T0) + 200).unwrap();
        assert_eq!(step(&root, "alpha", T0 + 1), 60, "held until T+61");
        // An admission later in the same second does clear it.
        recover(&root, "alpha", CLASS, ms(T0 + 1) + 500).unwrap();
        assert_eq!(step_ms(&root, "alpha", ms(T0 + 1) + 900), 30);
    }

    /// Finding 4 of the #16600 review: an admission on a key with no streak
    /// yet is remembered, so a refusal seen before it and written after it
    /// does not hold the recovered key.
    #[test]
    fn an_admission_before_any_streak_proves_a_late_refusal_over() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0 + 2);
        recover(&root, "alpha", CLASS, ms(T0 + 2)).unwrap();
        let refused = refuse_on(&root, "alpha", CLASS, ms(T0), 0);
        assert_eq!(refused.outcome, Outcome::ProvedOver);
        assert!(held(&root, "alpha", T0 + 2).is_none());
        assert_eq!(step(&root, "alpha", T0 + 3), 30);
    }

    /// #17764: an admission speaks for its class, as the store's release
    /// does. One on another model neither releases this class's hold nor
    /// starts its ladder over: the refusals stay counted, and one seen
    /// before that admission and written after it still holds. One on this
    /// model lets the hold go and starts the ladder again.
    #[test]
    fn an_admission_on_another_model_neither_releases_the_hold_nor_starts_the_ladder_over() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0);
        assert_eq!(step(&root, "alpha", T0), 30);
        assert_eq!(step(&root, "alpha", T0 + 1), 60);
        recover(&root, "alpha", OTHER, ms(T0 + 2)).unwrap();
        assert_eq!(
            held(&root, "alpha", T0 + 2),
            Some(T0 + 61),
            "another model's success is no recovery of this class"
        );
        let late = refuse_on(&root, "alpha", CLASS, ms(T0 + 1) + 500, 0);
        assert!(matches!(late.outcome, Outcome::Held { cooldown: 120, .. }), "{late:?}");
        assert_eq!(step(&root, "alpha", T0 + 2), 240, "the ladder was not started over");
        // This model is admitted: the hold goes, and the ladder starts again.
        recover(&root, "alpha", CLASS, ms(T0 + 3)).unwrap();
        assert!(held(&root, "alpha", T0 + 3).is_none());
        assert_eq!(step(&root, "alpha", T0 + 3), 30);
    }

    /// #17764: an account-wide refusal is every class's, so any admission
    /// proves it over; a success with no known class speaks only for the
    /// account's own scope, and proves no class's refusal over.
    #[test]
    fn any_admission_proves_an_account_wide_refusal_over_and_a_nameless_one_no_classs() {
        let (_tmp, root) = pool(&["alpha"]);
        let own_until = |class: Option<&str>, now: u64| {
            read_marks(&root, PROVIDER)
                .unwrap()
                .into_iter()
                .find(|mark| {
                    mark.name == "alpha"
                        && mark.model_class == class.map(str::to_string)
                        && mark.is_active_at(now)
                })
                .and_then(|mark| mark.resets_at)
        };
        let _clock = test_clock::pin(T0);
        refuse_on(&root, "alpha", None, ms(T0), 0);
        assert_eq!(step(&root, "alpha", T0), 60);
        assert_eq!(own_until(None, T0 + 1), Some(T0 + 30));
        assert_eq!(own_until(CLASS, T0 + 1), Some(T0 + 60));
        // A success with no known class: the account's own scope only.
        recover(&root, "alpha", None, ms(T0 + 1)).unwrap();
        assert_eq!(own_until(None, T0 + 1), None);
        assert_eq!(
            own_until(CLASS, T0 + 1),
            Some(T0 + 30),
            "the class's refusal is re-ranked, not released"
        );
        refuse_on(&root, "alpha", None, ms(T0 + 2), 0);
        assert!(own_until(None, T0 + 2).is_some());
        // Any class's success speaks for the account's scope.
        recover(&root, "alpha", OTHER, ms(T0 + 3)).unwrap();
        assert_eq!(own_until(None, T0 + 3), None);
        assert_eq!(own_until(CLASS, T0 + 3), Some(T0 + 30));
    }

    /// #17764: a completed run on another model is an admission on that
    /// class only — the ladder's hold on this class stands; one on this
    /// class lets it go.
    #[test]
    fn a_completed_run_on_another_model_leaves_this_classs_hold_standing() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0 + 5);
        assert_eq!(step(&root, "alpha", T0), 30);
        let run = |class| {
            logged_jittered(&root, "alpha", class, &[admitted_at(T0 + 4)], "rate-limited", || 0)
        };
        assert!(run(OTHER).unwrap().is_none());
        assert_eq!(held(&root, "alpha", T0 + 5), Some(T0 + 30));
        assert!(run(CLASS).unwrap().is_none());
        assert!(held(&root, "alpha", T0 + 5).is_none());
    }

    #[test]
    fn a_stronger_active_mark_is_preserved_while_the_refusal_is_still_counted() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0);
        let strong =
            mark_bad_for_class(&root, PROVIDER, "alpha", "operator hold", Some(6 * 3600), CLASS)
                .unwrap();
        let Outcome::Held { mark, cooldown } = refuse_on(&root, "alpha", CLASS, ms(T0), 0).outcome
        else {
            panic!("the ladder sizes the refusal");
        };
        assert_eq!(cooldown, 30);
        assert!(matches!(mark, MarkWrite::AlreadyCovered(kept) if kept == strong));
        assert_eq!(
            active_mark_for_class(&root, PROVIDER, "alpha", CLASS, T0).unwrap(),
            Some(strong)
        );
        assert_eq!(step(&root, "alpha", T0 + 1), 60);
    }

    #[test]
    fn a_refusal_a_recorded_release_proves_over_holds_nothing_and_still_counts() {
        let (_tmp, root) = pool(&["alpha"]);
        let clock = test_clock::pin(T0);
        assert_eq!(step(&root, "alpha", T0), 30);
        clock.set(T0 + 5);
        release_for_class(&root, PROVIDER, "alpha", CLASS, T0 + 5).unwrap();
        // Evidence seen before that release arrives now. It writes nothing.
        let refused = refuse_on(&root, "alpha", CLASS, ms(T0 + 2), 0);
        assert_eq!(refused.outcome, Outcome::ProvedOver);
        assert!(held(&root, "alpha", T0 + 5).is_none());
        // A release decides what is held, never the streak (only the
        // proxy's admissions reset it), so the refusal counts whether it
        // arrived before the release or after: the next is the third step.
        assert_eq!(step(&root, "alpha", T0 + 10), 120);
    }

    #[test]
    fn a_refusal_the_ladder_never_counted_is_left_to_the_caller() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0);
        // The proxy marked this response with a horizon of its own.
        escalate_bad_until_for_class(
            &root,
            PROVIDER,
            "alpha",
            "rate-limited (classified at the egress proxy; provider-reported reset)",
            T0 + 1800,
            CLASS,
            T0,
        )
        .unwrap();
        assert_eq!(replayed(&root, "alpha", T0), Outcome::Uninvolved);
        assert!(marked_elsewhere(&root, "alpha", T0).unwrap());
        assert!(!marked_elsewhere(&root, "alpha", T0 + 1).unwrap());
        assert!(!path(&root, PROVIDER).exists(), "nothing was counted");
    }

    #[test]
    fn concurrent_refusals_are_both_counted() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0);
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let _clock = test_clock::pin(T0);
                    barrier.wait();
                    refuse_on(&root, "alpha", CLASS, ms(T0), 0);
                });
            }
        });
        assert_eq!(
            streaks(&root)["alpha"]["refusals"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(held(&root, "alpha", T0), Some(T0 + 60));
        assert_eq!(step(&root, "alpha", T0 + 1), 120);
    }

    #[test]
    fn the_marks_file_stays_a_bare_array_and_the_streak_lives_beside_it() {
        let (_tmp, root) = pool(&["alpha", "beta"]);
        let _clock = test_clock::pin(T0);
        assert_eq!(step(&root, "alpha", T0), 30);
        let marks = std::fs::read_to_string(root.join(PROVIDER).join(super::super::BAD_MARKS_FILE))
            .unwrap();
        assert!(
            serde_json::from_str::<Vec<serde_json::Value>>(&marks).is_ok(),
            "a daemon predating the backoff reads the array as before: {marks}"
        );
        let recorded = streaks(&root);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded["alpha"]["refusals"][0]["at_ms"], ms(T0));
        assert_eq!(recorded["alpha"]["refusals"][0]["until"], T0 + 30);
        // A removed account takes its streak with it.
        registry::remove(&root, PROVIDER, "alpha").unwrap();
        assert_eq!(streaks(&root).len(), 0);
    }

    #[test]
    fn an_unusable_streak_file_is_an_error_and_nothing_is_counted() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0);
        std::fs::write(path(&root, PROVIDER), "{not json").unwrap();
        assert!(refuse_jittered(&root, "alpha", CLASS, ms(T0), "rate-limited", || 0).is_err());
        assert!(replay(&root, "alpha", T0, "rate-limited").is_err());
        assert!(recover(&root, "alpha", CLASS, ms(T0)).is_err());
        assert!(held(&root, "alpha", T0).is_none(), "the caller marks instead");
    }

    #[test]
    fn only_a_zai_rate_limit_without_a_provider_deadline_backs_off() {
        use crate::api_keys_pool::classify::Classification;
        assert!(applies(PROVIDER, Classification::RateLimited, CooldownSource::Default));
        for (provider, classification, source) in [
            (PROVIDER, Classification::RateLimited, CooldownSource::ProviderReset),
            (PROVIDER, Classification::Exhausted, CooldownSource::Default),
            (PROVIDER, Classification::Exhausted, CooldownSource::ProviderReset),
            ("anthropic", Classification::RateLimited, CooldownSource::Default),
            ("zai-coding-plan", Classification::RateLimited, CooldownSource::Default),
        ] {
            assert!(!applies(provider, classification, source));
        }
    }

    #[test]
    fn an_admission_is_recorded_for_a_registered_key_only() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0);
        recover(&root, "alpha", CLASS, ms(T0)).unwrap();
        assert_eq!(
            streaks(&root)["alpha"]["admitted"],
            serde_json::json!([{ "class": CLASS.unwrap(), "at_ms": ms(T0) }])
        );
        // An account removed while a launch of it was still running: no
        // error, and nothing written for it.
        registry::remove(&root, PROVIDER, "alpha").unwrap();
        recover(&root, "alpha", CLASS, ms(T0 + 1)).unwrap();
        assert!(!streaks(&root).contains_key("alpha"));
    }

    #[test]
    fn the_callers_jitter_draw_sizes_the_hold_once() {
        let (_tmp, root) = pool(&["alpha", "beta", "gamma"]);
        let _clock = test_clock::pin(T0);
        for (account, percent, expected) in [("alpha", -20, 24), ("beta", 0, 30), ("gamma", 20, 36)]
        {
            let Outcome::Held { cooldown, .. } =
                refuse_on(&root, account, CLASS, ms(T0), percent).outcome
            else {
                panic!("the ladder sizes the refusal");
            };
            assert_eq!(cooldown, expected);
            assert_eq!(held(&root, account, T0), Some(T0 + expected));
        }
        // A replay reports the hold that was drawn, never a fresh one.
        let Outcome::Held { mark, cooldown } = replayed(&root, "gamma", T0) else {
            panic!("a refusal the ladder recorded is its to replay");
        };
        assert_eq!(cooldown, 36);
        assert!(matches!(mark, MarkWrite::AlreadyCovered(_)), "{mark:?}");
    }

    fn refused_at(at: u64) -> Logged {
        Logged::Refused { at_ms: ms(at) }
    }

    fn admitted_at(at: u64) -> Logged {
        Logged::Admitted { at_ms: ms(at) }
    }

    /// One launch log's events that quote a refusal, as the ingest reads
    /// them out: what became of the last one.
    fn read_log(root: &Path, account: &str, events: &[Logged], jitter: i32) -> Refused {
        logged_jittered(root, account, CLASS, events, "rate-limited", || jitter)
            .unwrap()
            .expect("the log quotes a refusal")
    }

    /// A log of admissions only, as the ingest reads it: the launch ran on
    /// [`CLASS`].
    fn read_admissions(root: &Path, account: &str, events: &[Logged]) -> Option<Refused> {
        logged_jittered(root, account, CLASS, events, "rate-limited", || 0).unwrap()
    }

    fn logged_count(root: &Path, account: &str) -> usize {
        streaks(root)[account]["refusals"].as_array().unwrap().len()
    }

    /// #16600, the launch-log ingest path: a log is read again by every pass
    /// that ingests it, so a refusal is known by the harness's stamp, never
    /// by its text. Each stamped response counts once, and its hold is
    /// asked for again, not drawn again.
    #[test]
    fn a_log_counts_each_stamped_refusal_once_and_never_twice() {
        let (_tmp, root) = pool(&["alpha"]);
        let clock = test_clock::pin(T0);
        // One launch, two byte-identical 1302 responses a second apart.
        let log = [refused_at(T0), refused_at(T0 + 1)];
        let Outcome::Held { mark, cooldown } = read_log(&root, "alpha", &log, 0).outcome else {
            panic!("the ladder sizes the log's last refusal");
        };
        assert_eq!(cooldown, 60);
        assert!(matches!(mark, MarkWrite::Written(_)), "{mark:?}");
        assert_eq!(held(&root, "alpha", T0 + 2), Some(T0 + 61));

        // The same log read again: nothing counts twice, and a fresh jitter
        // draw would have changed nothing.
        clock.set(T0 + 3);
        let Outcome::Held { mark, cooldown } = read_log(&root, "alpha", &log, 20).outcome else {
            panic!("a refusal the ladder recorded is its to ask for again");
        };
        assert_eq!(cooldown, 60);
        assert!(matches!(mark, MarkWrite::AlreadyCovered(_)), "{mark:?}");
        assert_eq!(logged_count(&root, "alpha"), 2);

        // Once that hold has lapsed, the log read once more writes nothing.
        clock.set(T0 + 62);
        assert_eq!(read_log(&root, "alpha", &log, 0).outcome, Outcome::Lapsed { cooldown: 60 });
        assert!(held(&root, "alpha", T0 + 62).is_none());
        assert_eq!(logged_count(&root, "alpha"), 2);

        // The next log's distinct refusal is the third.
        clock.set(T0 + 70);
        let Outcome::Held { cooldown, .. } =
            read_log(&root, "alpha", &[refused_at(T0 + 70)], 0).outcome
        else {
            panic!("the ladder sizes the refusal");
        };
        assert_eq!(cooldown, 120);
    }

    /// Two events with one stamp are one response the harness wrote twice.
    #[test]
    fn an_identical_stamp_is_one_response() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0);
        let log = [refused_at(T0 + 1), refused_at(T0 + 1), refused_at(T0 + 1)];
        assert!(matches!(
            read_log(&root, "alpha", &log, 0).outcome,
            Outcome::Held { cooldown: 30, .. }
        ));
        assert_eq!(logged_count(&root, "alpha"), 1);
    }

    /// The same response seen by the proxy and quoted by a log counts once.
    #[test]
    fn a_response_the_proxy_counted_is_not_counted_again_by_a_log() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0);
        assert_eq!(step(&root, "alpha", T0), 30);
        assert!(matches!(
            read_log(&root, "alpha", &[refused_at(T0), refused_at(T0 + 1)], 0).outcome,
            Outcome::Held { cooldown: 60, .. }
        ));
        assert_eq!(logged_count(&root, "alpha"), 2);
    }

    /// The events order themselves in time whatever order a pass reads them
    /// in: a refusal before an admission counts for nothing, one after it is
    /// the first again.
    #[test]
    fn a_logs_events_order_themselves_in_time_however_they_are_read() {
        for log in [
            [refused_at(T0), admitted_at(T0 + 5), refused_at(T0 + 6)],
            [admitted_at(T0 + 5), refused_at(T0 + 6), refused_at(T0)],
            [refused_at(T0 + 6), refused_at(T0), admitted_at(T0 + 5)],
        ] {
            let (_tmp, root) = pool(&["alpha"]);
            let _clock = test_clock::pin(T0 + 7);
            assert!(
                matches!(
                    read_log(&root, "alpha", &log, 0).outcome,
                    Outcome::Held { cooldown: 30, .. }
                ),
                "{log:?}"
            );
            assert_eq!(held(&root, "alpha", T0 + 7), Some(T0 + 36), "{log:?}");
            assert_eq!(logged_count(&root, "alpha"), 1, "{log:?}");
        }
    }

    /// A log of admissions only — a run the harness completed — is
    /// [`recover`]: the refusals of its class before it stop counting and
    /// the holds the ladder wrote for them are let go.
    #[test]
    fn a_log_of_admissions_restarts_the_ladder_and_lets_its_holds_go() {
        let (_tmp, root) = pool(&["alpha", "beta"]);
        let clock = test_clock::pin(T0);
        assert_eq!(step(&root, "alpha", T0), 30);
        assert_eq!(step(&root, "alpha", T0 + 1), 60);
        assert_eq!(step(&root, "beta", T0 + 1), 30);
        clock.set(T0 + 5);
        assert!(read_admissions(&root, "alpha", &[admitted_at(T0 + 5)]).is_none());
        assert!(held(&root, "alpha", T0 + 5).is_none());
        assert_eq!(
            streaks(&root)["alpha"]["admitted"],
            serde_json::json!([{ "class": CLASS.unwrap(), "at_ms": ms(T0 + 5) }])
        );
        assert_eq!(logged_count(&root, "alpha"), 0);
        assert_eq!(held(&root, "beta", T0 + 5), Some(T0 + 31), "beta's streak is its own");
        // An older admission read later moves nothing.
        clock.set(T0 + 6);
        assert!(read_admissions(&root, "alpha", &[admitted_at(T0 + 2)]).is_none());
        assert_eq!(
            streaks(&root)["alpha"]["admitted"],
            serde_json::json!([{ "class": CLASS.unwrap(), "at_ms": ms(T0 + 5) }])
        );
        assert_eq!(step(&root, "alpha", T0 + 6), 30);
        assert_eq!(step(&root, "beta", T0 + 6), 60);
    }

    /// A refusal a log quotes only once its own hold has ended is counted,
    /// and holds nothing: it is not handed back to the flat default.
    #[test]
    fn a_refusal_quoted_after_its_hold_ended_is_counted_and_holds_nothing() {
        let (_tmp, root) = pool(&["alpha"]);
        let clock = test_clock::pin(T0 + 40);
        assert_eq!(
            read_log(&root, "alpha", &[refused_at(T0)], 0).outcome,
            Outcome::Lapsed { cooldown: 30 }
        );
        assert!(held(&root, "alpha", T0 + 40).is_none());
        assert_eq!(logged_count(&root, "alpha"), 1);
        clock.set(T0 + 41);
        assert_eq!(step(&root, "alpha", T0 + 41), 60);
    }

    /// A recorded release decides what is held, never the streak.
    #[test]
    fn a_release_after_the_refusal_lets_the_log_bring_nothing_back() {
        let (_tmp, root) = pool(&["alpha"]);
        let clock = test_clock::pin(T0);
        let log = [refused_at(T0)];
        assert!(matches!(read_log(&root, "alpha", &log, 0).outcome, Outcome::Held { .. }));
        clock.set(T0 + 2);
        release_for_class(&root, PROVIDER, "alpha", CLASS, T0 + 2).unwrap();
        clock.set(T0 + 3);
        assert_eq!(read_log(&root, "alpha", &log, 0).outcome, Outcome::ProvedOver);
        assert!(held(&root, "alpha", T0 + 3).is_none());
        assert_eq!(logged_count(&root, "alpha"), 1, "counted all the same");
    }

    /// Both jitter endpoints, drawn once per counted refusal, and the cap
    /// on every stored delay however long the streak.
    #[test]
    fn a_logs_jitter_is_drawn_once_and_no_stored_delay_passes_the_cap() {
        let (_tmp, root) = pool(&["low", "high"]);
        let _clock = test_clock::pin(T0);
        for (account, percent, first) in [("low", -20, 24), ("high", 20, 36)] {
            let mut at = T0;
            for expected in [first, first * 2] {
                let Outcome::Held { cooldown, .. } =
                    read_log(&root, account, &[refused_at(at)], percent).outcome
                else {
                    panic!("the ladder sizes the refusal");
                };
                assert_eq!(cooldown, expected, "{account}");
                at += 1000;
            }
            for _ in 0..10 {
                read_log(&root, account, &[refused_at(at)], percent);
                at += 1000;
            }
            for counted in streaks(&root)[account]["refusals"].as_array().unwrap() {
                let delay =
                    counted["until"].as_u64().unwrap() - counted["at_ms"].as_u64().unwrap() / 1000;
                assert!(delay <= reset::LOCAL_BACKOFF_CAP_SECS, "{account}: {counted}");
            }
            let last = streaks(&root)[account]["refusals"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()["until"]
                .as_u64()
                .unwrap();
            assert_eq!(last, at - 1000 + reset::LOCAL_BACKOFF_CAP_SECS, "{account}");
        }
    }

    /// Nothing quoted, or an account no longer registered: no opinion, and
    /// no file written for it.
    #[test]
    fn a_log_that_quotes_nothing_or_a_removed_account_writes_nothing() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0);
        assert!(read_admissions(&root, "alpha", &[]).is_none());
        assert!(logged_jittered(&root, "ghost", CLASS, &[refused_at(T0)], "rate-limited", || 0)
            .unwrap()
            .is_none());
        assert!(!path(&root, PROVIDER).exists());
        registry::remove(&root, PROVIDER, "alpha").unwrap();
        assert!(read_admissions(&root, "alpha", &[admitted_at(T0)]).is_none());
        assert!(!path(&root, PROVIDER).exists());
    }

    /// The entry points the callers use draw each refusal's jitter
    /// themselves; a pinned draw is the hold.
    #[test]
    fn the_entry_points_draw_their_own_jitter() {
        let (_tmp, root) = pool(&["alpha", "beta"]);
        let _clock = test_clock::pin(T0);
        let _pin = test_jitter::pin(-20);
        let Outcome::Held { cooldown, .. } = refuse(&root, "alpha", CLASS, ms(T0), "rate-limited")
            .unwrap()
            .outcome
        else {
            panic!("the ladder sizes the refusal");
        };
        assert_eq!(cooldown, 24);
        let Some(Refused {
            outcome: Outcome::Held { cooldown, .. },
            ..
        }) = logged(&root, "beta", CLASS, &[refused_at(T0)], "rate-limited").unwrap()
        else {
            panic!("the ladder sizes the refusal");
        };
        assert_eq!(cooldown, 24);
    }
}
