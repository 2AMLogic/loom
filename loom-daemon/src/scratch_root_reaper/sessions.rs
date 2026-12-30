//! The daemon's session scratch pass. Scheduled and eager callers already
//! share the parent's walk slot. Key the cooldown and policy by scratch root
//! because a marked session has no repository owner.

mod tree;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::Utc;
use rustix::fs::{self, Mode};

use super::{mount_boundary, process_activity, IDLE_WINDOW_SECS};
use crate::event_bus::EventBus;
use crate::host_wide_cooldown::PerRepoCooldown;
use crate::{roll_pause, scratch_reclaim, session_scratch, workspace_registry::WorkspaceRegistry};

const EVENT_TOPIC: &str = "daemon.session_scratch.reaped";
static COOLDOWN: PerRepoCooldown = PerRepoCooldown::new();

#[derive(Clone, Copy)]
struct Policy {
    enabled: bool,
    dry_run: bool,
    idle_secs: i64,
    interval_secs: u64,
}

fn policies(
    workspaces: &[PathBuf],
    home: Option<&Path>,
    env_root: Option<&OsStr>,
) -> Result<BTreeMap<PathBuf, Policy>> {
    let mut policies = BTreeMap::<PathBuf, Policy>::new();
    let home_physical = home.map(Path::canonicalize).transpose()?;
    for ws in workspaces {
        let Ok(root) = session_scratch::resolve_root(Some(ws), home, env_root).root else {
            continue;
        };
        let root = match root.canonicalize() {
            Ok(path) => path,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        // Apply the allocation floor to the physical root and every registered
        // checkout, including peers reached through a different spelling.
        if workspaces.iter().any(|repo| {
            session_scratch::screen_root(&root, home_physical.as_deref(), Some(repo)).is_err()
        }) {
            continue;
        }
        let config = scratch_reclaim::read_scratch_reclaim_config(ws);
        let policy = Policy {
            enabled: scratch_reclaim::resolve_enabled(&config),
            dry_run: config.dry_run == Some(true) || scratch_reclaim::resolve_dry_run(&config),
            idle_secs: i64::try_from(
                scratch_reclaim::resolve_max_age_hours(&config).saturating_mul(3600),
            )
            .unwrap_or(i64::MAX)
            .max(IDLE_WINDOW_SECS),
            interval_secs: scratch_reclaim::resolve_min_interval_secs(&config),
        };
        policies
            .entry(root)
            .and_modify(|shared| {
                shared.enabled &= policy.enabled;
                shared.dry_run |= policy.dry_run;
                shared.idle_secs = shared.idle_secs.max(policy.idle_secs);
                shared.interval_secs = shared.interval_secs.max(policy.interval_secs);
            })
            .or_insert(policy);
    }
    Ok(policies)
}

/// The pause manifest occupies its live path from before processes stop
/// until recovery archives it. Defer the entire pass during that handoff,
/// including when a new daemon cannot decode the old daemon's state.
fn roll_clear(manifest: &Path) -> bool {
    roll_pause::suppress::host_verified()
        && matches!(std::fs::symlink_metadata(manifest), Err(e) if e.kind() == ErrorKind::NotFound)
}

fn daemon_holds_session(workspaces: &[PathBuf], id: &str) -> Result<bool> {
    if crate::step_dispatch::session_ledger::holds_session(id)
        || roll_pause::live_runs::snapshot()
            .iter()
            .any(|run| run.claude_session_id.as_deref() == Some(id))
    {
        return Ok(true);
    }
    for ws in workspaces {
        let locks = crate::sweep_registry::SweepRegistryConfig::new(ws.clone()).locks_dir();
        let entries = match std::fs::read_dir(&locks) {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        let pause_root = roll_pause::default_pause_root(ws);
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            if name
                .to_str()
                .and_then(|n| n.strip_prefix("issue-")?.parse::<u32>().ok())
                .is_none()
            {
                continue;
            }
            let owner = entry.path().join("owner.json");
            let raw =
                std::fs::read_to_string(&owner).with_context(|| owner.display().to_string())?;
            let agent = crate::sweep_registry::resume_handle::agent_from_owner(&raw, &pause_root)
                .with_context(|| {
                format!("unreadable session identity at {}", owner.display())
            })?;
            if agent
                .resume_handle
                .as_ref()
                .and_then(|h| h.session_id.as_deref())
                == Some(id)
                && process_activity::pid_alive(agent.pid) != Some(false)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) fn run_for(workspace: &Path, bus: &EventBus) -> Result<()> {
    run_with(workspace, bus, &process_activity::directory_in_use)
}

fn run_with(
    workspace: &Path,
    bus: &EventBus,
    directory_in_use: &dyn Fn(&Path) -> Option<bool>,
) -> Result<()> {
    let workspaces = WorkspaceRegistry::load_default()?
        .effective_roots(workspace)
        .into_iter()
        .map(|ws| ws.canonicalize())
        .collect::<std::io::Result<Vec<_>>>()?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let env_root = std::env::var_os(session_scratch::ROOT_ENV);
    let roots = policies(&workspaces, home.as_deref(), env_root.as_deref())?;
    let manifest =
        crate::auto_update::pause_manifest::manifest_path().context("no roll state directory")?;
    if !roll_clear(&manifest) {
        return Ok(());
    }
    let now = Utc::now();
    for (root, policy) in &roots {
        if !policy.enabled
            || COOLDOWN
                .active_since_secs(root, now, policy.interval_secs)
                .is_some()
        {
            continue;
        }
        // A scratch tree must never absorb a second configured scratch root.
        if roots
            .keys()
            .any(|peer| peer != root && peer.starts_with(root))
        {
            continue;
        }
        if let Err(err) =
            sweep(root, *policy, now.timestamp(), &workspaces, &manifest, directory_in_use, bus)
        {
            log::warn!("session scratch scan of {} incomplete: {err:#}", root.display());
        }
        COOLDOWN.record(root, now);
    }
    Ok(())
}

fn sweep(
    root: &Path,
    policy: Policy,
    now: i64,
    workspaces: &[PathBuf],
    manifest: &Path,
    directory_in_use: &dyn Fn(&Path) -> Option<bool>,
    bus: &EventBus,
) -> Result<()> {
    let parent = File::from(fs::open(root, mount_boundary::OPEN_DIR, Mode::empty())?);
    let parent_stat = parent.metadata()?;
    let mount = mount_boundary::mount_id_at(&parent, Path::new("."))?;
    let cutoff = now.saturating_sub(policy.idle_secs);
    let mut count = 0u64;
    let mut bytes = 0u64;
    let mut unknown_process = 0u64;
    // A decision error preserves all remaining candidates. Report completed
    // removals even if a later entry or liveness record becomes unreadable.
    let scan = std::fs::read_dir(root)?.try_for_each(|entry| -> Result<()> {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .filter(|id| session_scratch::plausible_session_id(id))
        else {
            return Ok(());
        };
        let Some(tree) = tree::IdleTree::inspect(&parent, id, mount, cutoff) else {
            return Ok(());
        };
        match directory_in_use(&entry.path()) {
            Some(false) => {}
            Some(true) => return Ok(()),
            None => {
                unknown_process += 1;
                return Ok(());
            }
        }
        if daemon_holds_session(workspaces, id)? || !roll_clear(manifest) {
            return Ok(());
        }
        let current = std::fs::symlink_metadata(root)?;
        anyhow::ensure!(
            current.dev() == parent_stat.dev() && current.ino() == parent_stat.ino(),
            "scratch root moved during scan"
        );
        if !policy.dry_run {
            if let Err(err) = tree.remove(&parent, id, mount, cutoff) {
                log::warn!(
                    "session scratch cleanup of {} incomplete: {err}",
                    entry.path().display()
                );
                return Ok(());
            }
        }
        log::info!(
            "session scratch: {} {} ({} bytes)",
            if policy.dry_run {
                "would remove"
            } else {
                "removed"
            },
            entry.path().display(),
            tree.bytes
        );
        count += 1;
        bytes = bytes.saturating_add(tree.bytes);
        Ok(())
    });
    log::info!("session scratch {}: count={count} bytes={bytes} dry_run={} unknown_process={unknown_process}",
        root.display(), policy.dry_run);
    let _ = bus.publish_generic(EVENT_TOPIC, serde_json::json!({
        "root": root, "count": count, "bytes": bytes, "dry_run": policy.dry_run, "unknown_process": unknown_process
    }));
    scan
}

#[cfg(test)]
mod tests;
