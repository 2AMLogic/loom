//! Keep the npm registry out of a warm guarded OpenCode start (#16377).
//!
//! # What OpenCode does on every start
//!
//! `Config.get()` runs the CLI's own installer (`Npm.install`, the npm
//! `Arborist` linked into the bundle) over **every** config directory, the
//! per-launch `$XDG_CONFIG_HOME/opencode` included, and `Plugin.init()` waits
//! on it before `init`. The installer resolves against registry.npmjs.org
//! unless the directory already satisfies it: `node_modules/` present, and
//! every dependency `package.json` names also named in the lockfile's root
//! entry. The shared binding tree ([`super::shared`]) satisfies that after
//! its one install — but the per-launch config directory is fresh every
//! launch, so the CLI re-installed ~126 MB of `@opencode-ai/plugin` into it
//! on every start, through the registry, and a stalled registry held `init`
//! for as long as npm's fetch timeouts allowed (measured 2026-12-01 on
//! `opencode` 1.18.31: no `init` within 60 s with a hanging registry, plugin
//! never loaded; 2,956 bootstraps on one fleet host at median 4.8 s, p99
//! 70.5 s, max 2,754 s). The uncached `security-advisory` audit POST is the
//! request that hangs; manifest and tarball reads are served from cache.
//!
//! # The two levers
//!
//! * **Warm tree** ([`super::shared::installed`]): the per-launch config
//!   directory is seeded with the binding's `package.json` and lockfile, and
//!   its `node_modules` is a symlink to the binding tree's. The installer's
//!   own check then passes there too and it does nothing — no registry, no
//!   extraction (measured: `bootstrapping`→`init` 0.2 s with the registry
//!   reachable, refused, answering 502 and hanging alike; zero registry
//!   connections; the shared tree untouched). `npm_config_offline=true` is
//!   set as well, so a CLI whose check ever drifts from the one read here
//!   fails that install from cache instead of stalling the launch.
//! * **Cold tree** (first launch per (workspace, pin), or a damaged one):
//!   the CLI installs online as before, but with the audit POST off and
//!   every fetch bounded, so a stalled registry costs at most
//!   [`FETCH_TIMEOUT_MILLIS`] per attempt rather than npm's 5-minute default
//!   (measured: 3.3–3.8 s to `init` with a warm npm cache in every registry
//!   scenario).
//!
//! The installer honours `npm_config_*` on its environment: it builds its npm
//! config from `process.env`. The reaper removes the symlink, never its
//! target (`remove_dir_all` does not follow symlinks), so the shared tree
//! outlives every launch directory that points at it. Receipt and method:
//! `defaults/docs/guardrail-parity-native.md` § "OpenCode start path".

use super::{shared, state, state::State};
use anyhow::Result;
use std::{fs, path::Path, process::Command};

/// `npm_config_fetch_timeout`: npm's per-request socket timeout, 300000 by
/// default — the "over 300 s" stall. Long enough for a healthy cold install's
/// largest tarball on a slow link, short enough that a stalled registry is a
/// failed step rather than a stuck one.
pub const FETCH_TIMEOUT_MILLIS: &str = "20000";

/// `npm_config_fetch_retries`: one retry, so a transient blip during a cold
/// install still recovers, where npm's default of two doubles the stall.
pub const FETCH_RETRIES: &str = "1";

/// npm config applied to every guarded OpenCode launch, warm or cold.
///
/// All of it is honoured by the installer's own npm config load. `audit` is
/// the request that cannot be cached and therefore the one a stalled registry
/// hangs; `prefer-offline` serves whatever the cache has without
/// revalidating it and only goes to the registry for what is missing.
pub(super) const NPM_ENV: &[(&str, &str)] = &[
    ("npm_config_prefer_offline", "true"),
    ("npm_config_audit", "false"),
    ("npm_config_fund", "false"),
    ("npm_config_update_notifier", "false"),
    ("npm_config_fetch_timeout", FETCH_TIMEOUT_MILLIS),
    ("npm_config_fetch_retries", FETCH_RETRIES),
    ("npm_config_fetch_retry_mintimeout", "1000"),
    ("npm_config_fetch_retry_maxtimeout", "2000"),
];

/// `npm_config_offline`: set only on a warm tree, where nothing may be
/// fetched. On a cold tree it would turn a slow registry into a hard
/// `ENOTCACHED` and leave the plugin unloaded.
pub(super) const OFFLINE_ENV: &str = "npm_config_offline";

/// Drop every variable [`configure`] sets, from a child that is the worker's
/// own and not the launcher's installer (`loom_bash`).
///
/// The launch environment is inherited by everything OpenCode spawns. These
/// settings are for its in-process installer only: left in place, a warm
/// tree's `npm_config_offline=true` would make a worker's own `npm install`
/// fail with `ENOTCACHED`. Sourced from the constants so the two cannot drift.
pub fn scrub(command: &mut Command) {
    for (key, _) in NPM_ENV {
        command.env_remove(key);
    }
    command.env_remove(OFFLINE_ENV);
}

/// Point the guarded child's installer away from the registry when the
/// binding tree at `config_dir` is already installed at `pin`.
///
/// # Errors
///
/// Propagates a failure to seed the per-launch config directory. An
/// unsatisfiable tree is not an error: it is left to the CLI's bounded
/// online install.
pub(super) fn configure(
    command: &mut Command,
    state: &State,
    config_dir: &Path,
    manifest: &str,
    pin: &str,
) -> Result<()> {
    for (key, value) in NPM_ENV {
        command.env(key, *value);
    }
    if !shared::installed(config_dir, pin) {
        return Ok(());
    }
    command.env(OFFLINE_ENV, "true");
    if state.seat {
        // Inside a seat the container owns the config directory and keeps it
        // across steps, so it is warm after the first one by itself.
        return Ok(());
    }
    seed(&state.directory.join("config").join("opencode"), config_dir, manifest)
}

/// Give the per-launch `$XDG_CONFIG_HOME/opencode` what the installer checks
/// for, so its `Npm.install` there is the no-op it already is on the binding
/// tree: the binding's manifest and lockfile, and the binding's `node_modules`
/// through a symlink.
fn seed(global: &Path, config_dir: &Path, manifest: &str) -> Result<()> {
    match fs::symlink_metadata(global.join("node_modules")) {
        // Something is already installed or linked there: leave it alone.
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    state::private_directory(global)?;
    super::write_binding(&global.join("package.json"), manifest)?;
    if let Ok(lockfile) = fs::read_to_string(config_dir.join("package-lock.json")) {
        super::write_binding(&global.join("package-lock.json"), &lockfile)?;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(config_dir.join("node_modules"), global.join("node_modules"))?;
    Ok(())
}

#[cfg(test)]
#[path = "install_tests.rs"]
mod tests;
