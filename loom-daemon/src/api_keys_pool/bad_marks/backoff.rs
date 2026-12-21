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
//! # What is counted, and by whom
//!
//! * **A refusal is an instant**, in milliseconds: when the egress proxy saw
//!   the provider's answer. Only the proxy counts ([`refuse`]); it sees each
//!   response once. A refusal's step is its place in time among the key's
//!   refusals since its last admission, whatever order the proxy's workers
//!   finish in: one counted late moves every later refusal up a step, and
//!   their holds with it ([`Refused::resized`]). Each refusal draws its
//!   jitter once and keeps it.
//! * **A success is an instant too.** A 2xx the proxy sees on the key
//!   ([`recover`]) clears every refusal seen strictly before it, and evidence
//!   older than that success is never counted. It is recorded whether or not
//!   the key has a streak, so a refusal written late cannot hold a key the
//!   provider has since admitted.
//! * **The exit-time log pass only replays** ([`replay`]). It knows the
//!   proxy's last refusal by its second, asks again for the hold that refusal
//!   was recorded with — never a horizon resolved from the rest of the
//!   launch's text — and writes nothing for one that has lapsed, been proved
//!   over, or been let go.
//! * **The streak outlives its holds.** It is kept here, not derived from the
//!   marks, so the next refusal after a cooldown expires climbs the ladder.
//!   It is bounded: [`reset::LOCAL_BACKOFF_LADDER_LEN`] refusals, the ones
//!   before them remembered only as a count and an instant.
//!
//! Every outcome a caller must not turn into a hold of its own is explicit
//! ([`Outcome::Lapsed`], [`Outcome::ProvedOver`], [`Outcome::Evicted`]). The
//! flat default is reserved for an error: backoff state that cannot be read
//! or written.
//!
//! # Storage
//!
//! [`BACKOFF_FILE`] holds every key's streak. It is read and written only
//! here, under the same marks lock as the holds a refusal produces: a
//! refusal's streak and its marks are one locked update, the marks written
//! first. A daemon that predates the backoff ignores the file and reads the
//! marks array as before. When the file cannot be read the caller marks with
//! the flat default instead, so a key is never left without a hold.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::super::classify::Classification;
use super::super::paths::{provider_dir, validate_account};
use super::super::registry::{restrict_dir, write_secret};
use super::super::reset::{self, CooldownSource};
use super::{
    epoch_now, is_registered, lock_registered, normalized_class, read_marks, superseding_release,
    write_mark_locked, Horizon, MarkWrite, Writer, BACKOFF_FILE,
};

/// The one pool provider whose transient refusals back off.
pub const PROVIDER: &str = "zai";

/// How a hold sized here names itself, in the mark's reason and the
/// operator's detail line.
pub const LABEL: &str = "local Z.ai exponential backoff";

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
    /// The refusal holds the key: the store's answer to the hold it asked
    /// for, and that hold's length in seconds.
    Held { mark: MarkWrite, cooldown: u64 },
    /// The refusal's hold had already ended when it was written. Nothing was
    /// written, and the caller writes nothing either.
    Lapsed { cooldown: u64 },
    /// The provider admitted a request on the key after this refusal — the
    /// proxy saw it, or a release of the scope is recorded. Nothing was
    /// counted or written.
    ProvedOver,
    /// The refusal is older than ones the bounded streak has let go: every
    /// later refusal already holds the key at least as long. Nothing written.
    Evicted,
    /// [`replay`] only: the ladder never counted a refusal in that second.
    /// The caller decides as it would without a ladder.
    Uninvolved,
}

/// What [`refuse`] or [`replay`] did.
#[derive(Debug)]
pub(crate) struct Refused {
    pub(crate) outcome: Outcome,
    /// Holds of later refusals that this one, counted late, moved up a step:
    /// the store's answer for each one still in force.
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

/// One transient refusal counted against a key.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Counted {
    /// When the provider's refusal was seen, Unix milliseconds.
    at_ms: u64,
    /// When its hold ends, Unix seconds: the refusal's second plus the
    /// jittered step of its place on the streak.
    until: u64,
    /// The jitter drawn for this refusal, percent, so a refusal moved up a
    /// step keeps its own draw.
    jitter: i32,
    /// The model class its hold is scoped to; `None` is account-wide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    class: Option<String>,
}

