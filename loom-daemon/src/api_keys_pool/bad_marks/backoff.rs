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
//! * **A refusal is an instant**: the second the provider's answer was seen
//!   (a mark's `observed_at`). The egress proxy sees each response once and
//!   always presents a distinct refusal. The launch-log ingest, re-reading a
//!   proxied launch's log after its proxy has marked, presents the proxy's
//!   instant again: one already on the key's streak advances nothing and
//!   draws no new jitter, and the hold recorded for it is asked for again —
//!   so replayed evidence writes nothing once its hold has lapsed, and a live
//!   hold is found already covering itself.
//! * **A success is an instant too.** A 2xx the proxy sees on the key
//!   ([`recover`]) clears every refusal seen strictly before it, and evidence
//!   older than that success is never counted.
//! * **The streak outlives its holds.** It is kept here, not derived from the
//!   marks, so the next refusal after a cooldown expires climbs the ladder.
//!
//! # Storage
//!
//! [`BACKOFF_FILE`] holds every key's streak. It is read and written only
//! here, under the same marks lock as the hold a refusal produces: a refusal's
//! streak and its mark are one locked update, the mark written first. A daemon
//! that predates the backoff ignores the file and reads the marks array as
//! before. When the file cannot be read the caller marks with the flat default
//! instead, so a key is never left without a hold.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::super::classify::Classification;
use super::super::paths::{provider_dir, validate_account};
use super::super::registry::{restrict_dir, write_secret};
use super::super::reset::{self, CooldownSource};
use super::{
    epoch_now, lock_registered, normalized_class, read_marks, write_mark_locked, Horizon,
    MarkWrite, Writer, BACKOFF_FILE,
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

/// What [`refuse`] did with a refusal.
#[derive(Debug)]
pub(crate) enum Refused {
    /// The ladder sized this refusal's hold: the mark that hold produced
    /// (`None` once it has lapsed) and its length in seconds.
    Held {
        mark: Option<MarkWrite>,
        cooldown: u64,
    },
    /// Another writer already recorded this refusal with a horizon of its
    /// own. The ladder leaves it alone and the caller marks as before.
    Uninvolved,
}

/// One transient refusal counted against a key.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
struct Counted {
    /// When the provider's refusal was seen.
    at: u64,
    /// When its hold ends: `at` plus that refusal's jittered ladder step.
    until: u64,
}

/// One key's streak: the transient refusals counted against it and the
/// success that last cleared them.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Streak {
    /// Counted refusals, oldest first.
    #[serde(default)]
    refusals: Vec<Counted>,
    /// When the provider last admitted a request on the key. It proves over
    /// every refusal seen strictly before it, whenever that evidence arrives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_success: Option<u64>,
}

/// Where a refusal stands on the streak.
enum Step {
    /// Already counted; `until` is the hold it produced.
    Recorded(u64),
    /// Seen before a success already on record.
    ProvedOver,
    New,
}

impl Streak {
    fn lookup(&self, at: u64) -> Step {
        if let Some(counted) = self.refusals.iter().find(|counted| counted.at == at) {
            return Step::Recorded(counted.until);
        }
        if self.last_success.is_some_and(|success| at < success) {
            return Step::ProvedOver;
        }
        Step::New
    }

    /// Count a refusal seen at `at` and return when its hold ends. Its step
    /// is sized by the refusals that precede it in time, so evidence arriving
    /// late is not promoted above what came after it.
    fn count(&mut self, at: u64, jitter: impl Fn() -> i32) -> u64 {
        let index = self.refusals.partition_point(|counted| counted.at <= at);
        let until = at.saturating_add(reset::local_backoff_secs(index, jitter()));
        self.refusals.insert(index, Counted { at, until });
        let stale = self
            .refusals
            .len()
            .saturating_sub(reset::LOCAL_BACKOFF_LADDER_LEN);
        self.refusals.drain(..stale);
        until
    }

    fn uncount(&mut self, at: u64) {
        self.refusals.retain(|counted| counted.at != at);
    }

