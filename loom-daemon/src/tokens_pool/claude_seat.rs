//! Per-seat Claude session containers (issue #14371, slice 1 of 3).
//!
//! The operator ruled (2AMLogic/2am#7380) that Claude steps run in a
//! persistent per-seat session container, one login per container, as Codex
//! does. A **seat** is a Claude account from the token pool whose container
//! `loom-claude-session-<name>` this module creates and manages, reusing the
//! Codex seam's [`ContainerRunner`] and the same hardened session image
//! (`docker/session/`, ADR-0017) rather than adding a dispatch path.
//!
//! This module owns registration and lifecycle. The host adapter selects a
//! token and enters the registered seat through `session-exec claude-seat`.
//!
//! # What a seat holds (and what it never does)
//!
//! * **Disjoint state.** Each seat owns `<seat root>/<name>/home`, bind-mounted
//!   at [`CONTAINER_CLAUDE_HOME`] and exported as `CLAUDE_CONFIG_DIR`, so its
//!   config, sessions and transcripts (everything Claude Code persists) are
//!   per seat. Two seats on one host share no directory.
//! * **No token on the container filesystem.** The OAuth token is *not*
//!   mounted, not passed in `docker run`, and the pool directory
//!   (`~/.loom/tokens`) is never mounted. The dispatcher passes the selected
//!   seat's token by name in the `docker exec` process environment only
//!   (slice 2). [`claude_seat_run_args`] is pure so a test can assert this.
//! * **Same posture as a Codex session container**: every capability dropped,
//!   `no-new-privileges`, no Docker socket, workspace narrowed to the
//!   registered repositories ([`super::session_mount_gate::create_roots`]).
//!
//! The Codex reconciler and `session_seats` only enumerate Codex accounts, so
//! a Claude seat is invisible to them by construction; `--restart
//! unless-stopped` brings it back after a Docker restart.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use serde::Serialize;

use super::account_registry::{
    account_inventory, account_matches_reference, AccountDescriptor, AccountProvider,
};
use super::seat::{self, SeatKind};
pub use super::seat::{is_seat, seat_dir, CONTAINMENT_LABEL, RUNTIME_LABEL};
use super::session_image::{self, ExtraMount, SessionImageConfig};
use super::session_lifecycle::{
    hardened_session_run_args, mark_session_managed, ContainerRunner, SessionRuntimeSpec,
    DEFAULT_SESSION_IMAGE,
};

/// Container-name prefix of a Claude seat: `loom-claude-session-<name>`,
/// parallel to Codex's `loom-codex-session-<name>`.
pub const CONTAINER_PREFIX: &str = "loom-claude-session-";

/// Where a seat's private Claude state is mounted inside the container. The
/// session image's user is `loom` (uid 1000, `docker/worker/MOUNT-CONTRACT.md` §3).
pub const CONTAINER_CLAUDE_HOME: &str = "/home/loom/.claude";

/// Overrides the machine-level seat-state root (default `~/.loom/claude-seats`).
/// An empty value disables seats.
pub const SEAT_ROOT_ENV: &str = "LOOM_CLAUDE_SEAT_ROOT";

/// Set by `session-exec claude-seat` on the in-container copy of the adapter,
/// which receives its credential from the host and draws none of its own.
/// Read by the launcher as one of the signs that a launch is already inside
/// a seat, so the host-side Claude draw stands down (#15975).
pub const ACTIVE_ENV: &str = "LOOM_CLAUDE_SEAT_ACTIVE";

/// The [`RUNTIME_LABEL`] value of a Claude seat.
pub const RUNTIME: &str = "claude";

/// The [`CONTAINMENT_LABEL`] value of a Claude seat, distinct from the
/// per-sweep `claude-ephemeral` shape `spawn-claude.sh` writes.
pub const CONTAINMENT: &str = "claude-session";

/// Subdirectory of a seat's directory that is mounted as its Claude home. The
/// adoption marker lives beside it, outside the mount.
const HOME_SUBDIR: &str = "home";

/// What the shared seat helpers need to know about a Claude seat (#16155): a
/// Claude seat's host runs a Claude token pool, so a token-pool path that does
/// not exist still shields.
const KIND: SeatKind = SeatKind {
    runtime: RUNTIME,
    label: "Claude",
    pool_noun: "the token pool",
    token_pools_must_exist: false,
};

