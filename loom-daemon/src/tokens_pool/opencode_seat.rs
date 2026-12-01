//! Per-seat OpenCode session containers (issue #14370).
//!
//! The operator ruled (2AMLogic/2am#7380) that every runtime's steps may run
//! in one operator-built session image with **one login per container**. For
//! OpenCode that is a *seat*: a named login whose persistent container
//! `loom-opencode-session-<name>` this module creates and manages, reusing the
//! Codex seam's [`ContainerRunner`], the Claude seat's lifecycle shape
//! ([`super::claude_seat`], #14371) and the same hardened session image
//! rather than adding a dispatch path.
//!
//! # What a seat is
//!
//! Claude and Codex seats wrap an account another pool already holds (a token
//! file, a `CODEX_HOME` profile). OpenCode has no OAuth-account pool: its
//! logins live in `$XDG_DATA_HOME/opencode/auth.json`, written by
//! `opencode auth login` inside the harness. So an OpenCode seat **is** the
//! account: `accounts session start <name> --provider opencode` registers the
//! name and starts its container, and the operator logs in once inside it
//! (`docker exec -it loom-opencode-session-<name> opencode auth login`, or
//! the tmux attach). Every later step in that seat reads the same login.
//!
//! # What a seat holds (and what it never does)
//!
//! * **Disjoint state.** Each seat owns `<seat root>/<name>/data` and
//!   `<seat root>/<name>/config`, bind-mounted at [`CONTAINER_DATA_HOME`] and
//!   [`CONTAINER_CONFIG_HOME`] and exported as `XDG_DATA_HOME` /
//!   `XDG_CONFIG_HOME`. Two seats on one host share no directory, so they
//!   share no `auth.json` and no session store.
//! * **No credential at create time.** Nothing from a token pool, an API-key
//!   pool or the operator's environment is mounted or passed in `docker run`;
//!   the in-container `spawn-worker` receives the launch's credential by NAME
//!   in the `docker exec` process environment only (see
//!   `session_exec::opencode`). [`opencode_seat_run_args`] is pure so a test
//!   can assert this.
//! * **The CLI is verified, never installed.** The stock session image ships
//!   no OpenCode CLI; the operator's derived image
//!   (`docker/session/README.md` § "Derived session images") carries it at the
//!   version `guardrail-parity-native.md` records as tested. [`start`] probes
//!   the image once and refuses one whose CLI is missing or outside the
//!   guarded range, so plumbing-side installs cannot reintroduce host-style
//!   drift.
//! * **Same posture as every session container**: every capability dropped,
//!   `no-new-privileges`, no Docker socket, workspace narrowed to the
//!   registered repositories ([`super::session_mount_gate::create_roots`]),
//!   auto-update off.
//!
//! The Codex reconciler and `session_seats` only enumerate Codex accounts, so
//! an OpenCode seat is invisible to them by construction; `--restart
//! unless-stopped` brings it back after a Docker restart.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::Serialize;

use super::account_registry::validate_name;
use super::session_image::{self, ExtraMount, SessionImageConfig};
use super::session_lifecycle::{
    hardened_session_run_args, is_session_managed, mark_session_managed,
    resolve_host_session_mounts, session_memory_limit, ContainerRunner, ContainerState,
    ProcessContainerRunner, SessionRuntimeSpec, DEFAULT_SESSION_IMAGE, STOP_GRACE,
};

/// Container-name prefix of an OpenCode seat: `loom-opencode-session-<name>`,
/// parallel to Codex's `loom-codex-session-<name>` and Claude's
/// `loom-claude-session-<name>`.
pub const CONTAINER_PREFIX: &str = "loom-opencode-session-";

