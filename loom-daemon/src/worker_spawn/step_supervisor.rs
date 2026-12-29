//! The per-step process boundary (issue #17984).
//!
//! A daemon-dispatched Linux step used to end at its harness. When a tool
//! process detached — a double fork, `setsid` — and the shell that launched
//! it exited, nothing under the step was left to adopt it, so the kernel
//! handed it to the nearest ancestor subreaper: on a systemd host the shared
//! user manager. Orphan adoption is the suspected cause of the 2026-12-28
//! shutdown of the user manager, daemon and running steps. The cleanup's
//! signal recipient was never recorded.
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
//! is passed through unchanged. Elsewhere the launch is the plain `exec` it
//! always was. A Linux launch that cannot arm the boundary (the flag, pidfds
//! or the process table refused) fails: a step is never started without it.
//!
//! # Lifecycle of a detached tool child
//!
//! | Step | The child |
//! |---|---|
//! | running | adopted by the step's supervisor the moment its launching process exits; its parent belongs to the step, never to the user manager |
//! | normal exit | once the harness has exited: TERM, then KILL after the grace. The step is reported exited only once they are gone (`defaults/docs/long-running-compute.md`: nothing a step starts may outlive it) |
//! | cancellation | one TERM each: a TERM to the group is forwarded only outside it, a TERM to the launcher alone to every descendant, and neither below a nested supervisor, which forwards to its own. After the grace, KILL ends what is outside both the group and the harness's tree; the rest once the harness has exited |
//!
//! Limits, stated plainly:
//!
//! * The harness, what is below it and its process group are never killed
//!   here while it runs: it may be waiting on them, and the daemon's cancel
//!   grace decides when they are.
//! * A group SIGKILL ends the supervisor, so the registry ends the leader's
//!   tree first ([`crate::subreaper::kill_tree`]) and keeps the claim if it
//!   cannot. A group SIGKILL from anyone else leaves what is outside the
//!   group to the user manager.
//! * A group TERM and a TERM to the launcher alone look the same to their
//!   receiver. A *witness*, a child in the step's group with every signal
//!   blocked, tells them apart: only a group signal is left pending on it.
//! * A SIGKILL to the launcher alone cannot be caught, so the registry's
//!   single-PID escalation kills the tree itself
//!   ([`crate::subreaper::kill_tree`]).
//! * One exemption: the host's shared `sccache` server
//!   ([`super::sccache_server`]) and everything below it — the compilers it
//!   runs for any client — are never signalled and are left to the user
//!   manager when the step ends. One step starts it for every other; a
//!   compile another step is running through it must not die with this step
//!   (#15139, #17211). A step's own `sccache` clients are not exempt.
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
    /// the shared `sccache` executable, as a path or a bare name on `PATH`.
    ///
    /// `Ok(None)` off Linux, where the launch is a plain `exec`.
    ///
    /// # Errors
    ///
    /// On Linux, when the kernel refuses the subreaper flag or pidfds, or
    /// the process table cannot be read. The step must then not start.
    pub fn arm(spare: Option<PathBuf>) -> anyhow::Result<Option<Self>> {
        #[cfg(target_os = "linux")]
        {
            linux::Supervisor::arm(spare).map(|inner| Some(Self { inner }))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = spare;
            Ok(None)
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
    use crate::subreaper::{
        become_subreaper, below, descendants_excluding, parent_table, pass_through, reap,
        signal_descendant, terminal_foreground,
    };
    use anyhow::{Context, Result};
    use std::path::{Path, PathBuf};
    use std::process::Child;
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::time::{Duration, Instant};

    const POLL: Duration = Duration::from_millis(50);
    /// How long SIGKILL is repeated before an unkillable process (one in
    /// uninterruptible sleep) is reported and left.
    const KILL_WAIT: Duration = Duration::from_secs(10);

    // First shutdown request wins. TERM may have been sent to the group or
    // to this process alone; [`Witness`] tells which. Anything else is
    // forwarded to the whole tree.
    const TERM: i32 = 1;
    const FORWARD_TERM: i32 = 2;
    static STOP: AtomicI32 = AtomicI32::new(0);
    static INTERRUPT: AtomicI32 = AtomicI32::new(0);
    /// Lets one `kill(-pgid)` reach every member before the witness is read.
    const DELIVERY: Duration = Duration::from_millis(20);

    extern "C" fn on_signal(signal: libc::c_int) {
        if signal == libc::SIGINT {
            INTERRUPT.store(signal, Ordering::Relaxed);
        } else {
            let request = if signal == libc::SIGTERM {
                TERM
            } else {
                FORWARD_TERM
            };
            let _ = STOP.compare_exchange(0, request, Ordering::Relaxed, Ordering::Relaxed);
        }
    }

    /// An idle child in the step's process group with every signal blocked: a
    /// signal sent to the group stays pending on it, one sent to the launcher
    /// alone never reaches it.
    struct Witness(i32);

    impl Witness {
        fn start() -> std::io::Result<Self> {
            // SAFETY: the child of this possibly multi-threaded process makes
            // only async-signal-safe system calls and never returns. The mask
            // is blocked before the fork so no signal can reach it first.
            unsafe {
                let mut all: libc::sigset_t = std::mem::zeroed();
                let mut old: libc::sigset_t = std::mem::zeroed();
                libc::sigfillset(&mut all);
                libc::pthread_sigmask(libc::SIG_SETMASK, &all, &mut old);
                let parent = libc::getpid();
                let pid = libc::fork();
                if pid == 0 {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                    if libc::getppid() != parent {
                        libc::_exit(0);
                    }
                    // Not `loom-daemon`, so a by-name signal does not hit it.
                    libc::prctl(libc::PR_SET_NAME, WITNESS_NAME.as_ptr());
                    // Hold none of the step's pipes or sockets open.
                    libc::syscall(libc::SYS_close_range, 0_u32, u32::MAX, 0_u32);
                    loop {
                        libc::pause();
                    }
                }
                let error = std::io::Error::last_os_error();
                libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
                if pid < 0 {
                    return Err(error);
                }
                Ok(Self(pid))
            }
        }

        /// Whether `signal` is pending on the witness. Unreadable means no, so
        /// that the harness is told rather than missed.
        fn saw(&self, signal: i32) -> bool {
            std::thread::sleep(DELIVERY);
            let Ok(status) = std::fs::read_to_string(format!("/proc/{}/status", self.0)) else {
                return false;
            };
            status
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("SigPnd:")
                        .or_else(|| line.strip_prefix("ShdPnd:"))
                })
                .filter_map(|mask| u64::from_str_radix(mask.trim(), 16).ok())
                .any(|mask| mask & (1 << (signal - 1)) != 0)
        }
    }

    impl Drop for Witness {
        fn drop(&mut self) {
            // SAFETY: signals the pid only while it is still an unreaped child.
            unsafe {
                if libc::waitpid(self.0, std::ptr::null_mut(), libc::WNOHANG) == 0 {
                    libc::kill(self.0, libc::SIGKILL);
                    libc::waitpid(self.0, std::ptr::null_mut(), 0);
                }
            }
        }
    }

    pub(super) struct Supervisor {
        /// The executable a teardown never signals, resolved.
        spare: Option<PathBuf>,
        grace: Duration,
        witness: Witness,
        /// The same for INT, replaced once it has seen one: a pending signal
        /// stays pending, and each INT is judged on its own.
        interrupts: Witness,
    }

    /// The name a witness runs under. It also marks its parent as a step
    /// supervisor to any supervisor further up.
    const WITNESS_NAME: &std::ffi::CStr = c"loom-step-wit";

    impl Supervisor {
        pub(super) fn arm(spare: Option<PathBuf>) -> Result<Self> {
            Self::arm_with(spare, become_subreaper)
        }

        /// [`Self::arm`] with the kernel request injectable.
        pub(super) fn arm_with(
            spare: Option<PathBuf>,
            subreaper: impl FnOnce() -> std::io::Result<()>,
        ) -> Result<Self> {
            subreaper().context("cannot become a child subreaper (#17984)")?;
            // Without a readable process table and pidfds nothing could be
            // ended later. Signal 0 only checks.
            descendants_excluding(|_| false).context("cannot read the process table (#17984)")?;
            #[allow(clippy::cast_possible_wrap)]
            crate::subreaper::probe_pidfd(std::process::id() as i32)
                .context("cannot signal by pidfd (#17984)")?;
            // SAFETY: installs handlers that only store to atomics. exec
            // resets caught signals in the harness.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = on_signal as *const () as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
                    if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                        return Err(std::io::Error::last_os_error())
                            .context("cannot install step signal handler (#17984)");
                    }
                }
            }
            Ok(Self {
                spare: spare.and_then(|path| resolve(&path)),
                grace: grace(),
                witness: Witness::start().context("cannot start the signal witness (#17984)")?,
                interrupts: Witness::start().context("cannot start the signal witness (#17984)")?,
            })
        }

        pub(super) fn run(self, root: Child, on_exit: impl FnOnce()) -> ! {
            let status = self.serve(root, on_exit).unwrap_or_else(|error| {
                eprintln!("step-supervisor: cannot supervise: {error:#}");
                EX_UNSUPERVISED
            });
            std::process::exit(status);
        }

        fn serve(mut self, root: Child, on_exit: impl FnOnce()) -> Result<i32> {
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
            // When KILL began to be repeated with the harness already gone.
            let mut last_resort: Option<Instant> = None;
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
                // An INT starts no teardown. One the harness has not had from
                // the terminal or its group is forwarded to it alone.
                if INTERRUPT.swap(0, Ordering::Relaxed) != 0 && status.is_none() {
                    let group = self.interrupts.saw(libc::SIGINT);
                    if group {
                        if let Ok(next) = Witness::start() {
                            self.interrupts = next;
                        }
                    }
                    // SAFETY: getpgid and getpgrp only read process groups.
                    let delivered = group && unsafe { libc::getpgid(root_pid) == libc::getpgrp() };
                    if !delivered && !terminal_foreground() {
                        // SAFETY: `root_pid` is unreaped, so the pid is still the harness's.
                        unsafe { libc::kill(root_pid, libc::SIGINT) };
                    }
                }
                let stop = STOP.load(Ordering::Relaxed);
                match stopping {
                    // The daemon's cancel reached this process, or the
                    // harness exited: whatever is left is told to stop.
                    None if stop != 0 || status.is_some() => {
                        // SAFETY: getpgrp only reads this process's group.
                        let already_signalled_group = (stop == TERM
                            && self.witness.saw(libc::SIGTERM))
                        .then(|| unsafe { libc::getpgrp() });
                        // A nested supervisor forwards to its own tree.
                        let nested = below_nested_supervisors()?;
                        self.signal_tree(libc::SIGTERM, |pid| {
                            // SAFETY: getpgid only reads the process's group.
                            nested.contains(&pid)
                                || already_signalled_group
                                    .is_some_and(|pgid| unsafe { libc::getpgid(pid) } == pgid)
                        })?;
                        // A stopped process acts on the signal only once resumed.
                        self.signal_tree(libc::SIGCONT, |_| false)?;
                        stopping = Some(Instant::now());
                    }
                    None => {}
                    Some(since) => {
                        if status.is_some() && self.remaining()?.is_empty() {
                            break;
                        }
                        if since.elapsed() >= self.grace {
                            // Never give up on a live harness: its exit, or
                            // the daemon's group KILL, ends this loop.
                            if status.is_some()
                                && last_resort.get_or_insert_with(Instant::now).elapsed()
                                    >= KILL_WAIT
                            {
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
                            // While the harness runs, leave it what it may
                            // be waiting on: its own tree and its group.
                            let mut harness = Vec::new();
                            if status.is_none() {
                                harness = below(root_pid, &parent_table()?);
                                harness.push(root_pid);
                            }
                            // SAFETY: getpgrp and getpgid only read groups.
                            let group = status.is_none().then(|| unsafe { libc::getpgrp() });
                            self.signal_tree(libc::SIGKILL, |pid| {
                                harness.contains(&pid)
                                    || group
                                        .is_some_and(|pgid| unsafe { libc::getpgid(pid) } == pgid)
                            })?;
                        }
                    }
                }
                std::thread::sleep(POLL);
            }
            // Both ways out of the loop follow the harness's reap.
            Ok(status.map_or(EX_UNSUPERVISED, pass_through))
        }

        /// What the step left behind, the spared server and its work aside:
        /// the harness while it runs, its descendants, and the orphans
        /// adopted in its place.
        fn remaining(&self) -> Result<Vec<i32>> {
            descendants_excluding(|pid| self.spared(pid))
        }

        fn signal_tree(&self, signal: i32, skip: impl Fn(i32) -> bool) -> Result<()> {
            for pid in self.remaining()? {
                if !skip(pid) {
                    signal_descendant(pid, signal, |pid| self.spared(pid));
                }
            }
            Ok(())
        }

        /// Whether `pid` is the host's shared `sccache` server, which one
        /// step starts for every other (`super::sccache_server`). The same
        /// executable also runs the clients; only the server is started with
        /// `SCCACHE_START_SERVER` in its environment.
        fn spared(&self, pid: i32) -> bool {
            // The witness is the supervisor's own, not the step's.
            if pid == self.witness.0 || pid == self.interrupts.0 {
                return true;
            }
            self.spare.as_ref().is_some_and(|exe| {
                std::fs::read_link(format!("/proc/{pid}/exe"))
                    .is_ok_and(|live| live.as_path() == exe.as_path())
                    && std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|environ| {
                        environ
                            .split(|byte| *byte == 0)
                            .any(|entry| entry.starts_with(b"SCCACHE_START_SERVER="))
                    })
            })
        }
    }

    /// Everything below a step supervisor that is itself below this one.
    fn below_nested_supervisors() -> Result<Vec<i32>> {
        let parents = parent_table()?;
        let own = i32::try_from(std::process::id()).unwrap_or_default();
        let name = WITNESS_NAME.to_bytes();
        Ok(parents
            .iter()
            .filter(|(pid, parent)| {
                **parent != own
                    && std::fs::read(format!("/proc/{pid}/comm"))
                        .is_ok_and(|comm| comm.trim_ascii_end() == name)
            })
            .flat_map(|(_, supervisor)| below(*supervisor, &parents))
            .collect())
    }

    /// The executable `wrapper` runs: a bare name is found on `PATH`, as
    /// cargo finds it.
    fn resolve(wrapper: &Path) -> Option<PathBuf> {
        if wrapper.components().count() == 1 && !wrapper.is_absolute() {
            let path = std::env::var_os("PATH")?;
            return std::env::split_paths(&path)
                .map(|dir| dir.join(wrapper))
                .find(|candidate| candidate.is_file())?
                .canonicalize()
                .ok();
        }
        wrapper.canonicalize().ok()
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "step_supervisor/tests.rs"]
mod tests;
