//! Container-side `gh` front shim and gateway environment preparation for
//! `session-exec worker` (#17271).
//!
//! Kept in a platform-independent module (called by the Linux-only
//! [`super::worker`]) so its logic is compiled and unit-tested on every host.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

use crate::forge_gateway::{self, GhVersion, MIN_GH_VERSION};

/// Prepare the in-container step command's `gh` environment:
///
/// 1. Prepend the `agent_gh` front shim (`gh -> loom-daemon`) to `PATH`
///    (respecting `LOOM_GH_SHIM=0`), so raw `gh` reads inside session
///    containers route through the ETag cache and `github-read` gateway
///    rather than hitting bare `/usr/bin/gh` on the writer credential.
/// 2. Ensure `GH_NO_UPDATE_NOTIFIER=1` is set on the child.
/// 3. When `LOOM_GH_GATEWAY_DIR` is present, verify that the container's
///    underlying `gh` meets [`MIN_GH_VERSION`] (`2.100.0`). An older image
///    whose `gh` ignores `api_host` would send the gateway key to
///    `api.github.com`; strip `LOOM_GH_GATEWAY_DIR` from the child in that
///    case rather than leak the key.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn apply(command: &mut Command) {
    let current_path = std::env::var_os("PATH");
    let gateway_dir = std::env::var_os(forge_gateway::DIR_ENV);
    let shim_path = crate::agent_gh::session_path(current_path.as_deref());
    let next_version = || {
        let next = crate::agent_gh::next_gh::resolve()?;
        let base = gateway_dir.as_deref().map(Path::new);
        forge_gateway::publish_probe_gh_version(&next, base)
    };
    if let Some(warning) = apply_with(command, shim_path, gateway_dir.as_deref(), next_version) {
        eprintln!("session-exec: {warning}");
    }
}

/// Pure core of [`apply`] with the shim path and container `gh` version probe
/// injected for deterministic unit tests.
pub(super) fn apply_with(
    command: &mut Command,
    shim_path: Option<OsString>,
    gateway_dir: Option<&OsStr>,
    probe_gh_version: impl FnOnce() -> Option<GhVersion>,
) -> Option<String> {
    command.env(forge_gateway::NO_UPDATE_NOTIFIER_ENV, "1");
    if let Some(path) = shim_path {
        command.env("PATH", path);
    }
    if gateway_dir.is_some_and(|dir| !dir.is_empty()) {
        match probe_gh_version() {
            Some(version) if version >= MIN_GH_VERSION => {}
            other => {
                command.env_remove(forge_gateway::DIR_ENV);
                let found = other.map_or_else(|| "unknown".to_string(), |v| v.to_string());
                return Some(format!(
                    "container gh is {found} (below {MIN_GH_VERSION}); stripping {} so older gh \
                     cannot send gateway keys to api.github.com (#17271)",
                    forge_gateway::DIR_ENV
                ));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_map(cmd: &Command) -> Vec<(String, Option<String>)> {
        cmd.get_envs()
            .map(|(k, v)| {
                (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))
            })
            .collect()
    }

    #[test]
    fn prepends_shim_path_and_keeps_gateway_when_container_gh_is_current() {
        let mut cmd = Command::new("codex");
        let warning = apply_with(
            &mut cmd,
            Some(OsString::from("/tmp/loom-gh-shim-abc:/usr/bin")),
            Some(OsStr::new("/run/loom/.loom/gh-config-gateway")),
            || Some(GhVersion(2, 102, 0)),
        );
        assert!(warning.is_none(), "{warning:?}");
        let envs = env_map(&cmd);
        assert!(envs.contains(&("GH_NO_UPDATE_NOTIFIER".into(), Some("1".into()))));
        assert!(envs.contains(&("PATH".into(), Some("/tmp/loom-gh-shim-abc:/usr/bin".into()))));
        assert!(
            !envs
                .iter()
                .any(|(k, v)| k == forge_gateway::DIR_ENV && v.is_none()),
            "gateway dir must stay set when gh >= MIN_GH_VERSION: {envs:?}"
        );
    }

    #[test]
    fn strips_gateway_dir_when_container_gh_is_too_old_or_missing() {
        for found in [Some(GhVersion(2, 99, 0)), None] {
            let mut cmd = Command::new("codex");
            let warning = apply_with(
                &mut cmd,
                Some(OsString::from("/tmp/loom-gh-shim-abc:/usr/bin")),
                Some(OsStr::new("/run/loom/.loom/gh-config-gateway")),
                || found,
            );
            let warning = warning.expect("warning expected for old/missing gh");
            assert!(warning.contains(forge_gateway::DIR_ENV), "{warning}");
            let envs = env_map(&cmd);
            assert!(
                envs.contains(&(forge_gateway::DIR_ENV.into(), None)),
                "gateway dir must be stripped: {envs:?}"
            );
        }
    }

    #[test]
    fn skips_gh_version_probe_when_gateway_dir_is_unset() {
        let mut cmd = Command::new("codex");
        let warning = apply_with(
            &mut cmd,
            Some(OsString::from("/tmp/loom-gh-shim-abc:/usr/bin")),
            None,
            || panic!("must not probe gh when gateway dir is absent"),
        );
        assert!(warning.is_none());
        let envs = env_map(&cmd);
        assert!(envs.contains(&("PATH".into(), Some("/tmp/loom-gh-shim-abc:/usr/bin".into()))));
    }
}
