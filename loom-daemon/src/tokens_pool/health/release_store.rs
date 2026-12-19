//! Host-wide ordering evidence. A fresh observation advances one small file
//! even when no workspace has a health row. Readers of delayed quota events
//! consult it under their normal workspace lock.
use super::{MkdirLock, MAX_EXHAUSTION_RESET_HORIZON_SECS};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub(super) type Observations = BTreeMap<String, u64>;

pub(super) fn directory(workspace: &Path) -> PathBuf {
    if let Some(root) = super::super::paths::shared_accounts_root() {
        return root.join(".loom");
    }
    // Disabling the shared credential registry does not disable host-wide
    // quota observations. Tests must never write into the real home.
    #[cfg(not(test))]
    if let Some(root) = dirs::home_dir() {
        return root.join(".loom");
    }
    workspace.join(".loom")
}

pub(super) fn read(dir: &Path) -> Result<Observations> {
    let path = dir.join("codex-quota-releases.json");
    match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("invalid {}", path.display()))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Observations::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Unreadable release evidence cannot justify ignoring an exhaustion. The
/// independent workspace health record still carries its last actual release.
pub(super) fn read_or_warn(dir: &Path) -> Observations {
    read(dir).unwrap_or_else(|error| {
        log::warn!("could not read Codex release evidence in {}: {error}", dir.display());
        Observations::new()
    })
}

pub(super) fn remember(dir: &Path, releases: &Observations, now: u64) -> Result<()> {
    let advances = |old: &Observations| releases.iter().any(|(name, at)| old.get(name) < Some(at));
    if !advances(&read(dir)?) {
        return Ok(());
    }
    // The root (shared accounts root or isolated workspace) must still exist.
    match fs::create_dir(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let _lock =
        MkdirLock::acquire(&dir.join("codex-quota-releases.lock")).map_err(anyhow::Error::msg)?;
    let mut observations = read(dir)?;
    if !advances(&observations) {
        return Ok(());
    }
    observations.retain(|_, at| now.saturating_sub(*at) <= MAX_EXHAUSTION_RESET_HORIZON_SECS);
    for (name, &at) in releases {
        let stored = observations.entry(name.clone()).or_default();
        *stored = (*stored).max(at);
    }
    crate::fs_util::write_atomic_in_existing_dir(
        &dir.join("codex-quota-releases.json"),
        &serde_json::to_vec(&observations)?,
        crate::fs_util::AtomicOpts::default(),
    )?;
    Ok(())
}

pub(super) fn record(observations: &mut Observations, name: String, observed_at: u64) {
    let at = observations.entry(name).or_default();
    *at = (*at).max(observed_at);
}