    /// The provider admitted a request at `at`. Whether the streak changed.
    fn recover(&mut self, at: u64) -> bool {
        if self.last_success.is_some_and(|success| at < success) {
            return false;
        }
        let changed =
            self.last_success != Some(at) || self.refusals.iter().any(|counted| counted.at < at);
        self.last_success = Some(at);
        self.refusals.retain(|counted| counted.at > at);
        changed
    }
}

/// Record the transient refusal of the Z.ai key `name` seen at `observed_at`
/// and write the hold it produces — one locked update of the streak and the
/// mark, for both writers.
///
/// `distinct` says the caller saw this response itself, as the proxy does, so
/// it is never a replay of one already counted. The launch-log ingest passes
/// `false`: an instant some other writer already marked is not this key's
/// next refusal ([`Refused::Uninvolved`]).
///
/// The hold is asked for through the store's own comparison, so a stronger
/// active mark — an exhaustion, an operator's — is preserved while the streak
/// still counts the refusal.
///
/// # Errors
/// An unregistered account, a pool file that cannot be read, or a write that
/// fails. Then nothing was counted: the caller marks as it would without a
/// ladder.
pub(crate) fn refuse(
    root: &Path,
    name: &str,
    model_class: Option<&str>,
    observed_at: u64,
    distinct: bool,
    reason: &str,
) -> Result<Refused, String> {
    refuse_jittered(root, name, model_class, observed_at, distinct, reason, random_jitter)
}

/// [`refuse`] with the caller's jitter draw.
pub(crate) fn refuse_jittered(
    root: &Path,
    name: &str,
    model_class: Option<&str>,
    observed_at: u64,
    distinct: bool,
    reason: &str,
    jitter: impl Fn() -> i32,
) -> Result<Refused, String> {
    validate_account(name)?;
    let class = normalized_class(model_class)?;
    let _lock = lock_registered(root, PROVIDER, name)?;
    let mut streaks = read_streaks(root, PROVIDER)?;
    let streak = streaks.entry(name.to_owned()).or_default();
    let step = match streak.lookup(observed_at) {
        Step::ProvedOver => return Ok(Refused::Uninvolved),
        Step::New if !distinct && marked_elsewhere(root, name, observed_at)? => {
            return Ok(Refused::Uninvolved);
        }
        // A caller that saw the response itself never replays one: a second
        // refusal inside the same second is the next refusal.
        Step::Recorded(until) if !distinct => Some(until),
        Step::Recorded(_) | Step::New => None,
    };
    let (until, advanced) = match step {
        Some(until) => (until, false),
        None => (streak.count(observed_at, jitter), true),
    };
    let mark = if until > epoch_now() {
        Some(write_mark_locked(
            root,
            PROVIDER,
            name,
            reason,
            Horizon::Until(until),
            class,
            Writer::Automatic { observed_at },
        )?)
    } else {
        None
    };
    if advanced {
        if matches!(mark, Some(MarkWrite::Superseded(_))) {
            streak.uncount(observed_at);
        } else {
            write_streaks(root, PROVIDER, &streaks)?;
        }
    }
    Ok(Refused::Held {
        mark,
        cooldown: until.saturating_sub(observed_at),
    })
}

/// Whether an automatic mark on the account was seen at `observed_at`: a
/// writer without a ladder (a provider-directed horizon, an exhaustion) has
/// already recorded this refusal.
fn marked_elsewhere(root: &Path, name: &str, observed_at: u64) -> Result<bool, String> {
    Ok(read_marks(root, PROVIDER)?
        .iter()
        .any(|mark| mark.name == name && mark.observed_at == Some(observed_at)))
}

