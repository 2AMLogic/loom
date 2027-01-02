//! `loom-daemon agent-deadline` — a wall-clock ceiling on a whole process tree
//! (#16272).
//!
//! A Claude launch nested in another launcher's scope cannot get
//! `RuntimeMaxSec`: systemd accepts it only when a scope is created. A group
//! signal (`timeout(1)`) is no substitute, because Claude Code starts every
//! tool command in a process group of its own. So this process makes itself a
//! child subreaper, runs the command, and ends its DESCENDANTS by parent pid:
//! a `setsid`/`setpgid` child, or one whose parent has exited, stays below it.
//!
//! When the deadline passes, or this process gets TERM/HUP/QUIT, or the
//! command exits and leaves processes behind, every descendant is signalled,
//! and whatever remains after the grace period is SIGKILLed. An INT is passed
//! to the command alone and starts no countdown. The tree is read and the
//! status passed through by `crate::subreaper`, which the per-step boundary
//! (`worker_spawn::step_supervisor`, #17984) shares with this one.
//!
//! # Exit status
//!
//! | Status | Meaning |
//! |---|---|
//! | [`EX_DEADLINE`] (124) | the deadline passed, whether TERM or KILL ended the tree |
//! | 125 | this process could not supervise (unsupported platform, no `/proc`) |
//! | 126 / 127 | the command could not be executed / was not found |
//! | otherwise | the command's own exit code, or death by the same signal |

use anyhow::Result;

/// The one status a deadline expiry returns (`timeout(1)`'s convention).
#[cfg(target_os = "linux")]
pub(crate) const EX_DEADLINE: i32 = 124;
const EX_UNSUPERVISED: i32 = 125;

#[derive(clap::Args)]
pub(crate) struct AgentDeadlineArgs {
    /// Wall-clock ceiling in seconds, counted from this process's start.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    secs: u64,
    /// Seconds between the first signal and SIGKILL.
    #[arg(long, default_value_t = 90, value_parser = clap::value_parser!(u64).range(1..))]
    grace_secs: u64,
    /// The command and its arguments.
    #[arg(last = true, required = true)]
    command: Vec<std::ffi::OsString>,
}

impl AgentDeadlineArgs {
    pub(crate) fn run(self) -> Result<()> {
        #[cfg(target_os = "linux")]
        let status = linux::supervise(&self).unwrap_or_else(|error| {
            eprintln!("agent-deadline: cannot supervise: {error:#}");
            EX_UNSUPERVISED
        });
        #[cfg(not(target_os = "linux"))]
        let status = {
            let _ = (self.secs, self.grace_secs, self.command);
            eprintln!("agent-deadline: supported on Linux only");
            EX_UNSUPERVISED
        };
        std::process::exit(status)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{AgentDeadlineArgs, EX_DEADLINE};
    use crate::subreaper::{descendants, pass_through, reap, terminal_foreground};
    use anyhow::{Context, Result};
    use std::process::Command;
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::time::{Duration, Instant};

    const POLL: Duration = Duration::from_millis(50);
    /// How long SIGKILL is repeated before an unkillable process (another
    /// user's, or one in uninterruptible sleep) is reported and left.
    const KILL_WAIT: Duration = Duration::from_secs(10);

    static STOP: AtomicI32 = AtomicI32::new(0);
    static INTERRUPT: AtomicI32 = AtomicI32::new(0);

    extern "C" fn on_signal(signal: libc::c_int) {
        if signal == libc::SIGINT {
            INTERRUPT.store(signal, Ordering::Relaxed);
        } else {
            STOP.store(signal, Ordering::Relaxed);
        }
    }

    fn signal_all(signal: i32) -> Result<()> {
        for pid in descendants()? {
            // SAFETY: plain kill(2) on a pid just read below this process.
            unsafe { libc::kill(pid, signal) };
        }
        Ok(())
    }

    pub(super) fn supervise(args: &AgentDeadlineArgs) -> Result<i32> {
        let deadline = Instant::now().checked_add(Duration::from_secs(args.secs));
        let grace = Duration::from_secs(args.grace_secs);
        // SAFETY: sets a process attribute and installs handlers that only
        // store to atomics. exec resets caught signals in the command.
        unsafe {
            if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error()).context("PR_SET_CHILD_SUBREAPER");
            }
            let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
                libc::signal(signal, handler);
            }
        }
        // Without a readable process table nothing could be ended later.
        descendants()?;
        let child = match Command::new(&args.command[0])
            .args(&args.command[1..])
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                eprintln!("agent-deadline: cannot run {:?}: {error}", args.command[0]);
                return Ok(if error.kind() == std::io::ErrorKind::NotFound {
                    127
                } else {
                    126
                });
            }
        };
        #[allow(clippy::cast_possible_wrap)]
        let root = child.id() as i32;
        let mut status = None;
        let mut expired = false;
        let mut killing = false;
        // When the tree was first told to stop.
        let mut stopping: Option<Instant> = None;
        loop {
            if reap(root, &mut status)? {
                break;
            }
            if INTERRUPT.swap(0, Ordering::Relaxed) != 0
                && status.is_none()
                && !terminal_foreground()
            {
                // SAFETY: `root` is unreaped, so the pid is still the command's.
                unsafe { libc::kill(root, libc::SIGINT) };
            }
            match stopping {
                None => {
                    expired = status.is_none() && deadline.is_some_and(|d| Instant::now() >= d);
                    let received = STOP.load(Ordering::Relaxed);
                    let first = if received != 0 {
                        Some(received)
                    } else if expired || status.is_some() {
                        Some(libc::SIGTERM)
                    } else {
                        None
                    };
                    if let Some(signal) = first {
                        if expired {
                            eprintln!(
                                "agent-deadline: {}s wall-clock deadline reached; sending signal TERM to the process tree",
                                args.secs
                            );
                        }
                        signal_all(signal)?;
                        // A stopped process acts on the signal only once resumed.
                        signal_all(libc::SIGCONT)?;
                        stopping = Some(Instant::now());
                    }
                }
                Some(since) if since.elapsed() >= grace => {
                    if since.elapsed() >= grace.saturating_add(KILL_WAIT) {
                        eprintln!(
                            "agent-deadline: processes survived SIGKILL, leaving them: {:?}",
                            descendants()?
                        );
                        break;
                    }
                    if expired && !killing {
                        eprintln!("agent-deadline: sending signal KILL to the process tree");
                    }
                    killing = true;
                    signal_all(libc::SIGKILL)?;
                }
                Some(_) => {}
            }
            std::thread::sleep(POLL);
        }
        Ok(match status {
            _ if expired => EX_DEADLINE,
            Some(raw) => pass_through(raw),
            None => 128 + libc::SIGKILL,
        })
    }
}