/// The machine-level seat-state root: `$LOOM_CLAUDE_SEAT_ROOT`, else
/// `~/.loom/claude-seats`; `None` when explicitly disabled (empty override).
///
/// Never inside a repository checkout: it holds a login's session state, and
/// the credential policy keeps those out of every worktree.
///
/// Under `cfg(test)` an unset variable resolves to `None` rather than the real
/// home, so a test cannot touch an operator's live seats; tests pass roots
/// explicitly.
#[must_use]
pub fn seat_root() -> Option<PathBuf> {
    seat::seat_root_from_env(SEAT_ROOT_ENV, "claude-seats")
}

/// The container name of `name`'s seat. `name` must already be a validated
/// account name (letters, digits, `.`, `_`, `-`).
#[must_use]
pub fn container_name(name: &str) -> String {
    format!("{CONTAINER_PREFIX}{name}")
}

/// Whether `root` holds any registered Claude seat (`spawn-claude.sh`'s own
/// test: a `.session-managed.json` marker under the seat root).
#[must_use]
pub fn has_seats(root: &Path) -> bool {
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| super::session_lifecycle::is_session_managed(&entry.path()))
}

/// Where a Claude launch on `adapter` for `root` runs, by the transport
/// `spawn-claude.sh` picks (#14371, #17963): a seat when the host has seats
/// and the launch's `account` is an adopted one, an ephemeral container when
/// containment is on, else the host. With seats on the host, containment off and
/// no account named yet, the placement is undecided: the account decides.
#[must_use]
pub fn launch_environment(
    root: &Path,
    adapter: &Path,
    account: Option<&str>,
) -> crate::capability::LaunchEnvironment {
    use crate::capability::LaunchEnvironment;
    let inside = std::env::var_os("LOOM_SPAWN_CONTAINERIZED").is_some_and(|v| !v.is_empty());
    if inside {
        return LaunchEnvironment::Seat;
    }
    if let Some(seat_root) = seat_root().filter(|dir| has_seats(dir)) {
        return match account {
            Some(account) if is_seat(&seat_root, account) => LaunchEnvironment::Seat,
            // Either way a container: a seat's or an ephemeral one.
            _ if ephemeral(adapter, root) => LaunchEnvironment::Seat,
            Some(_) => LaunchEnvironment::Host,
            None => LaunchEnvironment::Unresolved,
        };
    }
    if ephemeral(adapter, root) {
        LaunchEnvironment::Seat
    } else {
        LaunchEnvironment::Host
    }
}

/// `spawn-claude.sh`'s ephemeral `docker run`: the two inputs it reads.
fn ephemeral(adapter: &Path, root: &Path) -> bool {
    crate::observability::agent_relay::containerized(&std::process::Command::new(adapter), root)
}

/// The directory mounted at [`CONTAINER_CLAUDE_HOME`]: the seat's whole
/// Claude state, disjoint from every other seat's.
#[must_use]
pub fn home_dir(root: &Path, name: &str) -> PathBuf {
    seat_dir(root, name).join(HOME_SUBDIR)
}

/// The `docker run` argv of a seat container. Pure, so the "no token on the
/// container filesystem" and "disjoint state" properties are unit-testable.
///
/// Mounts: the seat's own `claude_home` read-write; `roots` (the workspace
/// narrowed to registered repositories) read-write at their own host paths
/// (`MOUNT-CONTRACT.md` §1 path parity); `credentials` (the daemon's GitHub
/// App token dirs) read-only; `extra_mounts` read-only. Deliberately absent:
/// the Claude token pool, the operator's `~/.config/gh`, the Docker socket,
/// host network/PID namespaces and any added capability.
#[must_use]
#[allow(clippy::too_many_arguments)] // one positional arg per seat mount class + the memory cap (#16274)
pub fn claude_seat_run_args(
    container: &str,
    image: &str,
    claude_home: &Path,
    workspace: &Path,
    roots: &[PathBuf],
    credentials: &[PathBuf],
    extra_mounts: &[ExtraMount],
    memory: Option<&str>,
) -> Vec<String> {
    let runtime_args = [
        "-v".into(),
        format!("{}:{CONTAINER_CLAUDE_HOME}", claude_home.display()),
        "-e".into(),
        format!("CLAUDE_CONFIG_DIR={CONTAINER_CLAUDE_HOME}"),
    ];
    hardened_session_run_args(
        container,
        image,
        SessionRuntimeSpec {
            args: &runtime_args,
            labels: &[(RUNTIME_LABEL, RUNTIME), (CONTAINMENT_LABEL, CONTAINMENT)],
        },
        workspace,
        roots,
        credentials,
        extra_mounts,
        memory,
    )
}