/// Where a seat's private state is mounted inside the container. The session
/// image's user is `loom` (uid 1000, `docker/worker/MOUNT-CONTRACT.md` §3).
pub const CONTAINER_SEAT_ROOT: &str = "/home/loom/.loom-opencode-seat";
/// The seat's `XDG_DATA_HOME` (`opencode/auth.json` and the session store).
pub const CONTAINER_DATA_HOME: &str = "/home/loom/.loom-opencode-seat/data";
/// The seat's `XDG_CONFIG_HOME` (`opencode/` configuration).
pub const CONTAINER_CONFIG_HOME: &str = "/home/loom/.loom-opencode-seat/config";

/// Overrides the machine-level seat-state root (default
/// `~/.loom/opencode-seats`). An empty value disables seats.
pub const SEAT_ROOT_ENV: &str = "LOOM_OPENCODE_SEAT_ROOT";

/// Set by the seat transport on the in-container `spawn-worker` re-exec: the
/// copy runs inside its seat, so it keeps the seat's XDG directories instead
/// of relocating them per launch (`native_tools::provision::state`).
pub const ACTIVE_ENV: &str = "LOOM_OPENCODE_SEAT_ACTIVE";

/// Container label naming the runtime a session container serves (the same
/// label key every seat writes).
pub const RUNTIME_LABEL: &str = "loom.session-runtime";
/// The [`RUNTIME_LABEL`] value of an OpenCode seat.
pub const RUNTIME: &str = "opencode";

/// Container label and `containment=` telemetry value of an OpenCode seat,
/// distinct from the per-sweep `native-ephemeral` shape and from
/// `claude-session`/`claude-ephemeral`.
pub const CONTAINMENT_LABEL: &str = "loom.containment";
/// The [`CONTAINMENT_LABEL`] value of an OpenCode seat.
pub const CONTAINMENT: &str = "opencode-session";

/// Variables a seat owns at the container level (its XDG homes, the
/// recursion and seat sentinels, auto-update off), or that name host state a
/// seat never receives (host paths, an external auth snapshot, the seat root).
/// A caller may not forward any of them by name into the exec: the container's
/// own values are the isolation, and a forwarded host value would silently
/// undo it. The same host-only set the per-sweep ephemeral shape withholds.
pub const RESERVED_ENV: &[&str] = &[
    ACTIVE_ENV,
    "LOOM_SPAWN_CONTAINERIZED",
    SEAT_ROOT_ENV,
    "LOOM_NATIVE_AUTH_FILE",
    "LOOM_NATIVE_TOOLS_DIR",
    "LOOM_NATIVE_GUARD_DIR",
    "LOOM_NATIVE_TOOL_BIN",
    "LOOM_DAEMON_BIN",
    "LOOM_DAEMON_SELF_BIN",
    "LOOM_OPENCODE_BIN",
    "LOOM_WORKSPACE",
    "XDG_DATA_HOME",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "OPENCODE_CONFIG_DIR",
    "OPENCODE_CONFIG_CONTENT",
    "OPENCODE_DISABLE_AUTOUPDATE",
    "HOME",
    "PATH",
    "TMPDIR",
];

/// Whether a caller may forward `name` by name into a seat exec.
#[must_use]
pub fn is_reserved_env(name: &str) -> bool {
    RESERVED_ENV.contains(&name)
}

/// Subdirectories of a seat's directory mounted as its data and config homes.
/// The adoption marker lives beside them, outside either mount.
const DATA_SUBDIR: &str = "data";
const CONFIG_SUBDIR: &str = "config";

/// The machine-level seat-state root: `$LOOM_OPENCODE_SEAT_ROOT`, else
/// `~/.loom/opencode-seats`; `None` when explicitly disabled (empty override).
///
/// Never inside a repository checkout: it holds a login's session state, and
/// the credential policy keeps those out of every worktree.
///
/// Under `cfg(test)` an unset variable resolves to `None` rather than the real
/// home, so a test cannot touch an operator's live seats; tests pass roots
/// explicitly.
#[must_use]
pub fn seat_root() -> Option<PathBuf> {
    match std::env::var(SEAT_ROOT_ENV) {
        Ok(value) if value.trim().is_empty() => None,
        Ok(value) => Some(PathBuf::from(value.trim())),
        #[cfg(test)]
        Err(_) => None,
        #[cfg(not(test))]
        Err(_) => dirs::home_dir().map(|home| home.join(".loom").join("opencode-seats")),
    }
}

