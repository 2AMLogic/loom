//! Per-key transient refusal history and idempotent launch-log ingestion.
use super::*;
use crate::api_keys_pool::{classify::Classification, reset};
use serde::{Deserialize, Serialize};

const HISTORY: usize = 7; // From the seventh refusal even the minimum jitter reaches the cap.
const LOCAL_REASON: &str = "rate-limited (local Z.ai exponential backoff)";

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Streak {
    failures: u8,
    #[serde(default)]
    last_success_ms: u64,
    #[serde(default, rename = "recent_refusals_ms")]
    recent: Vec<Refusal>,
    cursors: BTreeMap<String, Cursor>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Refusal {
    // Earlier stores retained only timestamps. They still contribute to the streak.
    Legacy(u64),
    Response {
        at_ms: u64,
        class: Option<String>,
        jitter: i32,
        origin: Option<(String, usize)>,
    },
}

impl Refusal {
    fn at_ms(&self) -> u64 {
        match self {
            Self::Legacy(t) | Self::Response { at_ms: t, .. } => *t,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Cursor {
    Legacy(usize),
    Response { line: usize, end: usize, at_ms: u64 },
}

pub(crate) enum ZaiObservation {
    Success {
        at_ms: u64,
    },
    Refusal {
        at_ms: u64,
    },
    LogResponse {
        at_ms: u64,
        class: Classification,
        evidence: String,
        window: Option<u64>,
    },
}

fn delay(failures: u8, jitter_percent: i32) -> u64 {
    let nominal = 30_u64 << failures.min(6);
    (nominal * (100 + jitter_percent) as u64 / 100).min(900)
}

#[derive(Serialize, Deserialize)]
struct Change {
    before: Option<BadMark>,
    after: BadMark,
}

// Prepare just this account and the affected scopes. A large unrelated mark need
// not fit in the journal. Both data files can be installed again after a crash.
#[derive(Serialize, Deserialize)]
struct Pending {
    account: String,
    streak: Streak,
    changes: Vec<Change>,
}

pub(super) fn state_path(root: &Path) -> PathBuf {
    provider_dir(root, "zai").join(".bad_accounts.backoff.json")
}

pub(super) fn pending_path(root: &Path) -> PathBuf {
    provider_dir(root, "zai").join(".bad_accounts.backoff.pending.json")
}

pub(super) fn state_exists(root: &Path) -> bool {
    state_path(root).exists() || pending_path(root).exists()
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| format!("invalid JSON in {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

type Accounts = BTreeMap<String, Streak>;

fn read_state(root: &Path, pool: PoolMarks) -> Result<Accounts, String> {
    Ok(read_json(&state_path(root))?.unwrap_or(pool.backoff))
}

pub(super) fn write_state(root: &Path, accounts: &Accounts) -> Result<(), String> {
    write_secret(&state_path(root), &serde_json::to_string(accounts).map_err(|e| e.to_string())?)
}

pub(super) fn forget(root: &Path, name: &str) -> Result<(), String> {
    let mut accounts = read_state(root, read_pool_marks(root, "zai")?)?;
    if accounts.remove(name).is_some() {
        write_state(root, &accounts)?;
    }
    Ok(())
}

pub(super) fn recover_pending(root: &Path) -> Result<(), String> {
    if let Some(pending) = read_json(&pending_path(root))? {
        install(root, pending)?;
    }
    Ok(())
}

fn install(root: &Path, pending: Pending) -> Result<(), String> {
    let mut pool = read_pool_marks(root, "zai")?;
    let mut changed = false;
    for change in pending.changes {
        let existing = pool
            .marks
            .iter_mut()
            .find(|m| m.name == pending.account && m.model_class == change.after.model_class);
        // A legacy writer can take the lock between the failure and recovery.
        // Only install the change over the value it was prepared against.
        if existing.as_deref() == change.before.as_ref() {
            if let Some(existing) = existing {
                *existing = change.after;
            } else {
                pool.marks.push(change.after);
            }
            changed = true;
        }
    }
    if changed {
        pool.marks
            .sort_by(|a, b| (&a.name, &a.model_class).cmp(&(&b.name, &b.model_class)));
        write_marks(root, "zai", &pool.marks)?;
    }
    let mut accounts = read_state(root, pool)?;
    accounts.insert(pending.account, pending.streak);
    write_state(root, &accounts)?;
    let path = pending_path(root);
    std::fs::remove_file(&path).map_err(|e| format!("cannot finish {}: {e}", path.display()))
}

pub(crate) fn observe_zai(
    root: &Path,
    name: &str,
    model_class: Option<&str>,
    observation: ZaiObservation,
) -> Result<Vec<(Classification, MarkWrite)>, String> {
    observe(root, name, model_class, None, &[(0, observation)], random_jitter)
}

pub(crate) fn observe_zai_launch(
    root: &Path,
    name: &str,
    model_class: Option<&str>,
    launch: &str,
    events: &[(usize, ZaiObservation)],
) -> Result<Vec<(Classification, MarkWrite)>, String> {
    observe(root, name, model_class, Some(launch), events, random_jitter)
}

fn random_jitter() -> i32 {
    (uuid::Uuid::new_v4().as_u128() % 41) as i32 - 20
}

struct HorizonUpdate {
    kind: Classification,
    at_ms: u64,
    until: u64,
    class: Option<String>,
    reason: String,
}

impl Streak {
    fn success(&mut self, at_ms: u64) {
        if at_ms >= self.last_success_ms {
            self.last_success_ms = at_ms;
            self.recent.retain(|r| r.at_ms() > at_ms);
            self.failures = self.recent.len() as u8;
        }
    }

    fn refusal(&mut self, response: Refusal, updates: &mut Vec<HorizonUpdate>) {
        if response.at_ms() < self.last_success_ms {
            return;
        }
        let prefix = self.failures.saturating_sub(self.recent.len() as u8);
        let index = self
            .recent
            .partition_point(|r| r.at_ms() <= response.at_ms());
        self.recent.insert(index, response);
        // Inserting earlier evidence changes the rank of every later response.
        // Each keeps its own clock, jitter and model scope.
        for (i, refusal) in self.recent.iter().enumerate().skip(index) {
            if let Refusal::Response {
                at_ms,
                jitter,
                class,
                ..
            } = refusal
            {
                updates.push(HorizonUpdate {
                    kind: Classification::RateLimited,
                    at_ms: *at_ms,
                    until: (at_ms / 1000)
                        .saturating_add(delay(prefix.saturating_add(i as u8), *jitter)),
                    class: class.clone(),
                    reason: LOCAL_REASON.to_string(),
                });
            }
        }
        if self.recent.len() > HISTORY {
            self.recent.remove(0);
        }
        self.failures = self.failures.saturating_add(1).min(2 * HISTORY as u8);
    }

    fn apply(
        &mut self,
        line: usize,
        event: &ZaiObservation,
        launch: Option<&str>,
        class: Option<&str>,
        jitter: &impl Fn() -> i32,
        updates: &mut Vec<HorizonUpdate>,
    ) -> bool {
        let (mut at_ms, end) = match event {
            ZaiObservation::Success { at_ms } | ZaiObservation::Refusal { at_ms } => (*at_ms, line),
            ZaiObservation::LogResponse {
                at_ms, evidence, ..
            } => (*at_ms, evidence.len()),
        };
        let mut continuation = false;
        if let Some(id) = launch {
            match self.cursors.get(id) {
                Some(Cursor::Legacy(last)) if line <= *last => return false,
                Some(Cursor::Response {
                    line: last,
                    end: seen,
                    at_ms: original,
                }) if line <= *last => {
                    if line < *last || end <= *seen {
                        return false;
                    }
                    at_ms = *original;
                    continuation = true;
                }
                _ => {}
            }
            self.cursors
                .insert(id.to_owned(), Cursor::Response { line, end, at_ms });
        }
        let origin = launch.map(|id| (id.to_owned(), line));
        match event {
            ZaiObservation::Success { .. } => {
                self.success(at_ms);
                return true;
            }
            ZaiObservation::LogResponse {
                class: kind,
                evidence,
                window,
                ..
            } => {
                let at = at_ms / 1000;
                let Some((cooldown, source)) =
                    reset::resolve_cooldown(*kind, evidence, at, *window)
                else {
                    return true;
                };
                if !source.uses_zai_backoff("zai", *kind) {
                    if continuation {
                        let before = self.recent.len();
                        self.recent.retain(
                            |r| !matches!(r, Refusal::Response { origin: id, .. } if *id == origin),
                        );
                        self.failures = self
                            .failures
                            .saturating_sub((before - self.recent.len()) as u8);
                    }
                    let scope = super::super::classify::mark_scope_class(*kind, evidence, class);
                    updates.push(HorizonUpdate {
                        kind: *kind,
                        at_ms,
                        until: at.saturating_add(cooldown),
                        class: scope.map(str::to_owned),
                        reason: format!(
                            "{} (classified from the launch log; {})",
                            kind.label(),
                            source.label()
                        ),
                    });
                    return true;
                }
            }
            ZaiObservation::Refusal { .. } => {}
        }
        if !continuation {
            self.refusal(
                Refusal::Response {
                    at_ms,
                    class: class.map(str::to_owned),
                    jitter: jitter(),
                    origin,
                },
                updates,
            );
        }
        true
    }
}

fn observe(
    root: &Path,
    name: &str,
    class: Option<&str>,
    launch: Option<&str>,
    events: &[(usize, ZaiObservation)],
    jitter: impl Fn() -> i32,
) -> Result<Vec<(Classification, MarkWrite)>, String> {
    if events.is_empty() {
        return Ok(Vec::new());
    }
    validate_account(name)?;
    let _lock = lock_registered(root, "zai", name)?;
    let mut pool = read_pool_marks(root, "zai")?;
    let mut marks = std::mem::take(&mut pool.marks);
    let mut streak = read_state(root, pool)?.remove(name).unwrap_or_default();
    let mut updates = Vec::new();
    let mut changed = false;
    for (line, event) in events {
        changed |= streak.apply(*line, event, launch, class, &jitter, &mut updates);
    }
    if !changed {
        return Ok(Vec::new());
    }
    let now = epoch_now();
    let releases = read_releases(root, "zai").unwrap_or_default();
    let before = marks.clone();
    let mut writes = Vec::new();
    for update in updates.into_iter().filter(|u| u.until > now) {
        writes.push((
            update.kind,
            update_mark(
                &mut marks,
                &releases,
                BadMark {
                    name: name.to_owned(),
                    reason: update.reason,
                    marked_at: now,
                    resets_at: Some(update.until),
                    model_class: update.class,
                    observed_at: Some(update.at_ms / 1000),
                    operator: None,
                },
            ),
        ));
    }
    let changes = marks
        .into_iter()
        .filter(|m| m.name == name)
        .filter_map(|after| {
            let prior = before
                .iter()
                .find(|m| m.name == name && m.model_class == after.model_class);
            (prior != Some(&after)).then(|| Change {
                before: prior.cloned(),
                after,
            })
        })
        .collect();
    let pending = Pending {
        account: name.to_owned(),
        streak,
        changes,
    };
    write_secret(
        &pending_path(root),
        &serde_json::to_string(&pending).map_err(|e| e.to_string())?,
    )?;
    install(root, pending)?;
    Ok(writes)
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
        .pop()
        .unwrap()
        .1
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
        observe_zai(root, "alpha", Some("glm-5"), ZaiObservation::Refusal { at_ms: now * 1000 })
            .unwrap();
        assert!(read_marks(root, "zai").unwrap().contains(&strong));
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
            matches!(write.last(), Some((_, MarkWrite::Written(mark))) if mark.resets_at == Some(now + 120))
        );
    }

    #[test]
    fn replay_completes_either_failed_pool_write_at_the_original_deadline() {
        const T: u64 = 1_800_000_000;
        for fail_marks in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let clock = test_clock::pin(T);
            registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
            let blocked = if fail_marks {
                marks_path(root, "zai")
            } else {
                state_path(root)
            };
            let events = |at_ms| {
                [
                    (1, ZaiObservation::Refusal { at_ms }),
                    (
                        2,
                        ZaiObservation::LogResponse {
                            at_ms,
                            class: Classification::RateLimited,
                            evidence: "Retry-After: 1800".to_owned(),
                            window: None,
                        },
                    ),
                ]
            };
            // Inject the filesystem fault after reading the pool, before installing either file.
            assert!(observe(
                root,
                "alpha",
                Some("glm-5"),
                Some("launch"),
                &events(T * 1000),
                || {
                    std::fs::create_dir(&blocked).unwrap();
                    0
                }
            )
            .is_err());
            assert!(pending_path(root).is_file());
            std::fs::remove_dir(&blocked).unwrap();
            clock.set(T + 100);
            observe_zai_launch(root, "alpha", Some("glm-5"), "launch", &events((T + 100) * 1000))
                .unwrap();
            let mark = active_mark(root, "zai", "alpha", T + 100).unwrap().unwrap();
            assert_eq!(mark.resets_at, Some(T + 1800));
            assert!(!pending_path(root).exists());
            let accounts: Accounts = read_json(&state_path(root)).unwrap().unwrap();
            assert_eq!(accounts["alpha"].failures, 1);
        }
    }

    #[test]
    fn jitter_endpoints_and_hard_cap() {
        assert_eq!((delay(0, -20), delay(0, 20)), (24, 36));
        assert_eq!((delay(3, -20), delay(3, 20)), (192, 288));
        assert_eq!(delay(5, 20), 900);
        assert_eq!(delay(255, -20), 900);
    }
}
