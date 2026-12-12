//! Keep replay history across writers that only understand the marks array.
use super::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub(in crate::api_keys_pool) const BACKOFF_FILE: &str = ".bad_accounts.backoff.json";

#[derive(Default, Deserialize)]
struct MarksFile {
    marks: Vec<Row>,
    #[serde(default)]
    backoff: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct Row {
    #[serde(flatten)]
    mark: BadMark,
    #[serde(default)]
    backoff: Option<Value>,
}

impl MarksFile {
    fn read(root: &Path) -> Result<(Self, bool), String> {
        let path = marks_path(root, "zai");
        let Some(body) = read_state_file(&path)? else {
            return Ok((Self::default(), false));
        };
        let object = body.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{');
        let parsed = if object {
            serde_json::from_slice(&body)
        } else {
            serde_json::from_slice(&body).map(|marks| Self {
                marks,
                backoff: BTreeMap::new(),
            })
        };
        let mut file = parsed.map_err(|e| invalid_state(&path, "bad-marks file", e))?;
        let mut migrate = object;
        file.marks.retain_mut(|row: &mut Row| {
            if let Some(history) = row.backoff.take() {
                migrate = true;
                file.backoff.entry(row.mark.name.clone()).or_insert(history);
            }
            // The previous format used an expired placeholder when it had
            // history for an account with no remaining hold.
            !(row.mark.marked_at == 0
                && row.mark.resets_at == Some(0)
                && row.mark.reason == "Z.ai refusal history")
        });
        Ok((file, migrate))
    }

    fn into_marks(self) -> Vec<BadMark> {
        self.marks.into_iter().map(|row| row.mark).collect()
    }
}

fn install(changes: &[Change], marks: &mut Vec<BadMark>) -> bool {
    let mut changed = false;
    for change in changes {
        changed |= change.install(marks);
    }
    changed
}

#[derive(Deserialize, Serialize)]
struct HistoryFile<A, P = Vec<Change>> {
    accounts: A,
    #[serde(skip_serializing_if = "Option::is_none")]
    projection: Option<P>,
}

// Both the lightweight reader and the writer require an account map.
// Individual values are decoded independently so one bad key cannot block others.
type StoredHistory<T> = HistoryFile<BTreeMap<String, T>>;

fn history_path(root: &Path) -> PathBuf {
    provider_dir(root, "zai").join(BACKOFF_FILE)
}

pub(super) fn read_zai_marks(root: &Path) -> Result<Vec<BadMark>, String> {
    // Read the sidecar first. A concurrent commit either supplies its
    // prepared marks or replaces the compatibility array before we read it.
    // The ordinary read skips the per-account replay data.
    let history: Option<StoredHistory<serde::de::IgnoredAny>> =
        read_json(&history_path(root), "Z.ai backoff file")?;
    let (file, _) = MarksFile::read(root)?;
    let mut marks = file.into_marks();
    if let Some(history) = history {
        if let Some(projection) = history.projection {
            install(&projection, &mut marks);
        }
        if marks
            .iter()
            .any(|mark| !mark.is_automatic() && history.accounts.contains_key(&mark.name))
        {
            return Ok(MarksStore::load_zai(root)?.0.marks);
        }
    }
    Ok(marks)
}

pub(super) struct MarksStore {
    pub(super) marks: Vec<BadMark>,
    pub(super) accounts: BTreeMap<String, backoff::Streak>,
    original: Vec<BadMark>,
    migrate: bool,
}

impl MarksStore {
    /// Writers call this under the pool lock.
    pub(super) fn read(root: &Path, provider: &str) -> Result<Self, String> {
        if provider != "zai" {
            return Ok(Self {
                marks: read_marks(root, provider)?,
                accounts: BTreeMap::new(),
                original: Vec::new(),
                migrate: false,
            });
        }
        let (store, pending) = Self::load_zai(root)?;
        if pending {
            if store.migrate {
                write_records(root, "zai", &store.marks)?;
            }
            write_history(root, &store.accounts, None)?;
        }
        Ok(store)
    }

