//! Early renewal of the published writer token, so a seat job starts with a
//! long-lived one (#17932).
//!
//! A job starts with the token its launch read from the published directory,
//! and only a seat image with #17933 can be sent a newer one.
//! `github-app-token.sh` reuses a cached token down to its last 10 minutes, so
//! a job could start on a token about to expire and lose every later GitHub
//! call to `401`. The daemon mints every writer it publishes
//! through [`super::RealGithubAppMinter`], which asks here for a token with
//! at least [`publish_min_life`] left. The writer CLI (`forge token --access
//! write`, `forge may-write`) keeps the 10-minute window and normally hits the
//! cache this keeps fresh; when it must mint, it does so under the same lock.
//!
//! Mint rate, per owner and host (one token cache): a mint happens only once
//! the cached token has under 52 of its 60 minutes left, so the 5-minute tick
//! mints every second tick, 6 an hour, and no set of callers can exceed
//! 60 / 8 = 7.5 an hour while mints succeed. [`FileLock`] keeps concurrent
//! callers, in this process or another, from each minting. Only an explicit
//! forced mint, asked for because the cached token is unusable, skips it.

use super::{
    GithubAppMinter, GithubAppOutcome, RealGithubAppMinter, GITHUB_APP_MINT_ATTEMPTS,
    GITHUB_APP_REFRESH_INTERVAL,
};
use crate::fs_util::FileLock;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The least life a token handed to a new seat job should have left.
pub const JOB_START_MIN_LIFE: Duration = Duration::from_secs(45 * 60);

/// How late a refresh tick may publish (a slow mint, a loaded host) before a
/// job can start below [`JOB_START_MIN_LIFE`].
const TICK_SLACK: Duration = Duration::from_secs(120);

/// How often a waiter retries the renewal lock.
const LOCK_POLL: Duration = Duration::from_millis(100);

/// The least life a token may have when it is published: a job may start just
/// before the next tick replaces it, so the tick interval comes on top.
#[must_use]
pub const fn publish_min_life() -> Duration {
    JOB_START_MIN_LIFE
        .saturating_add(GITHUB_APP_REFRESH_INTERVAL)
        .saturating_add(TICK_SLACK)
}

/// Runs `github-app-token.sh <args> <owner/repo>`, up to that many attempts.
type Script<'a> = dyn Fn(&[&str], u32) -> GithubAppOutcome + 'a;

/// A token to publish: the script's ordinary one, replaced under the lock
/// when it has less than [`publish_min_life`] left. If that early renewal
/// fails, the ordinary token is used, exactly as before #17932. Judging the
/// life here, not in the script, also covers an installed script older than
/// this binary.
fn for_publishing(script: &Script, lock: Option<&Path>, wait: Duration) -> GithubAppOutcome {
    // Held until return, so no other caller mints in between.
    let Ok(_held) = acquire(lock, wait) else {
        return cached(script);
    };
    let current = script(&["get-token"], GITHUB_APP_MINT_ATTEMPTS);
    let GithubAppOutcome::Minted { expires_at, .. } = &current else {
        return current;
    };
    if !ends_within(expires_at, publish_min_life()) {
        return current;
    }
    // One attempt: `current` is the fallback.
    let renewed = script(&["get-token", "--force"], 1);
    if matches!(renewed, GithubAppOutcome::Minted { .. }) {
        return renewed;
    }
    if let GithubAppOutcome::Error(reason) = renewed {
        log::warn!(
            "credential_preflight: the early renewal of the writer token failed ({reason}); \
             publishing the current one (expires {expires_at}) — #17932"
        );
    }
    current
}

/// The writer token for a caller that does not publish it: the cached one
/// without waiting for anybody, else minted under the publishers' lock.
fn for_use(script: &Script, lock: Option<&Path>, wait: Duration) -> GithubAppOutcome {
    let found = cached(script);
    if !matches!(found, GithubAppOutcome::Error(_)) {
        return found;
    }
    match acquire(lock, wait) {
        Ok(_held) => script(&["get-token"], GITHUB_APP_MINT_ATTEMPTS),
        Err(Busy) => cached(script),
    }
}

/// The cached token, or an error; never a mint. A subcommand, because a
/// script that predates it refuses an unknown subcommand but would ignore an
/// unknown flag and mint.
fn cached(script: &Script) -> GithubAppOutcome {
    script(&["cached-token"], 1)
}

/// Whether `expires_at` is less than `life` away. An expiry that does not
/// parse is not: the script already refuses to reuse such a token.
fn ends_within(expires_at: &str, life: Duration) -> bool {
    chrono::DateTime::parse_from_rfc3339(expires_at).is_ok_and(|at| {
        let left = at.with_timezone(&chrono::Utc) - chrono::Utc::now();
        left.to_std().unwrap_or_default() < life
    })
}

/// [`for_use`] with `script` run from `cwd`, for the writer CLI
/// ([`crate::forge_identity::IdentityMinter::mint_writer`]).
pub(crate) fn mint_for_use(script: &Script, owner_repo: &str, cwd: &Path) -> GithubAppOutcome {
    let wait = super::resolve_github_app_mint_timeout(cwd);
    for_use(script, lock_path(owner_repo).as_deref(), wait)
}

/// The renewal lock was still held by another caller when the wait ended.
struct Busy;

/// Hold the renewal lock, waiting up to `wait` for another caller's renewal.
/// `Ok(None)` when it cannot be created at all: that must not stop a mint.
fn acquire(lock: Option<&Path>, wait: Duration) -> Result<Option<FileLock>, Busy> {
    let Some(path) = lock else {
        return Ok(None);
    };
    let deadline = Instant::now() + wait;
    loop {
        match FileLock::try_lock_exclusive(path) {
            Ok(Some(held)) => return Ok(Some(held)),
            Err(_) => return Ok(None),
            Ok(None) if Instant::now() >= deadline => return Err(Busy),
            Ok(None) => std::thread::sleep(LOCK_POLL),
        }
    }
}

/// One empty lock file per owner beside the script's token cache, which is
/// what the callers share. Unit tests stay out of the real home directory.
fn lock_path(owner_repo: &str) -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    let dir = if cfg!(test) {
        std::env::temp_dir().join("loom-test-github-app")
    } else if let Some(dir) = set("LOOM_GITHUB_APP_CACHE_DIR") {
        PathBuf::from(dir)
    } else {
        PathBuf::from(set("HOME")?).join(".cache/loom/github-app")
    };
    let owner: String = super::owner_of_nwo(owner_repo)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    (!owner.is_empty()).then(|| dir.join(format!("renew-{}.lock", owner.to_ascii_lowercase())))
}

impl GithubAppMinter for RealGithubAppMinter {
    fn mint(&self, owner_repo: &str) -> GithubAppOutcome {
        let wait = super::resolve_github_app_mint_timeout(&self.cwd);
        for_publishing(
            &|args, attempts| self.run_script(owner_repo, args, attempts),
            lock_path(owner_repo).as_deref(),
            wait,
        )
    }

    fn mint_forced(&self, owner_repo: &str) -> GithubAppOutcome {
        self.run_script(owner_repo, &["get-token", "--force"], GITHUB_APP_MINT_ATTEMPTS)
    }
}

#[cfg(test)]
#[path = "renewal_tests.rs"]
mod tests;
