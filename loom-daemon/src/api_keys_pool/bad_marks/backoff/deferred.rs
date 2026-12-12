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
        let path = path(root, id);
        if matches!(self.response, ZaiResponse::Success { .. }) {
            // Publish a reset before the next request. It need not survive a
            // power loss: losing it conservatively keeps the previous streak.
            let queue = dir(root);
            fs::create_dir_all(&queue).map_err(|e| e.to_string())?;
            let mut tmp = tempfile::Builder::new()
                .prefix(crate::fs_util::STAGING_PREFIX)
                .rand_bytes(crate::fs_util::STAGING_RAND_LEN)
                .tempfile_in(queue)
                .map_err(|e| e.to_string())?;
            serde_json::to_writer(&mut tmp, self).map_err(|e| e.to_string())?;
            tmp.persist(path).map_err(|e| e.to_string())?;
            return Ok(());
        }
        write_secret(&path, &serde_json::to_string(self).map_err(|e| e.to_string())?)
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
/// marks read and key selection. A genuine I/O failure on a recognized
/// receipt is propagated so eligibility is never reported unverified.
pub(super) fn read_receipt(root: &Path, id: u128) -> Result<Option<Receipt>, String> {
    let file = path(root, id);
    let bytes = match fs::read(&file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", file.display())),
    };
    match serde_json::from_slice(&bytes) {
        Ok(receipt) => Ok(Some(receipt)),
        Err(error) => {
            log::warn!("invalid proxy response receipt: {error}");
            Ok(None)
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
    ids.sort_unstable();
    Ok(ids)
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
        if let Some(receipt) = read_receipt(root, id)? {
            if is_registered(root, "zai", &receipt.account)? {
                let writes = receipt.apply(root, id)?;
                if Some(id) == requested {
                    requested_writes = Some(writes);
                }
                continue;
            }
        }
        // A receipt for a removed account or an invalid JSON document cannot
        // be installed. Only the lock holder disposes of it.
        remove(root, id)?;
    }
    Ok(requested_writes)
}