impl Counted {
    fn second(&self) -> u64 {
        self.at_ms / 1000
    }
}

/// One key's streak: the transient refusals counted against it and the
/// success that last cleared them.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Streak {
    /// Counted refusals, oldest first; at most
    /// [`reset::LOCAL_BACKOFF_LADDER_LEN`].
    #[serde(default)]
    refusals: Vec<Counted>,
    /// When the provider last admitted a request on the key, Unix
    /// milliseconds. It proves over every refusal seen strictly before it,
    /// whenever that evidence arrives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_success_ms: Option<u64>,
    /// Refusals since that success the bound has let go: they still count
    /// towards every later refusal's step.
    #[serde(default)]
    evicted: usize,
    /// The latest instant among them, Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evicted_through_ms: Option<u64>,
}

/// Where [`Streak::count`] put a refusal.
struct Placed {
    /// When its own hold ends; `None` when the bound let it go at once.
    until: Option<u64>,
    /// Later refusals whose hold it lengthened, as they now stand.
    moved: Vec<Counted>,
}

impl Streak {
    fn proves_over(&self, at_ms: u64) -> bool {
        self.last_success_ms.is_some_and(|success| at_ms < success)
    }

    /// Count a refusal seen at `at_ms`. Its step is its place in time —
    /// after every refusal let go and every retained one seen no later — so
    /// the streak is the same whatever order refusals are counted in: one
    /// counted late lengthens each later refusal's hold to the step it now
    /// has, and never shortens one.
    fn count(&mut self, at_ms: u64, class: Option<String>, jitter: i32) -> Placed {
        let index = self
            .refusals
            .partition_point(|counted| counted.at_ms <= at_ms);
        self.refusals.insert(
            index,
            Counted {
                at_ms,
                until: 0,
                jitter,
                class,
            },
        );
        let stale = self
            .refusals
            .len()
            .saturating_sub(reset::LOCAL_BACKOFF_LADDER_LEN);
        for dropped in self.refusals.drain(..stale) {
            self.evicted_through_ms = self.evicted_through_ms.max(Some(dropped.at_ms));
        }
        self.evicted = self.evicted.saturating_add(stale);
        let own = index.checked_sub(stale);
        let mut moved = Vec::new();
        for place in index.saturating_sub(stale)..self.refusals.len() {
            let rank = self.evicted.saturating_add(place);
            let counted = &mut self.refusals[place];
            let sized = counted
                .second()
                .saturating_add(reset::local_backoff_secs(rank, counted.jitter));
            if Some(place) == own {
                counted.until = sized;
            } else if sized > counted.until {
                counted.until = sized;
                moved.push(counted.clone());
            }
        }
        Placed {
            until: own.map(|place| self.refusals[place].until),
            moved,
        }
    }

    /// The provider admitted a request at `at_ms`. Whether the streak changed.
    fn recover(&mut self, at_ms: u64) -> bool {
        if self.last_success_ms.is_some_and(|success| at_ms <= success) {
            return false;
        }
        let before = self.clone();
        self.last_success_ms = Some(at_ms);
        self.refusals.retain(|counted| counted.at_ms > at_ms);
        if self
            .evicted_through_ms
            .is_some_and(|through| through < at_ms)
        {
            // Every refusal let go was older than this success.
            self.evicted = 0;
            self.evicted_through_ms = None;
        }
        *self != before
    }
}

