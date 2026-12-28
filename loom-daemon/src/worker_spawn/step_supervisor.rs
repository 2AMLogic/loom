//! The per-step process boundary (issue #17984).
//!
//! A daemon-dispatched Linux step used to end at its harness. When a tool
//! process detached — a double fork, `setsid` — and the shell that launched
//! it exited, nothing under the step was left to adopt it, so the kernel
//! handed it to the nearest ancestor subreaper: on a systemd host the shared
//! user manager. A routine cleanup aimed at "my detached process's parent"
//! then named the user manager, and on 2026-12-28 that took the daemon, every
//! agent scope and seven running steps down with it.
//!
//! This module makes the launcher (`loom-daemon spawn-worker`) a child
//! subreaper for the step it launches, as `cli::agent_deadline` and the
//! container `session_exec` worker already are for theirs. On Linux the
//! harness runs as the launcher's child instead of being `exec`ed into its
//! place, so every orphan of the step is adopted by the step's own
//! supervisor. Nothing else about the launch moves: the daemon tracks the
//! same pid (the launcher, still the leader of the step's process group),
//! the harness inherits that group, the scope unit is named exactly as
//! before, and the harness's exit status — exit code or death by signal —
//! is passed through unchanged. Elsewhere, and when the kernel refuses the
//! flag, the launch is the plain `exec` it always was.
//!
//! # Lifecycle of a detached tool child
//!
//! | Step | The child |
//! |---|---|
//! | running | adopted by the step's supervisor the moment its launching process exits; its parent belongs to the step, never to the user manager |
//! | normal exit | once the harness has exited: TERM, then KILL after the grace. The step is reported exited only once they are gone (`defaults/docs/long-running-compute.md`: nothing a step starts may outlive it) |
//! | cancellation (`cancel`: the daemon TERMs the step's process group) | the supervisor TERMs the rest of the tree at once, the `setsid` processes the group signal cannot reach included, and KILLs them after the grace |
//!
//! Limits, stated plainly:
//!
//! * The harness is never killed here: the daemon's cancel grace decides when
//!   its group is SIGKILLed, and that KILL ends the supervisor with it. What
//!   ignored TERM and sits outside the group is then adopted by the user
//!   manager after all, as before — the agent-residue reaper's scope stop is
//!   the backstop. The grace is shorter than the daemon's own 3s watchdog
//!   cancel grace so the leftovers are gone first.
//! * One exemption: the host's shared `sccache` server
//!   ([`super::sccache_server`]) is never signalled and is left to the user
//!   manager when the step ends. One step starts it for every other; a
//!   compile another step is running through it must not die with this step
//!   (#15139, #17211).
//! * Orphans of the launch's own preflight, before the harness starts, are
//!   not the step's: the `sccache --start-server` of
//!   [`super::sccache_server::ensure`] runs before the flag is set on purpose.

use std::path::PathBuf;
use std::process::Child;
use std::time::Duration;

/// Seconds between the TERM and the KILL that end what a step left behind.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(2);

/// Overrides the grace in whole milliseconds (a positive integer).
pub const GRACE_ENV: &str = "LOOM_STEP_SUPERVISOR_GRACE_MS";

/// This process could not supervise (`timeout(1)`'s convention; 124 stays
/// its deadline).
pub const EX_UNSUPERVISED: i32 = 125;

/// The grace: the environment's whole milliseconds, else [`DEFAULT_GRACE`].
#[must_use]
pub fn grace() -> Duration {
    std::env::var(GRACE_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_GRACE)
}

/// An armed step boundary.
pub struct Supervisor {
    #[cfg(target_os = "linux")]
    inner: linux::Supervisor,
}

