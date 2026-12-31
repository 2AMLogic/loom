//! The daemon's session scratch pass. Scheduled and eager callers already
//! share the parent's walk slot. Key the cooldown and policy by scratch root
//! because a marked session has no repository owner.

mod tree;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rustix::fs::{self, Mode};
use serde_json::Value;

use super::{mount_boundary, process_activity, IDLE_WINDOW_SECS};
use crate::event_bus::EventBus;
use crate::host_wide_cooldown::PerRepoCooldown;
use crate::workspace_registry::WorkspaceRegistry;
use crate::{config_resolver, roll_pause, scratch_reclaim, session_scratch};

const EVENT_TOPIC: &str = "daemon.session_scratch.reaped";
static COOLDOWN: PerRepoCooldown = PerRepoCooldown::new();

#[derive(Clone, Copy)]
struct Policy {
    enabled: bool,
    dry_run: bool,
    idle_secs: i64,
    interval_secs: u64,
}

/// One physical scratch directory: every path the workspaces configure for it
/// (bind mounts keep distinct canonical names), who configures it, and their
/// merged policy.
struct SharedRoot {
    workspaces: BTreeSet<PathBuf>,
    paths: BTreeSet<PathBuf>,
    policy: Policy,
}

type Identity = (u64, u64);

fn directory_identity(path: &Path) -> std::io::Result<Identity> {
    std::fs::metadata(path).map(|m| (m.dev(), m.ino()))
}