/// The provider admitted a request on the Z.ai key `name` at `observed_at`:
/// its streak starts over, so the next refusal begins the ladder again.
/// Writes nothing when the key has no streak or the success changes nothing.
///
/// # Errors
/// A backoff file that cannot be read, or a write that fails. The streak then
/// stands, which can only hold the key longer.
pub(crate) fn recover(root: &Path, name: &str, observed_at: u64) -> Result<(), String> {
    validate_account(name)?;
    if !provider_dir(root, PROVIDER).exists() {
        return Ok(());
    }
    // The marks lock, not [`lock_registered`]: an account removed while a
    // launch of it was still running has no streak to keep, and must not
    // turn its release into an error.
    let _lock = super::MkdirLock::acquire(&super::lock_path(root, PROVIDER))
        .map_err(|e| format!("cannot lock bad-marks file: {e}"))?;
    let mut streaks = read_streaks(root, PROVIDER)?;
    if !streaks
        .get_mut(name)
        .is_some_and(|streak| streak.recover(observed_at))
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

    fn pool(accounts: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("api-keys");
        for account in accounts {
            registry::add(&root, PROVIDER, account, "ZAI_API_KEY", "fake-key", false).unwrap();
        }
        (tmp, root)
    }

    /// What the ladder did with a refusal seen at `at`, zero jitter.
    fn refuse_at(root: &Path, account: &str, at: u64, distinct: bool) -> Refused {
        refuse_jittered(root, account, CLASS, at, distinct, "rate-limited", || 0).unwrap()
    }

    fn step(root: &Path, account: &str, at: u64) -> u64 {
        match refuse_at(root, account, at, true) {
            Refused::Held { mark, cooldown } => {
                assert!(mark.is_some(), "a refusal just seen has a live hold");
                cooldown
            }
            Refused::Uninvolved => panic!("a distinct refusal is the ladder's"),
        }
    }

    fn held(root: &Path, account: &str, at: u64) -> Option<u64> {
        active_mark_for_class(root, PROVIDER, account, CLASS, at)
            .unwrap()
            .map(|mark| mark.resets_at.expect("the ladder's holds end"))
    }

    fn streaks(root: &Path) -> BTreeMap<String, serde_json::Value> {
        serde_json::from_str(&std::fs::read_to_string(path(root, PROVIDER)).unwrap()).unwrap()
    }

    #[test]
    fn a_key_climbs_its_own_ladder_and_keeps_its_streak_after_each_hold_expires() {
        let (_tmp, root) = pool(&["alpha", "beta"]);
        let clock = test_clock::pin(T0);
        let mut now = T0;
        for expected in [30, 60, 120, 240, 480, 900, 900] {
            // The previous hold has expired; only the streak remembers it.
            assert!(held(&root, "alpha", now).is_none(), "eligible at {now}");
            assert_eq!(step(&root, "alpha", now), expected);
            now += expected + 1;
            clock.set(now);
        }
        // Another key has a streak of its own.
        assert_eq!(step(&root, "beta", now), 30);
        // The provider admits a request on alpha: its ladder starts over,
        // and beta's streak is untouched.
        recover(&root, "alpha", now).unwrap();
        assert_eq!(step(&root, "alpha", now), 30);
        assert_eq!(step(&root, "beta", now), 60);
    }

    #[test]
    fn the_same_refusal_from_both_writers_counts_once() {
        let (_tmp, root) = pool(&["alpha"]);
        let clock = test_clock::pin(T0);
        // One launch, two distinct responses: the proxy sees each once.
        assert_eq!(step(&root, "alpha", T0), 30);
        assert_eq!(step(&root, "alpha", T0 + 1), 60);
        // The launch exits; its log replays the second response by the
        // proxy's instant. Nothing advances and the recorded hold stands.
        clock.set(T0 + 2);
        let Refused::Held { mark, cooldown } = refuse_at(&root, "alpha", T0 + 1, false) else {
            panic!("a refusal the ladder recorded is its to replay");
        };
        assert_eq!(cooldown, 60);
        assert!(matches!(mark, Some(MarkWrite::AlreadyCovered(_))), "{mark:?}");
        assert_eq!(held(&root, "alpha", T0 + 2), Some(T0 + 61));
        // Once that hold has lapsed the replay writes nothing.
        clock.set(T0 + 62);
        let Refused::Held { mark, cooldown } = refuse_at(&root, "alpha", T0 + 1, false) else {
            panic!("still the ladder's refusal");
        };
        assert!(mark.is_none(), "{mark:?}");
        assert_eq!(cooldown, 60);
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
        recover(&root, "alpha", T0 + 5).unwrap();
        // An older success arriving later moves nothing.
        recover(&root, "alpha", T0 + 3).unwrap();
        clock.set(T0 + 6);
        assert!(matches!(refuse_at(&root, "alpha", T0 + 1, false), Refused::Uninvolved));
        assert_eq!(step(&root, "alpha", T0 + 6), 30);
    }

    #[test]
    fn a_stronger_active_mark_is_preserved_while_the_refusal_is_still_counted() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0);
        let strong =
            mark_bad_for_class(&root, PROVIDER, "alpha", "operator hold", Some(6 * 3600), CLASS)
                .unwrap();
        let Refused::Held { mark, cooldown } = refuse_at(&root, "alpha", T0, true) else {
            panic!("the ladder sizes the refusal");
        };
        assert_eq!(cooldown, 30);
        assert!(matches!(mark, Some(MarkWrite::AlreadyCovered(kept)) if kept == strong));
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
        let Refused::Held { mark, .. } = refuse_at(&root, "alpha", T0 + 2, true) else {
            panic!("the ladder sizes the refusal");
        };
        assert!(matches!(mark, Some(MarkWrite::Superseded(_))), "{mark:?}");
        assert_eq!(step(&root, "alpha", T0 + 10), 60);
    }

    #[test]
    fn a_refusal_another_writer_already_marked_is_left_to_it() {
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
        assert!(matches!(refuse_at(&root, "alpha", T0, false), Refused::Uninvolved));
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
                    refuse_at(&root, "alpha", T0, true);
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
        // A key that only ever succeeded has no streak to write.
        recover(&root, "beta", T0).unwrap();
        let marks = std::fs::read_to_string(root.join(PROVIDER).join(super::super::BAD_MARKS_FILE))
            .unwrap();
        assert!(
            serde_json::from_str::<Vec<serde_json::Value>>(&marks).is_ok(),
            "a daemon predating the backoff reads the array as before: {marks}"
        );
        let recorded = streaks(&root);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded["alpha"]["refusals"][0]["at"], T0);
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
        assert!(refuse_jittered(&root, "alpha", CLASS, T0, true, "rate-limited", || 0).is_err());
        assert!(recover(&root, "alpha", T0).is_err());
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
    fn a_key_without_a_streak_recovers_without_a_write() {
        let (_tmp, root) = pool(&["alpha"]);
        let _clock = test_clock::pin(T0);
        recover(&root, "alpha", T0).unwrap();
        assert!(!path(&root, PROVIDER).exists(), "nothing to start over");
        // An account removed while a launch of it was still running: no
        // error, and nothing written for it.
        registry::remove(&root, PROVIDER, "alpha").unwrap();
        recover(&root, "alpha", T0 + 1).unwrap();
        assert!(!path(&root, PROVIDER).exists());
    }

    #[test]
    fn the_callers_jitter_draw_sizes_the_hold_once() {
        let (_tmp, root) = pool(&["alpha", "beta", "gamma"]);
        let _clock = test_clock::pin(T0);
        for (account, percent, expected) in [("alpha", -20, 24), ("beta", 0, 30), ("gamma", 20, 36)]
        {
            let refused =
                refuse_jittered(&root, account, CLASS, T0, true, "rate-limited", || percent)
                    .unwrap();
            let Refused::Held { mark, cooldown } = refused else {
                panic!("the ladder sizes the refusal");
            };
            assert!(mark.is_some());
            assert_eq!(cooldown, expected);
            assert_eq!(held(&root, account, T0), Some(T0 + expected));
        }
        // A replay reports the hold that was drawn, never a fresh one.
        let refused =
            refuse_jittered(&root, "gamma", CLASS, T0, false, "rate-limited", || -20).unwrap();
        let Refused::Held { mark, cooldown } = refused else {
            panic!("a refusal the ladder recorded is its to replay");
        };
        assert_eq!(cooldown, 36);
        assert!(matches!(mark, Some(MarkWrite::AlreadyCovered(_))), "{mark:?}");
    }
}