    /// A lock-free snapshot. Only the locked writer finishes an interrupted
    /// projection on disk; selection can evaluate the same state in memory.
    pub(super) fn load_zai(root: &Path) -> Result<(Self, bool), String> {
        let history: Option<StoredHistory<Value>> =
            read_json(&history_path(root), "Z.ai backoff file")?;
        let (mut file, mut migrate) = MarksFile::read(root)?;
        let imported = std::mem::take(&mut file.backoff);
        let mut marks = file.into_marks();
        let pending = history.as_ref().is_some_and(|h| h.projection.is_some());
        let accounts = match history {
            Some(history) => {
                if let Some(projection) = history.projection {
                    migrate |= install(&projection, &mut marks);
                }
                decode_accounts(history.accounts)
            }
            None => decode_accounts(imported),
        };
        for mark in marks.iter_mut().filter(|mark| !mark.is_automatic()) {
            if let Some(known) = accounts
                .get(&mark.name)
                .and_then(|streak| streak.known_automatic_mark(mark))
            {
                *mark = known.clone();
                migrate = true;
            }
        }
        Ok((
            Self {
                original: marks.clone(),
                marks,
                accounts,
                migrate,
            },
            pending,
        ))
    }

    pub(super) fn save(self, root: &Path, provider: &str) -> Result<(), String> {
        if provider != "zai" {
            return write_records(root, provider, &self.marks);
        }
        let projection = changes(&self.original, &self.marks);
        if projection.is_empty() && !self.migrate {
            return write_history(root, &self.accounts, None);
        }
        // Install the cursor and its mark together in the sidecar first. If
        // the array replacement is interrupted, the next writer completes
        // it before checking replay. Each change compares its own scope so
        // a legacy writer's unrelated edit is retained.
        write_history(root, &self.accounts, Some(projection.as_slice()))?;
        write_records(root, "zai", &self.marks)?;
        write_history(root, &self.accounts, None)
    }
}

fn write_history(
    root: &Path,
    accounts: &BTreeMap<String, backoff::Streak>,
    projection: Option<&[Change]>,
) -> Result<(), String> {
    let body = serde_json::to_string(&HistoryFile {
        accounts,
        projection,
    })
    .map_err(|e| e.to_string())?;
    write_secret(&history_path(root), &body)
}

fn decode_accounts(accounts: BTreeMap<String, Value>) -> BTreeMap<String, backoff::Streak> {
    accounts
        .into_iter()
        .filter_map(|(name, value)| match backoff::decode_history(value) {
            Ok(streak) => Some((name, streak)),
            Err(_) => {
                log::warn!(
                    "api-keys pool: ignoring malformed backoff history for one Z.ai account"
                );
                None
            }
        })
        .collect()
}

pub(super) fn recovery_releases(root: &Path) -> Result<Vec<Release>, String> {
    #[derive(Deserialize)]
    struct History {
        #[serde(default)]
        scoped_successes: Vec<backoff::ScopedSuccess>,
    }
    let history: Option<StoredHistory<Value>> =
        read_json(&history_path(root), "Z.ai backoff file")?;
    let Some(history) = history else {
        return Ok(Vec::new());
    };
    let mut releases = Vec::new();
    for (name, value) in history.accounts {
        if let Ok(history) = serde_json::from_value::<History>(value) {
            releases.extend(
                history
                    .scoped_successes
                    .iter()
                    .map(|success| success.release(&name)),
            );
        }
    }
    Ok(releases)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interrupted_projection_is_visible_and_finishes_before_the_next_write() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for name in ["alpha", "beta"] {
            super::super::super::registry::add(root, "zai", name, "TEST_KEY", "fake-key", false)
                .unwrap();
        }
        let mark = BadMark {
            name: "alpha".into(),
            reason: "rate limited".into(),
            marked_at: 1,
            resets_at: Some(1801),
            model_class: None,
            observed_at: Some(1),
            operator: None,
        };
        let pending = changes(&[], std::slice::from_ref(&mark));
        write_history(root, &BTreeMap::new(), Some(&pending)).unwrap();

        // A legacy writer acquired the lock after the interruption and
        // wrote a different account's mark to the compatibility array.
        let beta = BadMark {
            name: "beta".into(),
            observed_at: None,
            ..mark.clone()
        };
        write_records(root, "zai", std::slice::from_ref(&beta)).unwrap();
        let expected = vec![beta, mark];
        assert_eq!(read_marks(root, "zai").unwrap(), expected);
        let _lock = lock_store(root, "zai").unwrap();
        let store = MarksStore::read(root, "zai").unwrap();
        assert_eq!(store.marks, expected);
        assert_eq!(
            read_json::<Vec<BadMark>>(&marks_path(root, "zai"), "bad-marks file").unwrap(),
            Some(expected),
        );
        let history: StoredHistory<serde::de::IgnoredAny> =
            read_json(&history_path(root), "Z.ai backoff file")
                .unwrap()
                .unwrap();
        assert!(history.projection.is_none());
    }
}
