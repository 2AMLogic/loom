//! Helpers shared by every per-seat session container kind: the Claude seat
//! ([`super::claude_seat`], #14371) and the OpenCode seat
//! ([`super::opencode_seat`], #14370). A kind keeps its own public surface —
//! container-name prefix, mounted paths, `docker run` argv, lifecycle type —
//! and delegates what every kind does the same way here, so a third kind
//! (#16152) adds its own binding and never a third copy (issue #16155):
//! resolving the seat-state root, laying out a seat's owner-only directories,
//! refusing mounts that would expose a pool or another seat, and the
//! inspect → reuse / resume / create → stop container lifecycle. What differs
//! between kinds is data: a [`SeatKind`].

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use super::session_image::ExtraMount;
use super::session_lifecycle::{
    is_session_managed, resolve_host_session_mounts, session_memory_limit, ContainerRunner,
    ContainerState, ProcessContainerRunner, STOP_GRACE,
};

/// Container label naming the runtime a session container serves. One label
/// vocabulary for every seat kind, so a reader never needs to know which
/// runtime it is inspecting.
pub const RUNTIME_LABEL: &str = "loom.session-runtime";

/// Container label and `containment=` telemetry value of a seat, distinct
/// from the per-sweep ephemeral shapes the `spawn-*` scripts write.
pub const CONTAINMENT_LABEL: &str = "loom.containment";

/// What one seat kind supplies to the shared helpers: the words its refusals
/// and recreate instructions use, and how strictly its mount check shields
/// token-pool paths.
#[derive(Debug, Clone, Copy)]
pub struct SeatKind {
    /// The runtime: the `--provider` value of every recreate instruction
    /// (`claude`, `opencode`).
    pub runtime: &'static str,
    /// How a refusal names the seat kind (`Claude`, `OpenCode`).
    pub label: &'static str,
    /// How a refusal names the pools a mount must never overlap (`the token
    /// pool`, `a credential pool`).
    pub pool_noun: &'static str,
    /// Whether a token-pool path must exist to be shielded (`false` for a
    /// kind whose host always runs a token pool, `true` for one whose host
    /// need not: its per-repo fallback is then a phantom — no directory, no
    /// credential — that must not make every workspace unmountable).
    pub token_pools_must_exist: bool,
}

/// The machine-level seat-state root: `$env_var`, else
/// `~/.loom/<default_subdir>`; `None` when explicitly disabled (empty
/// override). Under `cfg(test)` an unset variable also resolves to `None`,
/// so a test cannot touch an operator's live seats — which is why
/// `default_subdir` is unused there, on purpose.
#[must_use]
pub fn seat_root_from_env(
    env_var: &str,
    #[cfg_attr(test, allow(unused_variables))] default_subdir: &str,
) -> Option<PathBuf> {
    match std::env::var(env_var) {
        Ok(value) if value.trim().is_empty() => None,
        Ok(value) => Some(PathBuf::from(value.trim())),
        #[cfg(test)]
        Err(_) => None,
        #[cfg(not(test))]
        Err(_) => dirs::home_dir().map(|home| home.join(".loom").join(default_subdir)),
    }
}

/// A seat's own directory: the adoption marker lives here, beside the
/// mounted state subdirectories.
#[must_use]
pub fn seat_dir(root: &Path, name: &str) -> PathBuf {
    root.join(name)
}

/// `true` iff `name` has been registered as a seat (adopted by its
/// lifecycle's `start`, which writes the marker [`seat_dir`] holds).
#[must_use]
pub fn is_seat(root: &Path, name: &str) -> bool {
    is_session_managed(&seat_dir(root, name))
}

