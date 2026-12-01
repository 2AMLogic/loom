//! Helpers shared by every per-seat session container kind: the Claude seat
//! ([`super::claude_seat`], #14371) and the OpenCode seat
//! ([`super::opencode_seat`], #14370). A kind keeps its own public surface —
//! container-name prefix, mounted paths, `docker run` argv, lifecycle type —
//! and delegates what every kind does the same way here, so a third kind
//! (#16152) adds its own binding and never a third copy (issue #16155).
//! What differs between kinds is data, never a second implementation.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use super::session_lifecycle::is_session_managed;

/// Container label naming the runtime a session container serves. One label
/// vocabulary for every seat kind, so a reader never needs to know which
/// runtime it is inspecting.
pub const RUNTIME_LABEL: &str = "loom.session-runtime";

/// Container label and `containment=` telemetry value of a seat, distinct
/// from the per-sweep ephemeral shapes the `spawn-*` scripts write.
pub const CONTAINMENT_LABEL: &str = "loom.containment";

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
