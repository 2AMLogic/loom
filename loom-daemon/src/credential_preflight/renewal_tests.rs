//! #17932: a published writer token is renewed early, falls back to a valid
//! cached one, and is minted once by concurrent callers. The script is a fake
//! with a file for a cache; nothing here reads a key or reaches GitHub.
#![allow(clippy::unwrap_used)]

use super::*;

/// A stand-in for `github-app-token.sh`. `life` holds the cached token's
/// remaining seconds; a mint sets it to 3600 and is counted in `mints`, unless
/// `refuse` exists. `old` makes it a script from before #17932, which refuses
/// `cached-token` as an unknown subcommand and ignores unknown flags.
fn fake(dir: &Path, life: u64) -> RealGithubAppMinter {
    let script = dir.join("fake.sh");
    std::fs::write(dir.join("life"), life.to_string()).unwrap();
    std::fs::write(
        &script,
        r#"#!/usr/bin/env bash
cd "$(dirname "$0")" || exit 1
[[ -e old && "$1" != get-token ]] && exit 64
error() { printf '{"status":"error","message":"%s"}\n' "$1"; exit 0; }
life=$(cat life)
if [[ "$2" == --force ]] || (( life < 600 )); then
  [[ "$1" == cached-token ]] && error "nothing cached"
  [[ -e refuse ]] && error "mint refused"
  sleep 0.2
  echo mint >> mints
  life=3600
  echo "$life" > life
fi
at=$(( $(date +%s) + life ))
at=$(date -u -d "@$at" +%FT%TZ 2>/dev/null || date -u -r "$at" +%FT%TZ)
printf '{"status":"ok","token":"t%s","installation_id":"1","app_id":"2","expires_at":"%s"}\n' "$life" "$at"
"#,
    )
    .unwrap();
    RealGithubAppMinter {
        script_path: script,
        cwd: dir.to_path_buf(),
    }
}

/// Every behaviour below must hold with this script and with an older one.
fn scripts() -> [tempfile::TempDir; 2] {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    std::fs::write(dirs[1].path().join("old"), "").unwrap();
    dirs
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

/// One call as a publisher or, with `publishing` false, as the writer CLI.
fn call(minter: &RealGithubAppMinter, publishing: bool, wait: Duration) -> GithubAppOutcome {
    let script = |args: &[&str], attempts| minter.run_script("acme/widget", args, attempts);
    let lock = minter.cwd.join("lock");
    if publishing {
        for_publishing(&script, Some(&lock), wait)
    } else {
        for_use(&script, Some(&lock), wait)
    }
}

fn run(minter: &RealGithubAppMinter) -> GithubAppOutcome {
    call(minter, true, Duration::from_secs(60))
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
        (publish_min_life().as_secs() + 60, 0),
        (publish_min_life().as_secs() - 1, 1),
    ] {
        for dir in scripts() {
            run(&fake(dir.path(), life));
            assert_eq!(mints(dir.path()), expected, "life {life}");
        }
    }
}

#[test]
fn a_refused_mint_uses_the_valid_cached_token_and_only_that() {
    for dir in scripts() {
        std::fs::write(dir.path().join("refuse"), "").unwrap();
        assert_eq!(token(&run(&fake(dir.path(), 1200))), "t1200");
        // Expired: no token to fall back to, so the refusal is reported.
        assert_eq!(run(&fake(dir.path(), 0)), GithubAppOutcome::Error("mint refused".into()));
    }
}

/// A cold or expired cache is minted into once, not minted and then renewed.
#[test]
fn an_expired_token_is_replaced_by_one_mint() {
    for dir in scripts() {
        assert_eq!(token(&run(&fake(dir.path(), 0))), "t3600");
        assert_eq!(mints(dir.path()), 1);
    }
}

#[test]
fn the_writer_cli_keeps_the_scripts_own_window() {
    for dir in scripts() {
        let use_it = |life| call(&fake(dir.path(), life), false, Duration::from_secs(60));
        assert_eq!(token(&use_it(1200)), "t1200");
        assert_eq!(mints(dir.path()), 0);
        assert_eq!(token(&use_it(0)), "t3600");
        assert_eq!(mints(dir.path()), 1);
    }
}

/// #17935 review: publishers and the writer CLI share one cache, so any mix
/// of them on a cold cache mints once.
#[test]
fn a_mix_of_publishers_and_writer_cli_calls_mints_once() {
    for callers in [
        [true, true, true, true],
        [true, false, true, false],
        [false; 4],
    ] {
        for dir in scripts() {
            let minter = fake(dir.path(), 0);
            std::thread::scope(|scope| {
                for publishing in callers {
                    let minter = &minter;
                    scope.spawn(move || {
                        let got = call(minter, publishing, Duration::from_secs(60));
                        assert_eq!(token(&got), "t3600");
                    });
                }
            });
            assert_eq!(mints(dir.path()), 1, "{callers:?}");
        }
    }
}

/// The same through the two production entry points, which must therefore
/// choose the same lock for one owner, however it is spelled.
#[test]
fn the_daemon_minter_and_the_cli_minter_share_one_lock() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = fake(dir.path(), 0);
    let owner = format!("Mixed-17935-{}", std::process::id());
    let cli = crate::forge_identity::IdentityMinter {
        script_path: daemon.script_path.clone(),
        cwd: daemon.cwd.clone(),
        identity: crate::forge_identity::Identity {
            app_id: "2".into(),
            private_key_path: dir.path().join("no-key"),
            slug: None,
            owners: None,
        },
    };
    std::thread::scope(|scope| {
        scope.spawn(|| daemon.mint(&format!("{owner}/a")));
        scope.spawn(|| cli.mint_writer(&format!("{}/b", owner.to_lowercase())));
        scope.spawn(|| cli.mint_writer(&format!("{owner}/c")));
    });
    assert_eq!(mints(dir.path()), 1);
}

#[test]
fn a_caller_that_times_out_on_the_lock_never_mints() {
    for publishing in [true, false] {
        for dir in scripts() {
            let path = dir.path().join("lock");
            let _held = FileLock::try_lock_exclusive(&path).unwrap().unwrap();
            let timed_out = |life| call(&fake(dir.path(), life), publishing, Duration::ZERO);
            let old = dir.path().join("old").exists();
            assert!(matches!(timed_out(0), GithubAppOutcome::Error(_)));
            // Reading the cache without minting is what an old script cannot do.
            let valid = timed_out(1200);
            if old {
                assert!(matches!(valid, GithubAppOutcome::Error(_)));
            } else {
                assert_eq!(token(&valid), "t1200");
            }
            assert_eq!(mints(dir.path()), 0);
        }
    }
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
