//! Proxy responses that could not be committed, including before the pool
//! lock was acquired. Each file belongs to one upstream response. Writers
//! can enqueue concurrently without touching the shared marks or journal.
use super::*;
use std::fs;
use std::io::ErrorKind;
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
pub(super) struct Receipt {
    pub(super) account: String,
    pub(super) class: Option<String>,
    pub(super) response: ZaiResponse,
}

pub(super) fn dir(root: &Path) -> PathBuf {
    provider_dir(root, "zai").join(".bad_accounts.backoff.queue")
}

fn path(root: &Path, id: u128) -> PathBuf {
    dir(root).join(Uuid::from_u128(id).to_string())
}

impl Receipt {
    pub(super) fn save(&self, root: &Path, id: u128) -> Result<(), String> {
        write_secret(&path(root, id), &serde_json::to_string(self).map_err(|e| e.to_string())?)
    }

    pub(super) fn apply(
        &self,
        root: &Path,
        id: u128,
    ) -> Result<Vec<(Classification, MarkWrite)>, String> {
        observe_locked(
            root,
            &self.account,
            self.class.as_deref(),
            None,
            &[(0, ZaiObservation::Response(self.response))],
            random_jitter,
            Some(id),
        )
    }
}

/// A corrupt receipt is skipped with a warning rather than failing every
/// marks read and key selection for the provider.
fn read_receipt(root: &Path, id: u128) -> Option<Receipt> {
    match read_json::<Receipt>(&path(root, id)) {
        Ok(receipt) => receipt,
        Err(error) => {
            log::warn!("ignoring unreadable proxy response receipt: {error}");
            None
        }
    }
}

pub(super) fn ids(root: &Path) -> Result<Vec<u128>, String> {
    let entries = match fs::read_dir(dir(root)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read proxy response queue: {e}")),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            log::warn!("ignoring foreign entry {:?} in {}", entry.file_name(), dir(root).display());
            continue;
        };
        if crate::fs_util::is_staging_name(name) {
            continue;
        }
        match Uuid::parse_str(name) {
            Ok(id) if id.to_string() == name => ids.push(id.as_u128()),
            // One foreign file must not stall key selection for the provider.
            _ => log::warn!("ignoring foreign entry {name:?} in {}", dir(root).display()),
        }
    }
    Ok(ids)
}

/// Conservative holds for refusals no lock holder has installed yet, so a
/// contended read can withhold the refused account without blocking.
pub(super) fn interim_marks(root: &Path, ids: &[u128]) -> Result<Vec<BadMark>, String> {
    let mut marks = Vec::new();
    for &id in ids {
        let Some(receipt) = read_receipt(root, id) else {
            continue;
        };
        let (at_ms, until) = match receipt.response {
            ZaiResponse::Success { .. } => continue,
            ZaiResponse::Refusal { at_ms } => (at_ms, at_ms / 1000 + 30),
            ZaiResponse::Hold { at_ms, until, .. } => (at_ms, until),
        };
        marks.push(BadMark {
            name: receipt.account,
            reason: "unapplied Z.ai refusal".into(),
            marked_at: at_ms / 1000,
            resets_at: Some(until),
            model_class: receipt.class,
            observed_at: Some(at_ms / 1000),
            operator: None,
        });
    }
    Ok(marks)
}

// Only the holder of the pool lock consumes receipts. Finish a receipt as
// part of installing its journal, so an interrupted install cannot count
// the same response again or choose new jitter on replay.
pub(super) fn remove(root: &Path, id: u128) -> Result<(), String> {
    match fs::remove_file(path(root, id)) {
        Ok(()) => {
            #[cfg(unix)]
            fs::File::open(dir(root))
                .and_then(|dir| dir.sync_all())
                .map_err(|e| e.to_string())?;
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot finish proxy response receipt: {e}")),
    }
}

pub(super) fn recover(root: &Path) -> Result<(), String> {
    drain(root, None).map(|_| ())
}

pub(super) fn drain(
    root: &Path,
    requested: Option<u128>,
) -> Result<Option<Vec<(Classification, MarkWrite)>>, String> {
    let mut requested_writes = None;
    for id in ids(root)? {
        if let Some(receipt) = read_receipt(root, id) {
            if is_registered(root, "zai", &receipt.account)? {
                let writes = receipt.apply(root, id)?;
                if Some(id) == requested {
                    requested_writes = Some(writes);
                }
            } else {
                remove(root, id)?;
            }
        }
    }
    Ok(requested_writes)
}