/// Create the seat's directory tree (owner-only) and return the mounted
/// state directories, in `subdirs` order.
///
/// `set_permissions` follows symlinks, so a state directory that is already
/// one is refused: never chmod or mount an alias of another seat or a
/// credential pool.
///
/// # Errors
/// A state directory is a symlink, or cannot be created or restricted.
pub fn ensure_seat_subdirs<const N: usize>(
    root: &Path,
    name: &str,
    subdirs: [&str; N],
) -> Result<[PathBuf; N]> {
    let dirs: [PathBuf; N] = subdirs.map(|sub| seat_dir(root, name).join(sub));
    for dir in &dirs {
        if std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.file_type().is_symlink()) {
            bail!("seat state directory {} is a symlink; refusing to use it", dir.display());
        }
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create seat state directory {}", dir.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in std::iter::once(seat_dir(root, name)).chain(dirs.iter().cloned()) {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .with_context(|| format!("failed to restrict {}", dir.display()))?;
        }
    }
    Ok(dirs)
}

/// Workspace, credential and operator-supplied mounts cannot expose the
/// host's pools or another seat, even through an ancestor or a symlink. The
/// seat's own state directories — `state_dirs`, each `<seat root>/<name>/<sub>`
/// and mounted read-write — are the only allowed binds from the seat-state
/// tree; `others` is every other mount's host source.
///
/// # Errors
/// A state directory is not the seat's own registered directory or overlaps
/// a pool, or one of `others` overlaps the seat-state tree or a pool.
pub fn check_seat_mount_sources<'a>(
    kind: &SeatKind,
    state_dirs: &[&Path],
    workspace: &Path,
    others: impl Iterator<Item = &'a Path>,
) -> Result<()> {
    use crate::workspace_registry::normalize_path;
    let label = kind.label;
    let invalid = move || format!("invalid {label} seat state directory");
    let seat_dir = state_dirs
        .first()
        .and_then(|dir| dir.parent())
        .with_context(invalid)?;
    let seat_root = seat_dir.parent().with_context(invalid)?;
    let root = normalize_path(seat_root);
    let overlaps = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
    let pools = shielded_pools(workspace, kind);
    // Every state directory is an RW bind, so each must be the seat's own
    // directory, not an alias (symlink) of another seat or a credential pool.
    for dir in state_dirs {
        let registered = root.join(dir.strip_prefix(seat_root)?);
        if normalize_path(dir) != registered || pools.iter().any(|pool| overlaps(pool, &registered))
        {
            bail!(
                "{} seat state directory {} aliases another directory or overlaps {}",
                kind.label,
                dir.display(),
                kind.pool_noun
            );
        }
    }
    for source in others {
        let source = normalize_path(source);
        if overlaps(&source, &root) || pools.iter().any(|dir| overlaps(&source, dir)) {
            bail!(
                "refusing {} seat mount {} overlapping seat state or {}",
                kind.label,
                source.display(),
                kind.pool_noun
            );
        }
    }
    Ok(())
}

/// Every pool directory a seat mount must never overlap, normalized: the
/// shared and effective token pools, and the shared API-key pool wherever it
/// exists. The pool that supplies the credential is protected, not only the
/// shared one: a populated legacy pool in a workspace outside Git resolves
/// there.
fn shielded_pools(workspace: &Path, kind: &SeatKind) -> Vec<PathBuf> {
    use crate::workspace_registry::normalize_path;
    let token_pools = super::paths::shared_tokens_dir()
        .into_iter()
        .chain(std::iter::once(super::paths::resolve_tokens_dir(workspace)));
    let pools = if kind.token_pools_must_exist {
        token_pools.filter(|path| path.exists()).collect::<Vec<_>>()
    } else {
        token_pools.collect::<Vec<_>>()
    };
    pools
        .into_iter()
        .chain(crate::api_keys_pool::paths::shared_api_keys_dir().filter(|path| path.exists()))
        .map(|path| normalize_path(&path))
        .collect()
}

