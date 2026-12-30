//! Bind a plain reply to the lifetime of the direct CLI. The caller still
//! owns descendant cleanup.

use super::{signals, POLL, SIGNAL};
use anyhow::{ensure, Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::{net::UnixStream, process::ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::{atomic::Ordering, mpsc, Arc, Weak};
use std::thread;

const MAX_REPLY_LINE_BYTES: usize = 8 * 1024;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    id: String,
    /// Append Claude's combined retry output, or Codex's stderr, to this file.
    #[arg(long)]
    monitor: Option<PathBuf>,
    #[arg(last = true, required = true)]
    cli_args: Vec<std::ffi::OsString>,
}

pub(super) fn valid_capture_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[derive(Clone, Copy)]
pub(super) enum Runtime {
    Claude,
    Codex,
}

pub(super) fn run(runtime: Runtime, args: Args) -> Result<i32> {
    let (program, prefix) = match runtime {
        Runtime::Claude => ("claude", "LOOM_CLAUDE_STDOUT"),
        Runtime::Codex => ("codex", "LOOM_CODEX_STDOUT"),
    };
    ensure!(valid_capture_id(&args.id), "invalid {program} capture ID");
    let mut argv = args.cli_args.into_iter();
    // The Codex adapter passes its complete invocation, including any
    // configured sandbox launcher. The Claude CLI takes its print-mode args.
    let executable = match runtime {
        Runtime::Claude => "claude".into(),
        Runtime::Codex => argv.next().context("missing Codex command")?,
    };
    let mut command = Command::new(executable);
    command.args(argv);
    let (reader, writer) = UnixStream::pair()?;
    command.stdout(OwnedFd::from(writer.try_clone()?));
    let mut readers = vec![reader];
    let mut writers = vec![writer];
    let monitor = if let Some(path) = args.monitor {
        let (reader, writer) = UnixStream::pair()?;
        command.stderr(OwnedFd::from(writer.try_clone()?));
        readers.push(reader);
        writers.push(writer);
        OpenOptions::new()
            .append(true)
            .open(path)
            .inspect_err(|error| {
                eprintln!("session-exec: cannot open {program} output monitor: {error}")
            })
            .ok()
    } else {
        None
    };
    signals();
    // The Codex launcher announces the transport and capture ID itself.
    if matches!(runtime, Runtime::Claude) {
        eprintln!("# LOOM_CLI_START runtime=claude stdout_capture={} capture_lines=1", args.id);
    }
    // Only this thread can block on a slow output sink. The supervisor remains
    // able to signal and reap the CLI even if the caller never reads again.
    let (publish, exited) = mpsc::channel();
    let (notify, events) = mpsc::channel();
    let done = notify.clone();
    thread::Builder::new().spawn(move || {
        let result = relay_output(readers, runtime, monitor).and_then(|line| {
            if exited.recv() == Ok(true) {
                line.publish(prefix, &args.id)?;
            }
            Ok(())
        });
        let _ = done.send(Event::Relayed(result));
    })?;
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            eprintln!("session-exec: cannot launch {program}: {error}");
            return Ok(if error.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            });
        }
    };
    drop(command);
    let result = supervise(&mut child, writers, publish, notify, events);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

enum Event {
    Exited(io::Result<()>),
    Relayed(Result<()>),
}

