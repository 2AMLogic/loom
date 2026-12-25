//! End-to-end (#17578): the agent `gh` front — `loom-daemon` started as
//! `gh` — asks a loopback captain for a content-creation permit before it
//! sends a write, in front of a stub `next_gh` (`LOOM_GH_BIN`) that logs
//! every call it receives.
//!
//! - held: exit 75 (`EX_TEMPFAIL`) and nothing reaches `gh`;
//! - granted: exactly one call reaches `gh`, and the permit is released;
//! - captain unreachable: the write proceeds (fail open).
//!
//! Each run clears the environment and points `HOME`, `TMPDIR` and
//! `LOOM_WORKSPACE_ROOT` at a private temp sandbox, whose `.loom/config.json`
//! names the loopback captain — no operator config can reach these runs.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const WRITE_PERMIT_PATH: &str = "/v1/write-permit";
const RELEASE_PATH: &str = "/v1/release";

/// Logs its argv, prints a comment URL, exits 0.
const GH_STUB: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$STUB_LOG"
echo 'https://github.com/o/r/issues/7#issuecomment-1'
exit 0
"#;

/// A loopback captain: answers `/v1/write-permit` with `permit`, anything
/// else with an empty acknowledgement, and records each request's path.
struct Captain {
    base: String,
    paths: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<()>,
}

impl Captain {
    fn start(permit: Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        assert!(base.starts_with("http://127.0.0.1:"), "loopback only: {base}");
        let paths = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = {
            let (paths, stop) = (Arc::clone(&paths), Arc::clone(&stop));
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(60);
                while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let Some(path) = read_path(&mut stream) else {
                                continue;
                            };
                            let body = if path == WRITE_PERMIT_PATH {
                                permit.to_string()
                            } else {
                                json!({"server_epoch": "e1", "known": true}).to_string()
                            };
                            paths.lock().unwrap().push(path);
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(response.as_bytes());
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => return,
                    }
                }
            })
        };
        Self {
            base,
            paths,
            stop,
            handle,
        }
    }

    /// Stop and return the path of every request, in order.
    fn finish(self) -> Vec<String> {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.join().unwrap();
        let paths = self.paths.lock().unwrap().clone();
        paths
    }
}

/// The request line's path, after reading the whole request (headers and a
/// `Content-Length` body) so the client sees its write complete.
fn read_path(stream: &mut std::net::TcpStream) -> Option<String> {
    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf);
        if let Some(end) = text.find("\r\n\r\n") {
            let length = text[..end]
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            if buf.len() >= end + 4 + length {
                return text.split_whitespace().nth(1).map(str::to_string);
            }
        }
    }
}

struct Sandbox {
    root: tempfile::TempDir,
}

impl Sandbox {
    fn new(captain_url: &str) -> Self {
        assert!(
            captain_url.starts_with("http://127.0.0.1:"),
            "these runs may only ask a loopback captain: {captain_url}"
        );
        let root = tempfile::tempdir().unwrap();
        for d in ["bin", "work/.loom", "tmp", "home"] {
            std::fs::create_dir_all(root.path().join(d)).unwrap();
        }
        std::fs::write(
            root.path().join("work/.loom/config.json"),
            json!({"fleetDispatch": {"enabled": true, "url": captain_url}}).to_string(),
        )
        .unwrap();
        let stub = root.path().join("next-gh");
        std::fs::write(&stub, GH_STUB).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(
            env!("CARGO_BIN_EXE_loom-daemon"),
            root.path().join("bin").join("gh"),
        )
        .unwrap();
        Self { root }
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    /// `gh issue comment 7 --body hi -R o/r` through the front.
    fn comment(&self) -> Output {
        let mut cmd = Command::new(self.p("bin/gh"));
        cmd.args(["issue", "comment", "7", "--body", "hi", "-R", "o/r"])
            .env_clear()
            .current_dir(self.p("work"))
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.p("home"))
            .env("TMPDIR", self.p("tmp"))
            .env("LOOM_WORKSPACE_ROOT", self.p("work"))
            .env("LOOM_CONFIG_DEFAULTS_FILE", "")
            .env("LOOM_GH_BIN", self.p("next-gh"))
            .env("LOOM_FORGE_TYPE", "github")
            .env("LOOM_WRITE_PERMIT_WAIT_SECS", "1")
            .env("STUB_LOG", self.p("calls.log"))
            .stdin(Stdio::null());
        cmd.output().unwrap()
    }

    /// Every call the stub `gh` received.
    fn gh_calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.p("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

fn count(paths: &[String], path: &str) -> usize {
    paths.iter().filter(|p| p.as_str() == path).count()
}

fn describe(out: &Output) -> String {
    format!(
        "status {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The captain says to wait: the front exits 75 and the write never
/// reaches `gh`.
#[test]
fn a_held_write_exits_75_and_never_reaches_gh() {
    let captain = Captain::start(json!({
        "server_epoch": "e1",
        "granted": false,
        "reason": "write_held",
        "retry_after_s": 3600
    }));
    let sandbox = Sandbox::new(&captain.base);
    let out = sandbox.comment();
    let paths = captain.finish();
    assert_eq!(out.status.code(), Some(75), "{}", describe(&out));
    assert!(
        sandbox.gh_calls().is_empty(),
        "a held write must not reach gh: {:?}",
        sandbox.gh_calls()
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("not sent"), "{}", describe(&out));
    assert_eq!(count(&paths, WRITE_PERMIT_PATH), 1, "{paths:?}");
    assert_eq!(count(&paths, RELEASE_PATH), 0, "{paths:?}");
}

/// A granted write goes exactly once and its permit is answered.
#[test]
fn a_granted_write_reaches_gh_once_and_is_released() {
    let captain = Captain::start(json!({
        "server_epoch": "e1",
        "granted": true,
        "permit_id": "w-1"
    }));
    let sandbox = Sandbox::new(&captain.base);
    let out = sandbox.comment();
    let paths = captain.finish();
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_eq!(
        sandbox.gh_calls(),
        vec!["issue comment 7 --body hi -R o/r".to_string()],
        "{}",
        describe(&out)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("issuecomment-1"),
        "{}",
        describe(&out)
    );
    assert_eq!(count(&paths, WRITE_PERMIT_PATH), 1, "{paths:?}");
    assert_eq!(count(&paths, RELEASE_PATH), 1, "{paths:?}");
}

/// No captain answers: the write is not held hostage — it goes, once.
#[test]
fn an_unreachable_captain_lets_the_write_proceed() {
    // A loopback port that was bound and released: nothing listens there.
    let url = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let sandbox = Sandbox::new(&url);
    let started = Instant::now();
    let out = sandbox.comment();
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_eq!(
        sandbox.gh_calls(),
        vec!["issue comment 7 --body hi -R o/r".to_string()],
        "{}",
        describe(&out)
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "fail open is bounded: {:?}",
        started.elapsed()
    );
}