/// Record the transient refusal of the Z.ai key `name` that the egress proxy
/// saw at `observed_at_ms` and write the holds it produces — one locked
/// update of the streak and the marks.
///
/// Every call is a distinct refusal: the proxy sees each response once, and
/// two in the same millisecond are two refusals. The holds are asked for
/// through the store's own comparison, so a stronger active mark — an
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
    if streak.proves_over(observed_at_ms)
        || superseding_release(root, PROVIDER, name, class.as_deref(), seen).is_some()
    {
        return Ok(Outcome::ProvedOver.into());
    }
    let placed = streak.count(observed_at_ms, class.clone(), jitter());
    let now = epoch_now();
    let hold = |until: u64, class: Option<String>, observed_at: u64| {
        write_mark_locked(
            root,
            PROVIDER,
            name,
            reason,
            Horizon::Until(until),
            class,
            Writer::Automatic { observed_at },
        )
    };
    let mut resized = Vec::new();
    for later in placed.moved.into_iter().filter(|later| later.until > now) {
        let observed_at = later.second();
        resized.push(hold(later.until, later.class, observed_at)?);
    }
    let outcome = match placed.until {
        None => Outcome::Evicted,
        Some(until) if until > now => Outcome::Held {
            mark: hold(until, class, seen)?,
            cooldown: until - seen,
        },
        Some(until) => Outcome::Lapsed {
            cooldown: until.saturating_sub(seen),
        },
    };
    write_streaks(root, PROVIDER, &streaks)?;
    Ok(Refused { outcome, resized })
}

/// The exit-time log pass's replay of the refusal the proxy recorded for a
/// launch, known by its second `observed_at` (the launch log's
/// `bad_marked_at`). Counts nothing.
///
/// A refusal the ladder counted in that second is held for the hold it was
/// recorded with — the latest, if it counted several — and only while that
/// hold lasts. One the provider has since admitted the key over, or older
/// than refusals the streak has let go, writes nothing. Any other refusal is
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
    let streaks = read_streaks(root, PROVIDER)?;
    let Some(streak) = streaks.get(name) else {
        return Ok(Outcome::Uninvolved.into());
    };
    let second_ms = observed_at.saturating_mul(1000);
    let recorded = streak
        .refusals
        .iter()
        .filter(|counted| counted.second() == observed_at)
        .max_by_key(|counted| counted.until);
    let outcome = match recorded {
        Some(counted)
            if superseding_release(root, PROVIDER, name, counted.class.as_deref(), observed_at)
                .is_some() =>
        {
            Outcome::ProvedOver
        }
        Some(counted) if counted.until > epoch_now() => Outcome::Held {
            mark: write_mark_locked(
                root,
                PROVIDER,
                name,
                reason,
                Horizon::Until(counted.until),
                counted.class.clone(),
                Writer::Automatic { observed_at },
            )?,
            cooldown: counted.until - observed_at,
        },
        Some(counted) => Outcome::Lapsed {
            cooldown: counted.until.saturating_sub(observed_at),
        },
        // Nothing of that second is on the streak, and a success seen in or
        // after it has cleared it.
        None if streak
            .last_success_ms
            .is_some_and(|success| success >= second_ms) =>
        {
            Outcome::ProvedOver
        }
        None if streak
            .evicted_through_ms
            .is_some_and(|through| through >= second_ms) =>
        {
            Outcome::Evicted
        }
        None => Outcome::Uninvolved,
    };
    Ok(outcome.into())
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