impl Supervisor {
    /// Make the calling launcher the step's child subreaper. `spare` names
    /// the one executable a teardown never signals (the shared `sccache`).
    ///
    /// `None` off Linux, or when the kernel refuses the flag or the process
    /// table cannot be read: the launch then proceeds unsupervised, as
    /// before #17984, with the reason on stderr.
    pub fn arm(spare: Option<PathBuf>) -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            linux::Supervisor::arm(spare).map(|inner| Self { inner })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = spare;
            None
        }
    }

    /// Run an already spawned `root` under the boundary until it and
    /// everything the step left behind are gone, then exit this process
    /// with the root's status. `on_exit` runs once the root has been
    /// reaped and before anything it left behind is touched. Never returns.
    pub fn run(self, root: Child, on_exit: impl FnOnce()) -> ! {
        #[cfg(target_os = "linux")]
        {
            self.inner.run(root, on_exit)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (self, root, on_exit);
            std::process::exit(EX_UNSUPERVISED)
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{grace, EX_UNSUPERVISED};
    use crate::subreaper::{descendants, pass_through, reap, terminal_foreground};
    use anyhow::Result;
    use std::path::PathBuf;
    use std::process::Child;
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::time::{Duration, Instant};

    const POLL: Duration = Duration::from_millis(50);
    /// How long SIGKILL is repeated before an unkillable process (one in
    /// uninterruptible sleep) is reported and left.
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

    pub(super) struct Supervisor {
        /// The executable a teardown never signals, resolved.
        spare: Option<PathBuf>,
        grace: Duration,
    }

    impl Supervisor {
        pub(super) fn arm(spare: Option<PathBuf>) -> Option<Self> {
            // SAFETY: sets a process attribute and installs handlers that
            // only store to atomics. exec resets caught signals in the
            // harness, which does not inherit the subreaper flag either.
            unsafe {
                if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 {
                    eprintln!(
                        "step-supervisor: cannot become a child subreaper ({}); this step runs \
                         without a process boundary (#17984)",
                        std::io::Error::last_os_error()
                    );
                    return None;
                }
                let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
                for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
                    libc::signal(signal, handler);
                }
            }
            // Without a readable process table nothing could be ended later.
            if let Err(error) = descendants() {
                eprintln!(
                    "step-supervisor: cannot read the process table ({error:#}); this step runs \
                     without a process boundary (#17984)"
                );
                return None;
            }
            Some(Self {
                spare: spare.and_then(|path| path.canonicalize().ok()),
                grace: grace(),
            })
        }

        pub(super) fn run(self, root: Child, on_exit: impl FnOnce()) -> ! {
            let status = self.serve(root, on_exit).unwrap_or_else(|error| {
                eprintln!("step-supervisor: cannot supervise: {error:#}");
                EX_UNSUPERVISED
            });
            std::process::exit(status);
        }

        fn serve(self, root: Child, on_exit: impl FnOnce()) -> Result<i32> {
            #[allow(clippy::cast_possible_wrap)]
            let root_pid = root.id() as i32;
            // The handle is never waited on: every child, the root included,
            // is reaped through `waitpid(-1)` in `reap`.
            drop(root);
            let mut status = None;
            let mut on_exit = Some(on_exit);
            // When what is left was first told to stop.
            let mut stopping: Option<Instant> = None;
            let mut killing = false;
            loop {
                let drained = reap(root_pid, &mut status)?;
                if status.is_some() {
                    if let Some(on_exit) = on_exit.take() {
                        on_exit();
                    }
                }
                if drained {
                    break;
                }
                // An INT from elsewhere than the terminal goes to the harness
                // alone and starts no teardown.
                if INTERRUPT.swap(0, Ordering::Relaxed) != 0
                    && status.is_none()
                    && !terminal_foreground()
                {
                    // SAFETY: `root_pid` is unreaped, so the pid is still the harness's.
                    unsafe { libc::kill(root_pid, libc::SIGINT) };
                }
                match stopping {
                    // The daemon's cancel reached this process, or the
                    // harness exited: whatever is left is told to stop.
                    None if STOP.load(Ordering::Relaxed) != 0 || status.is_some() => {
                        self.signal_tree(libc::SIGTERM, root_pid)?;
                        // A stopped process acts on the signal only once resumed.
                        self.signal_tree(libc::SIGCONT, root_pid)?;
                        stopping = Some(Instant::now());
                    }
                    None => {}
                    Some(since) => {
                        if status.is_some() && self.remaining()?.is_empty() {
                            break;
                        }
                        let elapsed = since.elapsed();
                        if elapsed >= self.grace {
                            if elapsed >= self.grace + KILL_WAIT {
                                eprintln!(
                                    "step-supervisor: processes survived SIGKILL, leaving them: {:?}",
                                    self.remaining()?
                                );
                                break;
                            }
                            if !killing {
                                eprintln!(
                                    "step-supervisor: sending signal KILL to what the step left behind"
                                );
                                killing = true;
                            }
                            self.signal_tree(libc::SIGKILL, root_pid)?;
                        }
                    }
                }
                std::thread::sleep(POLL);
            }
            Ok(match status {
                Some(raw) => pass_through(raw),
                None => 128 + libc::SIGKILL,
            })
        }

        /// What the step left behind, the spared server aside: the harness
        /// while it runs, its descendants, and the orphans adopted in its
        /// place.
        fn remaining(&self) -> Result<Vec<i32>> {
            Ok(descendants()?
                .into_iter()
                .filter(|pid| !self.spared(*pid))
                .collect())
        }

        fn signal_tree(&self, signal: i32, root: i32) -> Result<()> {
            for pid in self.remaining()? {
                // The harness is never killed here: the daemon's cancel
                // grace decides when the step's group is SIGKILLed.
                if signal == libc::SIGKILL && pid == root {
                    continue;
                }
                // SAFETY: plain kill(2) on a pid just read below this process.
                unsafe { libc::kill(pid, signal) };
            }
            Ok(())
        }

        /// Whether `pid` is the host's shared `sccache` server, which one
        /// step starts for every other (`super::sccache_server`).
        fn spared(&self, pid: i32) -> bool {
            self.spare.as_ref().is_some_and(|exe| {
                std::fs::read_link(format!("/proc/{pid}/exe"))
                    .is_ok_and(|live| live.as_path() == exe.as_path())
            })
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "step_supervisor/tests.rs"]
mod tests;
