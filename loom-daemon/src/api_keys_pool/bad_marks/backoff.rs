//! Per-key Z.ai fallback. Proxy observations arrive once per upstream response.
//! Log observations carry a cursor so replay cannot advance or reset the streak.
use super::*;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Streak {
    // Keep the count readable for stores that predate event timestamps.
    failures: u8,
    #[serde(default)]
    last_success_ms: u64,
    // Six refusals reach the cap. Keep the newest six in time order, so a
    // late success can discard precisely the refusals preceding it.
    #[serde(default)]
    recent_refusals_ms: Vec<u64>,
    // The last processed event in each retained launch, including successes.
    cursors: BTreeMap<String, usize>,
}

impl Streak {
    fn success(&mut self, at_ms: u64) {
        if at_ms >= self.last_success_ms {
            self.last_success_ms = at_ms;
            self.recent_refusals_ms.retain(|&refusal| refusal > at_ms);
            self.failures = self.recent_refusals_ms.len() as u8;
        }
    }

    fn refusal(&mut self, at_ms: u64) -> Option<u8> {
        if at_ms < self.last_success_ms {
            return None;
        }
        let recent = &mut self.recent_refusals_ms;
        let index = recent.partition_point(|&time| time <= at_ms);
        let preceding = self.failures.saturating_sub((recent.len() - index) as u8);
        recent.insert(index, at_ms);
        if recent.len() > 6 {
            recent.remove(0);
        }
        self.failures = self.failures.saturating_add(1).min(6);
        Some(preceding)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ZaiObservation {
    Success {
        at_ms: u64,
    },
    Refusal {
        at_ms: u64,
    },
    Cooldown {
        until: u64,
        classification: crate::api_keys_pool::classify::Classification,
        source: crate::api_keys_pool::reset::CooldownSource,
        account_wide: bool,
    },
}

fn delay(failures: u8, jitter_percent: i32) -> u64 {
    let nominal = 30_u64 << failures.min(6);
    (nominal * (100 + jitter_percent) as u64 / 100).min(900)
}

/// A single locked read/modify/rename for both the streak and any resulting
/// mark. An active exhaustion or operator mark survives a weaker observation.
pub(crate) fn observe_zai(
    root: &Path,
    name: &str,
    model_class: Option<&str>,
    observation: ZaiObservation,
) -> Result<Option<MarkWrite>, String> {
    observe(root, name, model_class, None, &[(0, observation)], random_jitter)
}

pub(crate) fn observe_zai_launch(
    root: &Path,
    name: &str,
    model_class: Option<&str>,
    launch: &str,
    events: &[(usize, ZaiObservation)],
) -> Result<(), String> {
    if !events.is_empty() {
        observe(root, name, model_class, Some(launch), events, random_jitter)?;
    }
    Ok(())
}

fn random_jitter() -> i32 {
    (uuid::Uuid::new_v4().as_u128() % 41) as i32 - 20
}

fn observe(
    root: &Path,
    name: &str,
    model_class: Option<&str>,
    launch: Option<&str>,
    events: &[(usize, ZaiObservation)],
    jitter: impl Fn() -> i32,
) -> Result<Option<MarkWrite>, String> {
    validate_account(name)?;
    let _lock = lock_registered(root, "zai", name)?;
    let mut store = read_pool_marks(root, "zai")?;
    let streak = store.backoff.entry(name.to_owned()).or_default();
    let now = epoch_now();
    let mut write = None;
    let mut changed = false;
    for &(index, observation) in events {
        if let Some(launch) = launch {
            let last = streak.cursors.entry(launch.to_owned()).or_default();
            if index <= *last {
                continue;
            }
            *last = index;
        }
        changed = true;
        let (until, reason, class) = match observation {
            ZaiObservation::Success { at_ms } => {
                streak.success(at_ms);
                continue;
            }
            ZaiObservation::Refusal { at_ms } => {
                let Some(preceding) = streak.refusal(at_ms) else {
                    continue;
                };
                (
                    (at_ms / 1000).saturating_add(delay(preceding, jitter())),
                    "rate-limited (local Z.ai exponential backoff)".to_owned(),
                    model_class,
                )
            }
            ZaiObservation::Cooldown {
                until,
                classification,
                source,
                account_wide,
            } => (
                until,
                format!(
                    "{} (classified from the launch log; {})",
                    classification.label(),
                    source.label()
                ),
                if account_wide { None } else { model_class },
            ),
        };
        if until > now {
            write = Some(update_mark(
                &mut store.marks,
                BadMark {
                    name: name.to_owned(),
                    reason,
                    marked_at: now,
                    resets_at: Some(until),
                    model_class: class.and_then(normalize_model_class),
                },
                MarkPolicy::Escalate,
            ));
        }
    }
    if changed {
        write_marks(root, "zai", &store)?;
    }
    Ok(write)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_keys_pool::registry;

    #[test]
    fn per_key_sequence_survives_expiry_and_resets_on_success() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for account in ["alpha", "beta"] {
            registry::add(root, "zai", account, "TEST_KEY", "fake-key", false).unwrap();
        }
        let mut now = 1_800_000_000;
        let clock = test_clock::pin(now);
        let refusal = |account, now| match observe(
            root,
            account,
            Some("glm-5"),
            None,
            &[(0, ZaiObservation::Refusal { at_ms: now * 1000 })],
            || 0,
        )
        .unwrap()
        .unwrap()
        {
            MarkWrite::Written(mark) => mark.resets_at.unwrap() - now,
            other => panic!("unexpected {other:?}"),
        };
        for expected in [30, 60, 120, 240, 480, 900, 900] {
            assert_eq!(refusal("alpha", now), expected);
            now += expected + 1;
            clock.set(now);
        }
        assert_eq!(refusal("beta", now), 30);
        observe_zai(root, "alpha", None, ZaiObservation::Success { at_ms: now * 1000 }).unwrap();
        now += 31;
        clock.set(now);
        assert_eq!(refusal("alpha", now), 30);
        assert_eq!(refusal("beta", now), 60);
        let strong = mark_bad(root, "zai", "alpha", "weekly exhaustion", Some(86400)).unwrap();
        assert_eq!(
            observe_zai(
                root,
                "alpha",
                Some("glm-5"),
                ZaiObservation::Refusal { at_ms: now * 1000 }
            )
            .unwrap(),
            Some(MarkWrite::AlreadyCovered(strong))
        );
    }

    #[test]
    fn concurrent_refusals_preserve_the_stronger_mark_and_both_increments() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
        const NOW: u64 = 1_800_000_000;
        let clock = test_clock::pin(NOW);
        let barrier = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let _clock = test_clock::pin(NOW);
                    barrier.wait();
                    observe_zai(
                        root,
                        "alpha",
                        Some("glm-5"),
                        ZaiObservation::Refusal { at_ms: NOW * 1000 },
                    )
                    .unwrap();
                });
            }
            barrier.wait();
            mark_bad(root, "zai", "alpha", "weekly exhaustion", Some(86400)).unwrap();
        });
        let mark = active_mark_for_class(root, "zai", "alpha", Some("glm-5"), NOW)
            .unwrap()
            .unwrap();
        assert_eq!(mark.resets_at, Some(NOW + 86400));
        clock.set(NOW + 86401);
        let now = epoch_now();
        let write = observe(
            root,
            "alpha",
            Some("glm-5"),
            None,
            &[(0, ZaiObservation::Refusal { at_ms: now * 1000 })],
            || 0,
        )
        .unwrap();
        assert!(
            matches!(write, Some(MarkWrite::Written(mark)) if mark.resets_at == Some(now + 120))
        );
    }

    #[test]
    fn jitter_endpoints_and_hard_cap() {
        assert_eq!((delay(0, -20), delay(0, 20)), (24, 36));
        assert_eq!((delay(3, -20), delay(3, 20)), (192, 288));
        assert_eq!(delay(5, 20), 900);
        assert_eq!(delay(255, -20), 900);
    }
}