/// The container name of `name`'s seat. `name` must already be a validated
/// account name (letters, digits, `.`, `_`, `-`).
#[must_use]
pub fn container_name(name: &str) -> String {
    format!("{CONTAINER_PREFIX}{name}")
}

/// A seat's own directory (holds the adoption marker, [`data_dir`] and
/// [`config_dir`]).
#[must_use]
pub fn seat_dir(root: &Path, name: &str) -> PathBuf {
    root.join(name)
}

/// The directory mounted at [`CONTAINER_DATA_HOME`]: the seat's OpenCode
/// data home (`opencode/auth.json`, sessions), disjoint from every other
/// seat's.
#[must_use]
pub fn data_dir(root: &Path, name: &str) -> PathBuf {
    seat_dir(root, name).join(DATA_SUBDIR)
}

/// The directory mounted at [`CONTAINER_CONFIG_HOME`]: the seat's OpenCode
/// config home.
#[must_use]
pub fn config_dir(root: &Path, name: &str) -> PathBuf {
    seat_dir(root, name).join(CONFIG_SUBDIR)
}

/// A seat's two mounted directories on the host, in the order they mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeatHomes<'a> {
    pub data: &'a Path,
    pub config: &'a Path,
}

/// `true` iff `name` has been registered as a seat (adopted by `start`).
#[must_use]
pub fn is_seat(root: &Path, name: &str) -> bool {
    is_session_managed(&seat_dir(root, name))
}

/// Resolve `reference` to a validated seat name. An OpenCode seat has no
/// pool to look a name up in, so the only resolution is validation: this is
/// the single choke point so a raw email, a path or a `..` never reaches
/// [`container_name`] or `docker` (Docker container names reject `@` and
/// `/`).
pub(crate) fn validate_seat_name(reference: &str) -> Result<&str> {
    validate_name(reference)
        .with_context(|| format!("invalid OpenCode seat name {reference:?}"))
        .map(|()| reference)
}

