//! Capture a print-mode reply at the local Claude launch boundary. The retry
//! wrapper or session worker, when present, still owns descendant cleanup.

use super::{signals, POLL, SIGNAL};
use anyhow::{ensure, Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::{net::UnixStream, process::ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::Ordering;

const MAX_REPLY_LINE_BYTES: usize = 8 * 1024;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    id: String,
    /// When retrying, forward both streams to stdout and append to this file.
    #[arg(long)]
    monitor: Option<PathBuf>,
    #[arg(last = true, required = true)]
    claude_args: Vec<std::ffi::OsString>,
}

pub(super) fn run(args: Args) -> Result<i32> {
    ensure!(
        !args.id.is_empty()
            && args
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "invalid Claude capture ID"
    );
    let mut command = Command::new("claude");
    command.args(args.claude_args);
    let (reader, writer) = UnixStream::pair()?;
    command.stdout(OwnedFd::from(writer.try_clone()?));
    let mut streams = vec![(reader, writer)];
    let monitor = match args.monitor {
        Some(path) => {
            let (reader, writer) = UnixStream::pair()?;
            command.stderr(OwnedFd::from(writer.try_clone()?));
            streams.push((reader, writer));
            OpenOptions::new()
                .append(true)
                .open(path)
                .inspect_err(|error| {
                    eprintln!("session-exec: cannot open Claude retry monitor: {error}")
                })
                .ok()
        }
        None => None,
    };
    signals();
    eprintln!("# LOOM_CLI_START runtime=claude stdout_capture={} capture_lines=1", args.id);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            eprintln!("session-exec: cannot launch Claude: {error}");
            return Ok(if error.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            });
        }
    };
    // Keep only the writer duplicates used to close the streams on CLI exit.
    drop(command);
    let result = relay(&mut child, &mut streams, monitor, &args.id);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn relay(
    child: &mut Child,
    streams: &mut [(UnixStream, UnixStream)],
    mut monitor: Option<File>,
    id: &str,
) -> Result<i32> {
    let mut poll_fds: Vec<_> = streams
        .iter()
        .map(|(reader, _)| libc::pollfd {
            fd: reader.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let mut stdout = io::stdout().lock();
    let mut terminal = TerminalLine::default();
    let mut bytes = [0; 16 * 1024];
    let mut status = None;
    let mut cancellation = 0;
    let status = loop {
        let signal = SIGNAL.swap(0, Ordering::Relaxed);
        if signal != 0 {
            cancellation = signal;
            if status.is_none() {
                // The direct child's PID is still ours until try_wait reaps it.
                // The launcher leaves process-group cleanup to its caller.
                unsafe { libc::kill(child.id() as i32, signal) };
            }
        }
        if status.is_none() {
            status = child.try_wait()?;
            if status.is_some() {
                // Drain queued bytes even if a descendant inherited a writer.
                for (_, writer) in &*streams {
                    writer.shutdown(Shutdown::Write)?;
                }
            }
        }
        if let Some(status) = status {
            if poll_fds.iter().all(|fd| fd.fd == -1) {
                break status;
            }
        }
        // The read ends stay open for the lifetime of these poll descriptors.
        let ready = unsafe {
            libc::poll(
                poll_fds.as_mut_ptr(),
                poll_fds.len() as libc::nfds_t,
                POLL.as_millis() as i32,
            )
        };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("poll Claude output");
        }
        for (index, (fd, (reader, _))) in poll_fds.iter_mut().zip(&mut *streams).enumerate() {
            if fd.revents == 0 {
                continue;
            }
            let count = match reader.read(&mut bytes) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if count == 0 {
                fd.fd = -1;
                continue;
            }
            let chunk = &bytes[..count];
            stdout.write_all(chunk)?;
            stdout.flush()?;
            if let Some(file) = &mut monitor {
                if let Err(error) = file.write_all(chunk) {
                    eprintln!("session-exec: cannot write Claude retry monitor: {error}");
                    monitor = None;
                }
            }
            if index == 0 {
                terminal.push(chunk);
            }
        }
    };
    if cancellation != 0 {
        return Ok(128 + cancellation);
    }
    if status.success() {
        terminal.finish_line();
        let mut record = format!("\n# LOOM_CLAUDE_STDOUT_BEGIN {id}\n").into_bytes();
        record.extend_from_slice(&terminal.last);
        record.extend_from_slice(format!("\n# LOOM_CLAUDE_STDOUT_END {id}\n").as_bytes());
        io::stderr().write_all(&record)?;
    }
    Ok(status.code().unwrap_or(128 + status.signal().unwrap_or(1)))
}

/// Store only the last nonblank line. A large nonblank terminal line clears
/// earlier evidence, and the original stdout always goes through unchanged.
#[derive(Default)]
struct TerminalLine {
    partial: Vec<u8>,
    last: Vec<u8>,
    truncated: bool,
}

impl TerminalLine {
    fn push(&mut self, chunk: &[u8]) {
        for part in chunk.split_inclusive(|&b| b == b'\n') {
            let contents = part.strip_suffix(b"\n").unwrap_or(part);
            let room = (MAX_REPLY_LINE_BYTES - self.partial.len()).min(contents.len());
            self.partial.extend_from_slice(&contents[..room]);
            self.truncated |= contents[room..].iter().any(|b| !b.is_ascii_whitespace());
            if contents.len() < part.len() {
                self.finish_line();
            }
        }
    }

    fn finish_line(&mut self) {
        if self.truncated {
            self.last.clear();
        } else if !std::str::from_utf8(&self.partial).is_ok_and(|line| line.trim().is_empty()) {
            std::mem::swap(&mut self.partial, &mut self.last);
        }
        self.partial.clear();
        self.truncated = false;
    }
}