/// Wait for child exit without reaping. Until the supervisor calls wait(),
/// even a concurrent cancellation can only signal this invocation's PID.
fn close_on_exit(pid: u32, writers: &[UnixStream]) -> io::Result<()> {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
    loop {
        let rc = unsafe {
            libc::waitid(libc::P_PID, pid, info.as_mut_ptr(), libc::WEXITED | libc::WNOWAIT)
        };
        if rc == 0 {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    // Close every inherited copy before notifying the supervisor, even if
    // the output reader is paused. Bytes already queued can still be read.
    for writer in writers {
        writer.shutdown(Shutdown::Write)?;
    }
    Ok(())
}

fn supervise(
    child: &mut Child,
    writers: Vec<UnixStream>,
    publish: mpsc::Sender<bool>,
    notify: mpsc::Sender<Event>,
    events: mpsc::Receiver<Event>,
) -> Result<i32> {
    let pid = child.id();
    thread::Builder::new().spawn(move || {
        let _ = notify.send(Event::Exited(close_on_exit(pid, &writers)));
    })?;
    let mut cancellation = 0;
    let mut status = None;
    loop {
        let signal = SIGNAL.swap(0, Ordering::Relaxed);
        if signal != 0 {
            cancellation = signal;
            if status.is_none() {
                unsafe { libc::kill(pid as i32, signal) };
            }
        }
        if cancellation != 0 && status.is_some() {
            // This CLI subcommand exits the process. A cancelled reader can
            // leave the output thread permanently blocked in write().
            return Ok(128 + cancellation);
        }
        match events.recv_timeout(POLL) {
            Ok(Event::Exited(result)) => {
                result?;
                let exit = child.wait()?;
                status = Some(exit);
                let _ = publish.send(exit.success() && cancellation == 0);
            }
            Ok(Event::Relayed(result)) => {
                result?;
                let exit = status.context("relay ended before CLI exit")?;
                return Ok(exit.code().unwrap_or(128 + exit.signal().unwrap_or(1)));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => anyhow::bail!("capture stopped"),
        }
    }
}

/// The session host supervises the worker while this thread forwards stdout.
/// The host observes the worker's cleanup acknowledgement and publishes the
/// complete reply before any journal drain can add diagnostics or be cancelled.
pub(super) struct SessionStdout {
    result: mpsc::Receiver<Result<TerminalLine>>,
    input: Weak<File>,
}

impl SessionStdout {
    pub(super) fn start(stdout: std::process::ChildStdout) -> Self {
        let stdout = Arc::new(File::from(OwnedFd::from(stdout)));
        let input = Arc::downgrade(&stdout);
        let (done, result) = mpsc::channel();
        thread::spawn(move || {
            let _ = done.send(relay_output(vec![&*stdout], Runtime::Codex, None));
        });
        Self { result, input }
    }

    /// Docker can still be flushing buffered stdout when the worker has
    /// reaped the CLI. Drain it so a blocked forwarder cannot keep the Docker
    /// client from delivering its cleanup acknowledgement and exiting.
    pub(super) fn discard_on_cancel(&self) {
        if let Some(input) = self.input.upgrade() {
            thread::spawn(move || {
                let _ = io::copy(&mut &*input, &mut io::sink());
            });
        }
    }

    pub(super) fn finish(self, id: &str, code: i32, cancelled: impl Fn() -> bool) -> Result<i32> {
        loop {
            // The worker has acknowledged cleanup. Its exit can precede a
            // cancellation while the caller is still blocking the last write.
            if cancelled() {
                return Ok(143);
            }
            match self.result.recv_timeout(POLL) {
                Ok(result) => {
                    let line = result?;
                    if code == 0 {
                        line.publish("LOOM_CODEX_STDOUT", id)?;
                    }
                    return Ok(code);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => anyhow::bail!("stdout relay stopped"),
            }
        }
    }
}

fn relay_output<R: Read + AsFd>(
    mut readers: Vec<R>,
    runtime: Runtime,
    mut monitor: Option<File>,
) -> Result<TerminalLine> {
    let mut poll_fds: Vec<_> = readers
        .iter()
        .map(|reader| libc::pollfd {
            fd: reader.as_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    // Raw file handles avoid the global stdout lock, including its flush at
    // process exit when a cancelled writer may still be blocked.
    let mut stdout = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let mut stderr = File::from(io::stderr().as_fd().try_clone_to_owned()?);
    let mut terminal = TerminalLine::default();
    let mut bytes = [0; 16 * 1024];
    while poll_fds.iter().any(|fd| fd.fd != -1) {
        // The read ends stay open for the lifetime of these poll descriptors.
        let ready = unsafe { libc::poll(poll_fds.as_mut_ptr(), poll_fds.len() as _, -1) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("poll CLI output");
        }
        for (index, (fd, reader)) in poll_fds.iter_mut().zip(&mut readers).enumerate() {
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
            let retry = matches!(runtime, Runtime::Claude);
            if index == 0 || retry {
                stdout.write_all(chunk)?;
            } else {
                stderr.write_all(chunk)?;
            }
            if index != 0 || retry {
                if let Some(file) = &mut monitor {
                    if let Err(error) = file.write_all(chunk) {
                        let name = if retry {
                            "Claude retry"
                        } else {
                            "Codex stderr"
                        };
                        eprintln!("session-exec: cannot write {name} monitor: {error}");
                        monitor = None;
                    }
                }
            }
            if index == 0 {
                terminal.push(chunk, runtime);
            }
        }
    }
    terminal.finish_line();
    Ok(terminal)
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
    fn publish(&self, prefix: &str, id: &str) -> io::Result<()> {
        let mut record = format!("\n# {prefix}_BEGIN {id}\n").into_bytes();
        record.extend_from_slice(&self.last);
        record.push(b'\n');
        writeln!(record, "# {prefix}_END {id}")?;
        io::stderr().write_all(&record)
    }

    fn push(&mut self, chunk: &[u8], runtime: Runtime) {
        for &byte in chunk {
            if byte == b'\n' {
                self.finish_line();
                continue;
            }
            // Plain Codex historically folds horizontal whitespace before
            // applying the capture limit. Forwarding always uses the raw bytes.
            let codex = matches!(runtime, Runtime::Codex);
            let byte = if codex && matches!(byte, b' ' | b'\t' | 11 | 12 | b'\r') {
                if self.partial.last() == Some(&b' ') {
                    continue;
                }
                b' '
            } else {
                byte
            };
            if self.partial.len() < MAX_REPLY_LINE_BYTES {
                self.partial.push(byte);
            } else if codex || !byte.is_ascii_whitespace() {
                self.truncated = true;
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