/// The `docker run` argv of a seat container. Pure, so the "no credential at
/// create time" and "disjoint state" properties are unit-testable.
///
/// Mounts: the seat's own `data` and `config` read-write; `roots` (the
/// workspace narrowed to registered repositories) read-write at their own
/// host paths (`MOUNT-CONTRACT.md` §1 path parity); `credentials` (the
/// daemon's GitHub App token dirs) read-only; `extra_mounts` read-only.
/// Deliberately absent: every token and API-key pool, the operator's
/// `~/.config/gh`, the Docker socket, host network/PID namespaces and any
/// added capability.
///
/// `memory` is the cap [`session_memory_limit`] resolved for the caller.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn opencode_seat_run_args(
    container: &str,
    image: &str,
    homes: SeatHomes<'_>,
    workspace: &Path,
    roots: &[PathBuf],
    credentials: &[PathBuf],
    extra_mounts: &[ExtraMount],
    memory: Option<&str>,
) -> Vec<String> {
    let runtime_args = [
        "-v".into(),
        format!("{}:{CONTAINER_DATA_HOME}", homes.data.display()),
        "-v".into(),
        format!("{}:{CONTAINER_CONFIG_HOME}", homes.config.display()),
        "-e".into(),
        format!("XDG_DATA_HOME={CONTAINER_DATA_HOME}"),
        "-e".into(),
        format!("XDG_CONFIG_HOME={CONTAINER_CONFIG_HOME}"),
        // Never self-update past the version the image pins and
        // guardrail-parity-native.md records as tested.
        "-e".into(),
        "OPENCODE_DISABLE_AUTOUPDATE=1".into(),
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
/// host's pools or another seat, even through an ancestor or a symlink. The
/// seat's own data and config directories are the only allowed binds from
/// the seat-state tree.
///
/// Only a pool directory that **exists** is shielded. `resolve_tokens_dir`
/// falls back to the per-repo path when no pool holds a token, and that
/// phantom — no directory, no credential — must not make every workspace
/// unmountable: an OpenCode seat's host need not run a Claude pool at all
/// (the Claude seat's host does, so its check keeps the strict form).
pub(crate) fn check_mount_sources<'a>(
    homes: SeatHomes<'_>,
    workspace: &Path,
    others: impl Iterator<Item = &'a Path>,
) -> Result<()> {
    use crate::workspace_registry::normalize_path;
    let seat_dir = homes
        .data
        .parent()
        .context("invalid OpenCode seat data directory")?;
    let seat_root = seat_dir
        .parent()
        .context("invalid OpenCode seat data directory")?;
    let root = normalize_path(seat_root);
    let overlaps = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
    // Every pool that could supply a credential is protected, not only the
    // shared ones: a populated legacy pool in a workspace outside Git resolves
    // there.
    let pools: Vec<PathBuf> = super::paths::shared_tokens_dir()
        .into_iter()
        .chain(std::iter::once(super::paths::resolve_tokens_dir(workspace)))
        .chain(crate::api_keys_pool::paths::shared_api_keys_dir())
        .filter(|path| path.exists())
        .map(|path| normalize_path(&path))
        .collect();
    // Both state directories are RW binds, so each must be the seat's own
    // directory, not an alias (symlink) of another seat or a credential pool.
    ensure!(
        homes.config.parent() == Some(seat_dir) && homes.config != homes.data,
        "OpenCode seat config directory is not beside its data directory"
    );
    for dir in [homes.data, homes.config] {
        let registered = root.join(dir.strip_prefix(seat_root)?);
        if normalize_path(dir) != registered || pools.iter().any(|pool| overlaps(pool, &registered))
        {
            bail!(
                "OpenCode seat state directory {} aliases another directory or overlaps a credential pool",
                dir.display()
            );
        }
    }
    for source in others {
        let source = normalize_path(source);
        if overlaps(&source, &root) || pools.iter().any(|dir| overlaps(&source, dir)) {
            bail!(
                "refusing OpenCode seat mount {} overlapping seat state or a credential pool",
                source.display()
            );
        }
    }
    Ok(())
}

/// Create and start a seat container with the real `docker` CLI: the
/// `ProcessContainerRunner` half of [`ContainerRunner::create_opencode_seat`].
///
/// # Errors
/// A mount root is refused, the workspace registry cannot narrow the mount, or
/// `docker run` fails.
pub fn docker_create_seat(
    container: &str,
    image: &str,
    homes: SeatHomes<'_>,
    workspace: &Path,
    daemon_root: &Path,
    extra_mounts: &[ExtraMount],
) -> Result<()> {
    let mounts = resolve_host_session_mounts(workspace, daemon_root, extra_mounts)?;
    check_mount_sources(
        homes,
        workspace,
        mounts
            .roots
            .iter()
            .chain(&mounts.credentials)
            .map(PathBuf::as_path)
            .chain(extra_mounts.iter().map(|mount| mount.host.as_path())),
    )?;
    let memory = session_memory_limit(workspace);
    let args = opencode_seat_run_args(
        container,
        image,
        homes,
        workspace,
        &mounts.roots,
        &mounts.credentials,
        extra_mounts,
        memory.as_deref(),
    );
    ProcessContainerRunner::run_create(image, &args)
}

/// The `opencode --version` a seat's image must report. The session plumbing
/// never installs the CLI: the operator's derived image carries it, and this
/// verifies it is the one `guardrail-parity-native.md` records as guarded
/// (1.x) before any container is created from the image. Anything else — a
/// missing binary, an unparseable answer, a major with no guarded-canary
/// receipt — refuses the seat.
///
/// # Errors
/// The image's CLI is missing or outside the guarded range.
pub fn verify_image_cli(probe: &dyn ContainerRunner, image: &str) -> Result<String> {
    let stdout = probe.probe_opencode_version(image).map_err(|error| {
        anyhow!(
            "session image {image} does not carry a runnable OpenCode CLI ({error:#}); the \
             stock session image ships none. Point accounts.session.image (or --image) at a \
             derived image that installs it at the version \
             .loom/docs/guardrail-parity-native.md records as tested, with auto-update off"
        )
    })?;
    crate::worker_spawn::opencode_version::admit_reported(&stdout, true)
        .map(|major| format!("{major}"))
        .map_err(|error| {
            anyhow!(
                "session image {image} does not carry a guarded OpenCode CLI: {}",
                error.message
            )
        })
}

/// What `accounts session status --provider opencode` reports. Secret-free.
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
    /// The seat's data home on the host (mounted at `data_mount`); holds
    /// `opencode/auth.json` once the operator has logged in.
    pub data_dir: PathBuf,
    pub data_mount: &'static str,
    /// The seat's config home on the host (mounted at `config_mount`).
    pub config_dir: PathBuf,
    pub config_mount: &'static str,
    /// Registered as a seat (adopted by a prior `start`).
    pub seat_registered: bool,
    pub workspace: Option<PathBuf>,
}