/// The container half of a seat's `start`, shared by every kind: reuse a
/// running seat, refuse one that is crash-looping or runs against another
/// workspace, resume a stopped one, and only when no container exists run
/// `create` — the kind's own image verification and create.
///
/// # Errors
/// The container is crash-looping or runs against another workspace, Docker
/// fails, or `create` does.
pub fn start_container<R: ContainerRunner + ?Sized>(
    runner: &R,
    kind: &SeatKind,
    name: &str,
    container: &str,
    requested: &Path,
    create: impl FnOnce() -> Result<()>,
) -> Result<()> {
    match runner.inspect(container)? {
        // Checked before `running`: Docker reports `Running=true,
        // Restarting=true` while it backs off a crashed container, and a
        // runner is free to surface that pair as-is.
        Some(state) if state.restarting => bail!(
            "seat {name:?} ({container}) is restarting — Docker is backing off before \
             restarting a crashed container. Recreate it: `loom-daemon accounts session \
             stop {name} --provider {} --force`, then start it again",
            kind.runtime
        ),
        Some(state) if state.running => check_workspace_match(kind, name, &state, requested)?,
        Some(state) => {
            check_workspace_match(kind, name, &state, requested)?;
            runner.start_existing(container)?;
        }
        None => create()?,
    }
    Ok(())
}

/// Refuse a seat whose container was created against another workspace: a
/// bind mount cannot change without recreating the container.
fn check_workspace_match(
    kind: &SeatKind,
    name: &str,
    state: &ContainerState,
    requested: &Path,
) -> Result<()> {
    if let Some(existing) = &state.workspace {
        if existing != requested {
            bail!(
                "seat {name:?} is already running with workspace {} mounted; stop it first \
                 (`loom-daemon accounts session stop {name} --provider {}`) before starting \
                 it against a different workspace ({})",
                existing.display(),
                kind.runtime,
                requested.display()
            );
        }
    }
    Ok(())
}

/// The container half of a seat's `stop`, shared by every kind: `docker stop`
/// then `rm`, refusing an in-flight `docker exec` unless `force` — the
/// restart-safety contract never SIGKILLs active work. The seat stays
/// registered and its state directories are kept: a later `start` resumes
/// the same login.
///
/// # Errors
/// An exec is in flight and `force` is unset, or Docker fails.
pub fn stop_container<R: ContainerRunner + ?Sized>(
    runner: &R,
    kind: &SeatKind,
    name: &str,
    container: &str,
    force: bool,
) -> Result<()> {
    if let Some(state) = runner.inspect(container)? {
        if !force && state.running && runner.has_active_exec(container)? {
            bail!(
                "seat {name:?} has an in-flight `docker exec` (an active {} step); \
                 refusing to stop it. Wait for it to finish, or pass --force",
                kind.label
            );
        }
        runner.stop_and_remove(container, STOP_GRACE)?;
    }
    Ok(())
}

/// The real-`docker` create pipeline shared by every kind: resolve the host
/// mounts, refuse any whose source would expose a pool or the seat-state tree
/// (`check_mount_sources`), then run the kind's own `docker run` argv —
/// `run_args` receives the resolved workspace roots, credential
/// directories and the [`session_memory_limit`] cap.
///
/// # Errors
/// A mount root is refused, the workspace registry cannot narrow the mount, a
/// mount source is refused, or `docker run` fails.
pub fn docker_create_seat(
    image: &str,
    workspace: &Path,
    daemon_root: &Path,
    extra_mounts: &[ExtraMount],
    check_mount_sources: impl FnOnce(&[&Path]) -> Result<()>,
    run_args: impl FnOnce(&[PathBuf], &[PathBuf], Option<&str>) -> Vec<String>,
) -> Result<()> {
    let mounts = resolve_host_session_mounts(workspace, daemon_root, extra_mounts)?;
    let sources: Vec<&Path> = mounts
        .roots
        .iter()
        .chain(&mounts.credentials)
        .map(PathBuf::as_path)
        .chain(extra_mounts.iter().map(|mount| mount.host.as_path()))
        .collect();
    check_mount_sources(&sources)?;
    // One sizing rule for every session container (#16274).
    let memory = session_memory_limit(workspace);
    let args = run_args(&mounts.roots, &mounts.credentials, memory.as_deref());
    ProcessContainerRunner::run_create(image, &args)
}