/// The provider admitted a request on the Z.ai key `name` at
/// `observed_at_ms`: its streak starts over, so the next refusal begins the
/// ladder again, and a refusal seen before it — counted later — is proved
/// over. Recorded even for a key with no streak yet. Writes nothing for an
/// account no longer registered, or when the success changes nothing.
///
/// # Errors
/// A backoff file that cannot be read, or a write that fails. The streak then
/// stands, which can only hold the key longer.
pub(crate) fn recover(root: &Path, name: &str, observed_at_ms: u64) -> Result<(), String> {
    validate_account(name)?;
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
    if !streaks
        .entry(name.to_owned())
        .or_default()
        .recover(observed_at_ms)
    {
        return Ok(());
    }
    write_streaks(root, PROVIDER, &streaks)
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
    serde_json::from_str(&body).map_err(|e| {
        format!(
            "{} is not a valid backoff file ({:?} error at line {}, column {}); the backoff \
             streaks for provider {provider:?} are unknown. Repair the JSON, or delete the file \
             to start every key's streak again",
            file.display(),
            e.classify(),
            e.line(),
            e.column()
        )
    })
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
    (uuid::Uuid::new_v4().as_u128() % 41) as i32 - reset::LOCAL_BACKOFF_JITTER_PERCENT
}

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
        // The streak stays bounded however long it runs.
        assert_eq!(
            streaks(&root)["alpha"]["refusals"]
                .as_array()
                .unwrap()
                .len(),
            reset::LOCAL_BACKOFF_LADDER_LEN
        );
        // Another key has a streak of its own.
        assert_eq!(step(&root, "beta", now), 30);
        // The provider admits a request on alpha: its ladder starts over,
        // and beta's streak is untouched.
        recover(&root, "alpha", ms(now) + 1).unwrap();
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
        recover(&root, "alpha", ms(T0 + 5)).unwrap();
        // An older success arriving later moves nothing.
        recover(&root, "alpha", ms(T0 + 3)).unwrap();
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
        recover(&root, "alpha", ms(T0 + 40)).unwrap();
        clock.set(T0 + 41);
        assert_eq!(replayed(&root, "alpha", T0), Outcome::ProvedOver);
        assert!(held(&root, "alpha", T0 + 41).is_none());
    }

    /// Finding 2 of the #16600 review: a refusal the bounded streak has let
    /// go is not brought back by its replay.
    #[test]
    fn a_replay_of_a_refusal_the_streak_let_go_writes_nothing() {
        let (_tmp, root) = pool(&["alpha"]);
        let clock = test_clock::pin(T0);
        assert_eq!(step(&root, "alpha", T0), 30);
        // Six later refusals on another model fill the streak.
        clock.set(T0 + 31);
        for n in 0..6 {
            refuse_on(&root, "alpha", OTHER, ms(T0 + 31 + n), 0);
        }
        clock.set(T0 + 41);
        assert_eq!(replayed(&root, "alpha", T0), Outcome::Evicted);
        assert!(held(&root, "alpha", T0 + 41).is_none());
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
        // The later refusal was moved up a step, and its hold with it.
        assert_eq!(late.resized.len(), 1, "{late:?}");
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
        recover(&root, "alpha", ms(T0) + 200).unwrap();
        assert_eq!(step(&root, "alpha", T0 + 1), 60, "held until T+61");
        // An admission later in the same second does clear it.
        recover(&root, "alpha", ms(T0 + 1) + 500).unwrap();
        assert_eq!(step_ms(&root, "alpha", ms(T0 + 1) + 900), 30);
    }

    /// Finding 4 of the #16600 review: an admission on a key with no streak
    /// yet is remembered, so a refusal seen before it and written after it
    /// does not hold the recovered key.
    #[test]
    fn an_admission_before_any_streak_proves_a_late_refusal_over() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0 + 2);
        recover(&root, "alpha", ms(T0 + 2)).unwrap();
        let refused = refuse_on(&root, "alpha", CLASS, ms(T0), 0);
        assert_eq!(refused.outcome, Outcome::ProvedOver);
        assert!(held(&root, "alpha", T0 + 2).is_none());
        assert_eq!(step(&root, "alpha", T0 + 3), 30);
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
    fn a_refusal_a_recorded_release_proves_over_is_not_counted() {
        let (_tmp, root) = pool(&["alpha"]);
        let clock = test_clock::pin(T0);
        assert_eq!(step(&root, "alpha", T0), 30);
        clock.set(T0 + 5);
        release_for_class(&root, PROVIDER, "alpha", CLASS, T0 + 5).unwrap();
        // Evidence seen before that release arrives now. It writes nothing
        // and leaves no trace on the streak.
        let refused = refuse_on(&root, "alpha", CLASS, ms(T0 + 2), 0);
        assert_eq!(refused.outcome, Outcome::ProvedOver);
        assert_eq!(step(&root, "alpha", T0 + 10), 60);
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
        assert!(recover(&root, "alpha", ms(T0)).is_err());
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
        recover(&root, "alpha", ms(T0)).unwrap();
        assert_eq!(streaks(&root)["alpha"]["last_success_ms"], ms(T0));
        // An account removed while a launch of it was still running: no
        // error, and nothing written for it.
        registry::remove(&root, PROVIDER, "alpha").unwrap();
        recover(&root, "alpha", ms(T0 + 1)).unwrap();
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
}