/// Lifecycle of OpenCode seat containers over the shared [`ContainerRunner`]
/// seam.
pub struct OpenCodeSeatLifecycle<R> {
    workspace: PathBuf,
    seat_root: PathBuf,
    runner: R,
    image: String,
    session_config: Option<SessionImageConfig>,
}

impl<R: ContainerRunner> OpenCodeSeatLifecycle<R> {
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
    /// the container is named for, and mounts only, this seat's state.
    ///
    /// Re-`start` of a running seat is idempotent; a seat running against a
    /// different workspace is refused (a bind mount cannot change without
    /// recreating the container). A container that does not exist yet is
    /// created only after the image's OpenCode CLI passed [`verify_image_cli`].
    ///
    /// # Errors
    /// The name is not a valid seat name, the image fails its bundle or CLI
    /// verification, the container is crash-looping, or Docker fails.
    pub fn start(&self, reference: &str, workspace: Option<&Path>) -> Result<SeatStatus> {
        let name = validate_seat_name(reference)?;
        let container = container_name(name);
        let requested = workspace.map_or_else(|| self.workspace.clone(), Path::to_path_buf);
        match self.runner.inspect(&container)? {
            // Checked before `running`: Docker reports `Running=true,
            // Restarting=true` while it backs off a crashed container, and a
            // runner is free to surface that pair as-is.
            Some(state) if state.restarting => bail!(
                "seat {name:?} ({container}) is restarting — Docker is backing off before \
                 restarting a crashed container. Recreate it: `loom-daemon accounts session \
                 stop {name} --provider opencode --force`, then start it again"
            ),
            Some(state) if state.running => check_workspace_match(name, &state, &requested)?,
            Some(state) => {
                check_workspace_match(name, &state, &requested)?;
                self.runner.start_existing(&container)?;
            }
            None => {
                session_image::verify_configured_image(
                    self.session_config.as_ref(),
                    &self.image,
                    &self.runner,
                )?;
                verify_image_cli(&self.runner, &self.image)?;
                let (data, config) = ensure_seat_dirs(&self.seat_root, name)?;
                self.runner.create_opencode_seat(
                    &container,
                    &self.image,
                    SeatHomes {
                        data: &data,
                        config: &config,
                    },
                    &requested,
                    &self.workspace,
                    session_image::configured_extra_mounts(self.session_config.as_ref()),
                )?;
            }
        }
        // Idempotent; also covers resuming a container whose state directory
        // was removed, so the marker below always has somewhere to land.
        ensure_seat_dirs(&self.seat_root, name)?;
        mark_session_managed(&seat_dir(&self.seat_root, name), &container)?;
        self.status(name)
    }