/// Workspace, credential and operator-supplied mounts cannot expose the
/// host's selector or another seat, even through an ancestor or a symlink.
/// The private home is the only allowed bind from the seat-state tree.
pub(crate) fn check_mount_sources<'a>(
    home: &Path,
    workspace: &Path,
    others: impl Iterator<Item = &'a Path>,
) -> Result<()> {
    seat::check_seat_mount_sources(&KIND, &[home], workspace, others)
}

/// Create and start a seat container with the real `docker` CLI: the
/// `ProcessContainerRunner` half of [`ContainerRunner::create_claude_seat`].
///
/// # Errors
/// A mount root is refused, the workspace registry cannot narrow the mount, or
/// `docker run` fails.
pub fn docker_create_seat(
    container: &str,
    image: &str,
    claude_home: &Path,
    workspace: &Path,
    daemon_root: &Path,
    extra_mounts: &[ExtraMount],
) -> Result<()> {
    seat::docker_create_seat(
        image,
        workspace,
        daemon_root,
        extra_mounts,
        |sources| check_mount_sources(claude_home, workspace, sources.iter().copied()),
        |roots, credentials, memory| {
            claude_seat_run_args(
                container,
                image,
                claude_home,
                workspace,
                roots,
                credentials,
                extra_mounts,
                memory,
            )
        },
    )
}

/// What `accounts session status --provider claude` reports. Secret-free.
#[derive(Debug, Clone, Serialize)]
pub struct SeatStatus {
    pub schema_version: u32,
    pub runtime: &'static str,
    pub containment: &'static str,
    pub name: String,
    pub container_name: String,
    pub running: bool,
    pub restarting: bool,
    pub container_id: Option<String>,
    pub started_at: Option<String>,
    pub image: Option<String>,
    /// The seat's Claude home on the host (mounted at `mount_path`).
    pub claude_home: PathBuf,
    pub mount_path: &'static str,
    /// Registered as a seat (adopted by a prior `start`).
    pub seat_registered: bool,
    pub workspace: Option<PathBuf>,
}

/// Resolve `reference` (a pool account name or registered email) to its
/// Claude [`AccountDescriptor`]; the single choke point so a raw email never
/// reaches [`container_name`] or `docker`.
fn find_claude_account(workspace: &Path, reference: &str) -> Result<AccountDescriptor> {
    account_inventory(workspace, AccountProvider::Claude)?
        .into_iter()
        .find(|account| account_matches_reference(account, reference))
        .ok_or_else(|| {
            anyhow!(
                "Claude account {reference:?} is not in the token pool (checked account names \
                 and registered emails); provision it first with `loom-daemon tokens bootstrap`"
            )
        })
}

/// Lifecycle of Claude seat containers over the shared [`ContainerRunner`] seam.
pub struct ClaudeSeatLifecycle<R> {
    workspace: PathBuf,
    seat_root: PathBuf,
    runner: R,
    image: String,
    session_config: Option<SessionImageConfig>,
}

impl<R: ContainerRunner> ClaudeSeatLifecycle<R> {
    /// `image` defaults to [`DEFAULT_SESSION_IMAGE`]; the CLI resolves the
    /// configured `accounts.session.image` override (#14019) before this.
    pub fn new(
        workspace: impl Into<PathBuf>,
        seat_root: impl Into<PathBuf>,
        runner: R,
        image: Option<String>,
    ) -> Self {
        Self {
            workspace: workspace.into(),
            seat_root: seat_root.into(),
            runner,
            image: image.unwrap_or_else(|| DEFAULT_SESSION_IMAGE.to_string()),
            session_config: None,
        }
    }

    /// Apply the resolved `accounts.session` settings (#14019): the extra
    /// read-only mounts ride every create, and the digest-pinned override
    /// image is bundle-verified before any create that uses it.
    #[must_use]
    pub fn with_session_config(mut self, config: Option<SessionImageConfig>) -> Self {
        self.session_config = config;
        self
    }

