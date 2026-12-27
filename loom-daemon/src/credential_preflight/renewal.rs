//! Early renewal of the published writer token, so a seat job starts with a
//! long-lived one (#17932).
//!
//! A job carries the token its launch read from the published directory until
//! it ends. `github-app-token.sh` reuses a cached token down to its last 10
//! minutes, so a job could start on a token about to expire and lose every
//! later GitHub call to `401`. Everything that publishes a writer mints
//! through [`super::RealGithubAppMinter`], which asks here for a token with
//! at least [`publish_min_life`] left. Other callers of the script (readers,
//! CLI reads) keep its 10-minute window and hit the cache this keeps fresh.
//!
//! Mint rate, per owner and host (one token cache): a mint happens only once
//! the cached token has under 52 of its 60 minutes left, so the 5-minute tick
//! mints every second tick, 6 an hour, and no set of callers can exceed
//! 60 / 8 = 7.5 an hour while mints succeed. [`FileLock`] keeps concurrent
//! callers, in this process or another, from each minting.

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

/// A token for `owner_repo` with [`publish_min_life`] left, renewed if the
/// cached one has less. When it cannot be renewed (or another caller holds the
/// renewal past the mint timeout) the answer is the script's ordinary one: a
/// cached token with over 10 minutes left is still used, exactly as before
/// #17932.
pub(super) fn mint(minter: &RealGithubAppMinter, owner_repo: &str) -> GithubAppOutcome {
    let lock = lock_path(owner_repo);
    mint_locked(minter, owner_repo, lock.as_deref())
}

fn mint_locked(
    minter: &RealGithubAppMinter,
    owner_repo: &str,
    lock: Option<&Path>,
) -> GithubAppOutcome {
    let ordinary = || minter.run_script(owner_repo, &[], GITHUB_APP_MINT_ATTEMPTS);
    let wait = super::resolve_github_app_mint_timeout(&minter.cwd);
    let Ok(held) = acquire(lock, wait) else {
        return ordinary();
    };
    let min_life = publish_min_life().as_secs().to_string();
    // One attempt: `ordinary` below is the retry.
    let renewed = minter.run_script(owner_repo, &["--min-life", &min_life], 1);
    drop(held);
    let GithubAppOutcome::Error(reason) = renewed else {
        return renewed;
    };
    let outcome = ordinary();
    if let GithubAppOutcome::Minted { expires_at, .. } = &outcome {
        log::warn!(
            "credential_preflight: could not renew the writer token for {owner_repo} early \
             ({reason}); the valid cached one (expires {expires_at}) stays in use — #17932"
        );
    }
    outcome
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
        mint(self, owner_repo)
    }

    fn mint_forced(&self, owner_repo: &str) -> GithubAppOutcome {
        self.run_script(owner_repo, &["--force"], GITHUB_APP_MINT_ATTEMPTS)
    }
}

#[cfg(test)]
#[path = "renewal_tests.rs"]
mod tests;