/// Fails when any workspace's config cannot be read: its root and its holds are
/// then unknown, so nothing may be removed.
fn policies(
    workspaces: &[PathBuf],
    home: Option<&Path>,
    env_root: Option<&OsStr>,
    identity: &dyn Fn(&Path) -> std::io::Result<Identity>,
) -> Result<BTreeMap<Identity, SharedRoot>> {
    let mut policies = BTreeMap::<Identity, SharedRoot>::new();
    let home_physical = home.map(Path::canonicalize).transpose()?;
    for ws in workspaces {
        // One checked snapshot supplies both the root and the reclaim policy.
        let effective = config_resolver::resolve_effective_config_checked(ws)
            .with_context(|| format!("scratch policy of {} is unknown", ws.display()))?;
        // The allocator's precedence: a host root wins before the config value
        // is looked at, so a malformed value cannot drop this workspace's holds.
        let supplied = match env_root.filter(|v| !v.is_empty()) {
            Some(env) => Some(env),
            None => match config_resolver::get_path(&effective, session_scratch::ROOT_CONFIG_KEY) {
                Some(Value::String(s)) if !s.is_empty() => Some(OsStr::new(s)),
                Some(Value::String(_) | Value::Null) | None => None,
                Some(_) => continue,
            },
        };
        let Ok(root) = session_scratch::resolve_root(None, home, supplied).root else {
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
        let config = scratch_reclaim::scratch_reclaim_config_in(&effective);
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
            .entry(identity(&root)?)
            .and_modify(|shared| {
                shared.workspaces.insert(ws.clone());
                shared.paths.insert(root.clone());
                shared.policy.enabled &= policy.enabled;
                shared.policy.dry_run |= policy.dry_run;
                shared.policy.idle_secs = shared.policy.idle_secs.max(policy.idle_secs);
                shared.policy.interval_secs = shared.policy.interval_secs.max(policy.interval_secs);
            })
            .or_insert_with(|| SharedRoot {
                workspaces: BTreeSet::from([ws.clone()]),
                paths: BTreeSet::from([root.clone()]),
                policy,
            });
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
            // Issue claims and PR claims: startup adopts live runs from both.
            if name
                .to_str()
                .and_then(|n| n.strip_prefix("issue-").or_else(|| n.strip_prefix("pr-")))
                .and_then(|n| n.parse::<u32>().ok())
                .is_none()
            {
                continue;
            }
            let owner = entry.path().join("owner.json");
            let raw =
                std::fs::read_to_string(&owner).with_context(|| owner.display().to_string())?;
            if crate::sweep_registry::resume_handle::live_owner_may_hold(&raw, &pause_root, id)
                .with_context(|| format!("unreadable session identity at {}", owner.display()))?
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) fn run_for(workspace: &Path, bus: &EventBus) -> Result<()> {
    run_with(workspace, bus, Utc::now(), &process_activity::directory_in_use)
}

fn run_with(
    workspace: &Path,
    bus: &EventBus,
    now: DateTime<Utc>,
    directory_in_use: &dyn Fn(&Path) -> Option<bool>,
) -> Result<()> {
    let trigger = workspace.canonicalize()?;
    let workspaces = WorkspaceRegistry::load_default()?
        .effective_roots(workspace)
        .into_iter()
        .map(|ws| ws.canonicalize())
        .collect::<std::io::Result<Vec<_>>>()?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let env_root = std::env::var_os(session_scratch::ROOT_ENV);
    let roots = policies(&workspaces, home.as_deref(), env_root.as_deref(), &directory_identity)?;
    let manifest =
        crate::auto_update::pause_manifest::manifest_path().context("no roll state directory")?;
    if !roll_clear(&manifest) {
        return Ok(());
    }
    for (identity, shared) in &roots {
        let (Some(key), policy) = (shared.paths.first(), shared.policy) else {
            continue;
        };
        // The tick was admitted by the triggering workspace's reaper switches,
        // which say nothing about a root only other workspaces configure.
        if !shared.workspaces.contains(&trigger)
            || !policy.enabled
            || COOLDOWN
                .active_since_secs(key, now, policy.interval_secs)
                .is_some()
        {
            continue;
        }
        // A scratch tree must never absorb a second configured scratch root.
        if roots.iter().any(|(peer, other)| {
            peer != identity
                && other
                    .paths
                    .iter()
                    .any(|p| shared.paths.iter().any(|own| p.starts_with(own)))
        }) {
            continue;
        }
        let paths: Vec<PathBuf> = shared.paths.iter().cloned().collect();
        if let Err(err) = sweep(
            *identity,
            &paths,
            policy,
            now.timestamp(),
            &workspaces,
            &manifest,
            directory_in_use,
            bus,
        ) {
            log::warn!("session scratch scan of {} incomplete: {err:#}", key.display());
        }
        COOLDOWN.record(key, now);
    }
    Ok(())
}

/// A process may reach the tree through any of the root's paths.
fn any_path_in_use(
    paths: &[PathBuf],
    name: &str,
    directory_in_use: &dyn Fn(&Path) -> Option<bool>,
) -> Option<bool> {
    let mut answer = Some(false);
    for root in paths {
        match directory_in_use(&root.join(name)) {
            Some(true) => return Some(true),
            Some(false) => {}
            None => answer = None,
        }
    }
    answer
}

/// `expected` is the directory `policy` was merged for. A volume remounted
/// since discovery has holds of its own, so it waits for the next pass.
#[allow(clippy::too_many_arguments)]
fn sweep(
    expected: Identity,
    paths: &[PathBuf],
    policy: Policy,
    now: i64,
    workspaces: &[PathBuf],
    manifest: &Path,
    directory_in_use: &dyn Fn(&Path) -> Option<bool>,
    bus: &EventBus,
) -> Result<()> {
    let root = paths.first().context("scratch root without a path")?;
    let parent = File::from(fs::open(root, mount_boundary::OPEN_DIR, Mode::empty())?);
    let parent_stat = parent.metadata()?;
    anyhow::ensure!(
        (parent_stat.dev(), parent_stat.ino()) == expected,
        "scratch root changed since its policy was read"
    );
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
        // Left by an interrupted pass. The next one judges it afresh.
        if let Some(id) = name
            .to_str()
            .and_then(|n| n.strip_prefix(session_scratch::QUARANTINE_PREFIX))
            .filter(|id| session_scratch::plausible_session_id(id))
        {
            // A busy or unreadable entry is deferred; the others still run.
            if let Err(err) = session_scratch::try_restore_quarantined(&root.join(id)) {
                log::warn!("session scratch recovery of {id} deferred: {err}");
            }
            return Ok(());
        }
        let Some(id) = name
            .to_str()
            .filter(|id| session_scratch::plausible_session_id(id))
        else {
            return Ok(());
        };
        let Some(tree) = tree::IdleTree::inspect(&parent, id, mount, cutoff) else {
            return Ok(());
        };
        match any_path_in_use(paths, id, directory_in_use) {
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
            let removed = tree.remove(root, &parent, id, mount, cutoff, &mut |held| {
                match any_path_in_use(paths, held, directory_in_use) {
                    Some(false) => {}
                    Some(true) => return Ok(false),
                    None => {
                        unknown_process += 1;
                        return Ok(false);
                    }
                }
                let held_by_daemon =
                    daemon_holds_session(workspaces, id).map_err(std::io::Error::other)?;
                Ok(!held_by_daemon && roll_clear(manifest))
            });
            match removed {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(err) => {
                    log::warn!(
                        "session scratch cleanup of {} incomplete: {err}",
                        entry.path().display()
                    );
                    return Ok(());
                }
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
