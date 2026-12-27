//! #17932: a published writer token is renewed early, falls back to a valid
//! cached one, and is minted once by concurrent callers. The script is a fake
//! with a file for a cache; nothing here reads a key or reaches GitHub.
#![allow(clippy::unwrap_used)]

use super::*;

/// A stand-in for `github-app-token.sh get-token`. `life` holds the cached
/// token's remaining seconds; a mint sets it to 3600 and is counted in
/// `mints`, unless `refuse` exists. `fail-once` fails one call that would mint.
fn fake(dir: &Path, life: u64) -> RealGithubAppMinter {
    let script = dir.join("fake.sh");
    std::fs::write(dir.join("life"), life.to_string()).unwrap();
    std::fs::write(
        &script,
        r#"#!/usr/bin/env bash
cd "$(dirname "$0")" || exit 1
need=600
[[ "$2" == --min-life ]] && need="$3"
life=$(cat life)
if (( life < need )); then
  if [[ "$2" == --no-mint ]]; then
    echo '{"status":"error","message":"minting is off"}'
    exit 0
  fi
  if rm fail-once 2>/dev/null; then
    sleep 0.2
    echo '{"status":"error","message":"transient"}'
    exit 0
  fi
  if [[ -e refuse ]]; then
    echo '{"status":"error","message":"mint refused"}'
    exit 0
  fi
  sleep 0.2
  echo mint >> mints
  life=3600
  echo "$life" > life
fi
printf '{"status":"ok","token":"t%s","installation_id":"1","app_id":"2","expires_at":"x"}\n' "$life"
"#,
    )
    .unwrap();
    RealGithubAppMinter {
        script_path: script,
        cwd: dir.to_path_buf(),
    }
}

fn mints(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join("mints")).map_or(0, |s| s.lines().count())
}

fn token(outcome: &GithubAppOutcome) -> &str {
    match outcome {
        GithubAppOutcome::Minted { token, .. } => token,
        other => panic!("expected a token, got {other:?}"),
    }
}

fn run(minter: &RealGithubAppMinter) -> GithubAppOutcome {
    let wait = Duration::from_secs(60);
    mint_locked(minter, "acme/widget", Some(&minter.cwd.join("lock")), wait)
}

#[test]
fn the_threshold_leaves_a_job_its_minimum_after_a_full_tick() {
    let left = publish_min_life() - GITHUB_APP_REFRESH_INTERVAL;
    assert!(left >= JOB_START_MIN_LIFE);
    // A new token (1 h) survives at least one tick, so ticks do not all mint.
    assert!(Duration::from_secs(3600) - GITHUB_APP_REFRESH_INTERVAL > publish_min_life());
}

#[test]
fn a_token_is_renewed_just_below_the_threshold_and_kept_just_above() {
    for (life, expected) in [
        (publish_min_life().as_secs() + 1, 0),
        (publish_min_life().as_secs() - 1, 1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        run(&fake(dir.path(), life));
        assert_eq!(mints(dir.path()), expected, "life {life}");
    }
}

#[test]
fn a_refused_mint_uses_the_valid_cached_token_and_only_that() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("refuse"), "").unwrap();
    assert_eq!(token(&run(&fake(dir.path(), 1200))), "t1200");
    // Expired: no token to fall back to, so the refusal is reported.
    assert_eq!(run(&fake(dir.path(), 0)), GithubAppOutcome::Error("mint refused".into()));
}

#[test]
fn an_expired_token_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(token(&run(&fake(dir.path(), 0))), "t3600");
    assert_eq!(mints(dir.path()), 1);
}

#[test]
fn concurrent_callers_mint_once() {
    let dir = tempfile::tempdir().unwrap();
    let minter = fake(dir.path(), 1200);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| assert_eq!(token(&run(&minter)), "t3600"));
        }
    });
    assert_eq!(mints(dir.path()), 1);
}

/// The retry after a failed renewal mints under the same lock, so a second
/// caller finds that token instead of minting its own.
#[test]
fn a_failed_first_attempt_still_mints_once() {
    let dir = tempfile::tempdir().unwrap();
    let minter = fake(dir.path(), 0);
    std::fs::write(dir.path().join("fail-once"), "").unwrap();
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| assert_eq!(token(&run(&minter)), "t3600"));
        }
    });
    assert_eq!(mints(dir.path()), 1);
}

#[test]
fn a_caller_that_times_out_on_the_lock_never_mints() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    let _held = FileLock::try_lock_exclusive(&path).unwrap().unwrap();
    let timed_out = |life| {
        let minter = fake(dir.path(), life);
        mint_locked(&minter, "acme/widget", Some(&path), Duration::ZERO)
    };
    assert_eq!(token(&timed_out(1200)), "t1200");
    assert_eq!(timed_out(0), GithubAppOutcome::Error("minting is off".into()));
    assert_eq!(mints(dir.path()), 0);
}

#[test]
fn a_held_or_unusable_lock_never_blocks_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    let _held = FileLock::try_lock_exclusive(&path).unwrap().unwrap();
    assert!(acquire(Some(&path), Duration::ZERO).is_err());
    // A path under a regular file cannot be created.
    assert!(matches!(acquire(Some(&path.join("x")), Duration::ZERO), Ok(None)));
}