    /// Report the seat's container state.
    ///
    /// # Errors
    /// The name is not a valid seat name, or Docker cannot be asked.
    pub fn status(&self, reference: &str) -> Result<SeatStatus> {
        let name = validate_seat_name(reference)?;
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
            data_dir: data_dir(&self.seat_root, name),
            data_mount: CONTAINER_DATA_HOME,
            config_dir: config_dir(&self.seat_root, name),
            config_mount: CONTAINER_CONFIG_HOME,
            seat_registered: is_seat(&self.seat_root, name),
            workspace: state.and_then(|s| s.workspace),
        })
    }

    /// Every registered seat with its container state: the runtime and image
    /// each one runs (#14370). An OpenCode seat has no pool of unregistered
    /// accounts to list beside them — registration is the seat.
    ///
    /// # Errors
    /// The seat-state root cannot be read, or Docker cannot be asked.
    pub fn list(&self) -> Result<Vec<SeatStatus>> {
        let entries = match std::fs::read_dir(&self.seat_root) {
            Ok(entries) => entries,
            // A host that never started a seat has no root yet. A dangling
            // symlink still fails closed (its `symlink_metadata` succeeds).
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && matches!(
                        self.seat_root.symlink_metadata(),
                        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound
                    ) =>
            {
                return Ok(Vec::new());
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("cannot read seat state root {}", self.seat_root.display())
                })
            }
        };
        let mut names: Vec<String> = entries
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<_>>()
            .context("cannot read seat state root")?;
        names.sort();
        names
            .iter()
            .filter(|name| is_seat(&self.seat_root, name))
            .map(|name| self.status(name))
            .collect()
    }

    /// Tear the container down cleanly (`docker stop` then `rm`). Refuses an
    /// in-flight `docker exec` unless `force` — the restart-safety contract
    /// never SIGKILLs active work. The seat stays registered and its state
    /// directories are kept: a later `start` resumes the same login.
    ///
    /// # Errors
    /// The name is not a valid seat name, an exec is in flight and `force` is
    /// unset, or Docker fails.
    pub fn stop(&self, reference: &str, force: bool) -> Result<SeatStatus> {
        let name = validate_seat_name(reference)?;
        let container = container_name(name);
        if let Some(state) = self.runner.inspect(&container)? {
            if !force && state.running && self.runner.has_active_exec(&container)? {
                bail!(
                    "seat {name:?} has an in-flight `docker exec` (an active OpenCode step); \
                     refusing to stop it. Wait for it to finish, or pass --force"
                );
            }
            self.runner.stop_and_remove(&container, STOP_GRACE)?;
        }
        self.status(name)
    }
}

fn check_workspace_match(name: &str, state: &ContainerState, requested: &Path) -> Result<()> {
    if let Some(existing) = &state.workspace {
        if existing != requested {
            bail!(
                "seat {name:?} is already running with workspace {} mounted; stop it first \
                 (`loom-daemon accounts session stop {name} --provider opencode`) before starting \
                 it against a different workspace ({})",
                existing.display(),
                requested.display()
            );
        }
    }
    Ok(())
}

/// Create the seat's directory tree (owner-only) and return the mounted
/// `(data, config)` directories.
fn ensure_seat_dirs(root: &Path, name: &str) -> Result<(PathBuf, PathBuf)> {
    let (data, config) = (data_dir(root, name), config_dir(root, name));
    for dir in [&data, &config] {
        // `set_permissions` follows symlinks: never chmod or mount an alias.
        if std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.file_type().is_symlink()) {
            bail!("seat state directory {} is a symlink; refusing to use it", dir.display());
        }
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create seat state directory {}", dir.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in [seat_dir(root, name), data.clone(), config.clone()] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .with_context(|| format!("failed to restrict {}", dir.display()))?;
        }
    }
    Ok((data, config))
}

#[cfg(test)]
mod tests;
