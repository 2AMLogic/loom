//! Transparent `gh` passthrough for the agent `gh` front (#10331).
//!
//! [`super::GhInvocation`] is the choke point for the daemon's *own* `gh`
//! calls: it chooses a credential (`GH_CONFIG_DIR` per root/owner), sets
//! `GH_REPO` from `LOOM_REPO`, and exports a trace context. The agent front
//! ([`crate::agent_gh`]) is a different thing: it stands in for the agent's
//! own `gh`, so a call it does not serve from the ETag cache must reach the
//! next `gh` **exactly** as the agent issued it — same argv, stdin, stdout,
//! stderr, exit status and credential. Applying the facade's env plan there
//! would silently change which identity an agent's mutation runs under.
//!
//! So this is the one sanctioned exec of that shape, kept inside the exempt
//! `gh_invocation/` directory so the choke-point scan in
//! `tests/gh_spawn_choke_point.rs` needs no allowlist entry. The only
//! environment it adds is the caller's (the front's recursion sentinel, and
//! for a classified read the gateway profile, 2am#4367 P4).

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;
use std::process::Command;

/// Replace this process with `program args…` (unix `exec`), so the call keeps
/// its TTY, signals, streams and exit status byte-for-byte. Only returns on
/// failure.
#[cfg(unix)]
pub fn exec<A: AsRef<OsStr>>(program: &Path, args: &[A], env: &[(&str, OsString)]) -> io::Error {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new(program);
    cmd.args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.exec()
}

/// Non-unix: spawn with inherited stdio, wait, and exit with the child's code.
#[cfg(not(unix))]
pub fn exec<A: AsRef<OsStr>>(program: &Path, args: &[A], env: &[(&str, OsString)]) -> io::Error {
    let mut cmd = Command::new(program);
    cmd.args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    match cmd.status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(e) => e,
    }
}

/// Run `program args…` to completion with stdin inherited and stdout/stderr
/// captured, `env` set and `remove` removed — the agent front's gateway
/// attempt (2am#4367 P4), which must be able to fall back to the direct
/// call when the relay is down, so it cannot `exec`.
///
/// # Errors
///
/// When the child cannot be spawned or waited for.
pub fn run_captured<A: AsRef<OsStr>>(
    program: &Path,
    args: &[A],
    env: &[(&str, OsString)],
    remove: &[&str],
) -> io::Result<std::process::Output> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for k in remove {
        cmd.env_remove(k);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output()
}

/// Run `program args…` as a child with stdin, stdout and stderr inherited and
/// wait for it (#13170): the streams are the caller's own, byte for byte, so
/// the only difference from [`exec`] is that this process survives to see the
/// exit status. Only `env` is added.
///
/// # Errors
///
/// When the child cannot be spawned or waited for.
pub fn run_inherited<A: AsRef<OsStr>>(
    program: &Path,
    args: &[A],
    env: &[(&str, OsString)],
) -> io::Result<std::process::ExitStatus> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.status()
}

/// Stream stdin unchanged to the child while inspecting the same bytes. The
/// observer never owns the child's exit code. A child that exits before
/// consuming stdin must not leave its parent waiting on the caller's pipe.
pub fn run_observing_stdin(
    program: &Path,
    args: &[OsString],
    env: &[(&str, OsString)],
    observe: fn(&mut dyn io::Read) -> bool,
) -> io::Result<(std::process::ExitStatus, bool)> {
    use io::{Read, Write};
    use std::process::{ChildStdin, Stdio};

    struct Forward<R>(R, ChildStdin);
    impl<R: Read> Read for Forward<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let size = self.0.read(buf)?;
            self.1.write_all(&buf[..size])?;
            Ok(size)
        }
    }

    let mut cmd = Command::new(program);
    for (key, value) in env {
        cmd.env(key, value);
    }
    let mut child = cmd.args(args).stdin(Stdio::piped()).spawn()?;
    let stdin = child.stdin.take().expect("piped child stdin");
    let (sender, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut input = io::BufReader::new(Forward(io::stdin().lock(), stdin));
        let observed = observe(&mut input);
        // A malformed request can stop the observer early. gh still owns it.
        let _ = io::copy(&mut input, &mut io::sink());
        // Send before EOF: gh can have completed its input only after this.
        let _ = sender.send(observed);
    });
    Ok((child.wait()?, result.try_recv().unwrap_or(false)))
}

/// Run `program args…` as a child with stdin and stdout inherited and its
/// stderr **tee'd** — relayed to this process's stderr as it arrives, so the
/// caller sees gh's words live and byte for byte — while the last
/// [`STDERR_TAIL_BYTES`] of it are kept, for a caller that must read what the
/// forge said once the child is gone (#17578: the `gh` front answers a write
/// permit with the content-creation block, which is only in stderr). Only
/// `env` is added.
///
/// # Errors
///
/// When the child cannot be spawned or waited for.
pub fn run_tee_stderr(
    program: &Path,
    args: &[OsString],
    env: &[(&str, OsString)],
) -> io::Result<(std::process::ExitStatus, String)> {
    use io::{Read, Write};

    let mut cmd = Command::new(program);
    cmd.args(args).stderr(std::process::Stdio::piped());
    for (key, value) in env {
        cmd.env(key, value);
    }
    let mut child = cmd.spawn()?;
    let tail = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            let mut buf = [0u8; 8192];
            let mut ours = io::stderr();
            loop {
                let n = match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let _ = ours.write_all(&buf[..n]);
                kept.extend_from_slice(&buf[..n]);
                if kept.len() > STDERR_TAIL_BYTES * 2 {
                    let cut = kept.len() - STDERR_TAIL_BYTES;
                    kept.drain(..cut);
                }
            }
            kept
        })
    });
    let status = child.wait()?;
    let tail = match tail {
        Some(handle) => handle.join().unwrap_or_default(),
        None => Vec::new(),
    };
    let start = tail.len().saturating_sub(STDERR_TAIL_BYTES);
    Ok((status, String::from_utf8_lossy(&tail[start..]).into_owned()))
}

/// How much of a tee'd stderr is kept for the caller.
pub const STDERR_TAIL_BYTES: usize = 8192;
