//! End-to-end inside a seat (#17933): a process that started before its job's
//! token was renewed keeps the old one in its environment, yet its later `gh`
//! call and git credential request use the new one. The real binary runs as
//! the `gh` front, as git's credential helper and as the `renew-token` verb;
//! a stub stands in for the real `gh`, and nothing reaches GitHub.

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use sha2::{Digest, Sha256};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const FIRST: &str = "ghs_firstTESTONLY17933";
const SECOND: &str = "ghs_secondTESTONLY17933";
const DAEMON: &str = env!("CARGO_BIN_EXE_loom-daemon");

/// Accepts only the token named in `valid`, as GitHub does after an expiry.
const GH: &str = r#"#!/bin/sh
if [ "$GH_TOKEN" = "$(cat "$ROOT/valid")" ]; then echo "posted $*"; else echo 'HTTP 401: Bad credentials' >&2; exit 1; fi
"#;

/// The job: one post on its first token, then a wait, then the final steps.
const JOB: &str = r#"
gh api -X POST repos/o/r/issues/1/comments -f body=start
: > "$ROOT/started"
while [ ! -e "$ROOT/go" ]; do sleep 0.05; done
gh api -X POST repos/o/r/issues/1/comments -f body=end
printf 'protocol=https\nhost=github.com\n\n' | "$DAEMON" private-workspace credential get
"#;

fn wait_for(path: &Path) {
    let started = Instant::now();
    while !path.exists() {
        assert!(started.elapsed() < Duration::from_secs(60), "{} never appeared", path.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Run the job across its first token's expiry; `renew` says whether the host
/// got a new one to it. Returns its stdout and stderr.
fn run_job(renew: bool) -> (String, String) {
    let root = tempfile::tempdir().unwrap();
    let p = |name: &str| root.path().join(name);
    for dir in ["bin", "home", "tmp"] {
        std::fs::create_dir(p(dir)).unwrap();
    }
    std::os::unix::fs::symlink(DAEMON, p("bin/gh")).unwrap();
    std::fs::write(p("real-gh"), GH).unwrap();
    std::fs::set_permissions(p("real-gh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(p("valid"), FIRST).unwrap();
    let tokens = p("loom-job-token-1");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&tokens)
        .unwrap();

    let base = |program: &str| {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", p("bin").display()))
            .env("HOME", p("home"))
            .env("TMPDIR", p("tmp"))
            .env("LOOM_LISTING_CACHE_DIR", p("tmp"))
            .current_dir(root.path());
        command
    };
    let job = base("sh")
        .args(["-c", JOB])
        .env("ROOT", root.path())
        .env("DAEMON", DAEMON)
        .env("LOOM_GH_BIN", p("real-gh"))
        .env("GH_TOKEN", FIRST)
        .env("LOOM_JOB_TOKEN_DIR", &tokens)
        .env("LOOM_JOB_TOKEN_SHA256", hex::encode(Sha256::digest(FIRST)))
        .env("LOOM_PRIVATE_REPOSITORY", "https://github.com/o/r")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for(&p("started"));
    // The first token expires; only the second is accepted from here.
    std::fs::write(p("valid"), SECOND).unwrap();
    if renew {
        let sent = base(DAEMON)
            .args(["private-workspace", "renew-token", "--dir"])
            .arg(&tokens)
            .env("LOOM_RENEWED_GH_TOKEN", SECOND)
            .output()
            .unwrap();
        assert!(sent.status.success(), "{}", String::from_utf8_lossy(&sent.stderr));
        assert!(sent.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&sent.stderr).contains(SECOND));
    }
    std::fs::write(p("go"), "").unwrap();
    let output = job.wait_with_output().unwrap();
    (
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

#[test]
fn the_final_post_and_push_use_the_token_renewed_after_the_job_started() {
    let (stdout, stderr) = run_job(true);
    assert!(stdout.contains("body=start"), "{stdout}{stderr}");
    assert!(stdout.contains("body=end"), "{stdout}{stderr}");
    assert!(stdout.contains(&format!("password={SECOND}")), "git still has the old token");
    assert!(!stderr.contains("401") && !stderr.contains(SECOND), "{stderr}");
}

/// The control: without a renewal the same job loses its access.
#[test]
fn without_a_renewal_the_final_post_is_refused() {
    let (stdout, stderr) = run_job(false);
    assert!(stdout.contains("body=start") && !stdout.contains("body=end"), "{stdout}");
    assert!(stderr.contains("HTTP 401"), "{stderr}");
}