    /// Register `name` as a seat and launch (or reuse, or resume) its
    /// container from the configured session image. One login per container:
    /// the container is named for, and mounts only, this account's state.
    ///
    /// Re-`start` of a running seat is idempotent; a seat running against a
    /// different workspace is refused (a bind mount cannot change without
    /// recreating the container).
    ///
    /// # Errors
    /// The account is not in the Claude token pool, the image fails its bundle
    /// verification, the container is crash-looping, or Docker fails.
    pub fn start(&self, name: &str, workspace: Option<&Path>) -> Result<SeatStatus> {
        let account = find_claude_account(&self.workspace, name)?;
        let name = account.id.name.as_str();
        let container = container_name(name);
        let requested = workspace.map_or_else(|| self.workspace.clone(), Path::to_path_buf);
        super::session_mount_gate::check_host_volumes([home_dir(&self.seat_root, name).as_path()])?;
        seat::start_container(&self.runner, &KIND, name, &container, &requested, || {
            session_image::verify_configured_image(
                self.session_config.as_ref(),
                &self.image,
                &self.runner,
            )?;
            let home = ensure_seat_dirs(&self.seat_root, name)?;
            self.runner.create_claude_seat(
                &container,
                &self.image,
                &home,
                &requested,
                &self.workspace,
                session_image::configured_extra_mounts(self.session_config.as_ref()),
            )
        })?;
        // Idempotent; also covers resuming a container whose state directory
        // was removed, so the marker below always has somewhere to land.
        ensure_seat_dirs(&self.seat_root, name)?;
        mark_session_managed(&seat_dir(&self.seat_root, name), &container)?;
        self.status(name)
    }

    /// Report the seat's container state.
    ///
    /// # Errors
    /// The account is not in the Claude token pool, or Docker cannot be asked.
    pub fn status(&self, name: &str) -> Result<SeatStatus> {
        let account = find_claude_account(&self.workspace, name)?;
        let name = account.id.name.as_str();
        let container = container_name(name);
        let state = self.runner.inspect(&container)?;
        Ok(SeatStatus {
            schema_version: 1,
            runtime: RUNTIME,
            containment: CONTAINMENT,
            name: name.to_string(),
            container_name: container,
            running: state.as_ref().is_some_and(|s| s.running),
            restarting: state.as_ref().is_some_and(|s| s.restarting),
            container_id: state.as_ref().map(|s| s.id.clone()),
            started_at: state.as_ref().and_then(|s| s.started_at.clone()),
            image: state.as_ref().and_then(|s| s.image.clone()),
            claude_home: home_dir(&self.seat_root, name),
            mount_path: CONTAINER_CLAUDE_HOME,
            seat_registered: is_seat(&self.seat_root, name),
            workspace: state.and_then(|s| s.workspace),
        })
    }

    /// Every Claude pool account with its seat state: which are registered
    /// seats, and the runtime and image each seat's container runs (#14371
    /// AC8). Unregistered accounts are listed too (`seat_registered: false`),
    /// since they dispatch on the host or per-sweep.
    ///
    /// # Errors
    /// The Claude token pool cannot be read, or Docker cannot be asked.
    pub fn list(&self) -> Result<Vec<SeatStatus>> {
        account_inventory(&self.workspace, AccountProvider::Claude)?
            .iter()
            .map(|account| self.status(&account.id.name))
            .collect()
    }

    /// Tear the container down cleanly (`docker stop` then `rm`). Refuses an
    /// in-flight `docker exec` unless `force` — the restart-safety contract
    /// never SIGKILLs active work. The seat stays registered and its state
    /// directory is kept: a later `start` resumes the same login.
    ///
    /// # Errors
    /// An exec is in flight and `force` is unset, or Docker fails.
    pub fn stop(&self, name: &str, force: bool) -> Result<SeatStatus> {
        let account = find_claude_account(&self.workspace, name)?;
        let name = account.id.name.as_str();
        seat::stop_container(&self.runner, &KIND, name, &container_name(name), force)?;
        self.status(name)
    }
}

/// Create the seat's directory tree (owner-only) and return the mounted home.
fn ensure_seat_dirs(root: &Path, name: &str) -> Result<PathBuf> {
    let [home] = seat::ensure_seat_subdirs(root, name, [HOME_SUBDIR])?;
    Ok(home)
}

#[cfg(test)]
mod tests;
