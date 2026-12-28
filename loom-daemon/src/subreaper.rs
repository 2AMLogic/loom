//! The mechanics shared by the Linux child-subreaper supervisors:
//! `cli::agent_deadline` (a wall-clock ceiling on one tree) and
//! `worker_spawn::step_supervisor` (the per-step process boundary, #17984).
//!
//! Each makes itself a child subreaper (`PR_SET_CHILD_SUBREAPER`) and runs
//! its command as a child. A group signal (`kill(-pgid, …)`) cannot end a
//! whole tree, because `setsid`/`setpgid` children and anything whose parent
//! has exited are in no group the supervisor can name; as a subreaper it
//! ADOPTS those, so they are its descendants by parent pid. This module reads
//! that tree from `/proc` and turns a child's wait status into the
//! supervisor's own, so the caller's `waitpid` sees no difference.
//!
//! Linux only: elsewhere none of this has a `/proc` to read.

use std::collections::HashMap;

/// `pid -> ppid` from one `/proc/<pid>/stat` line. The command name may
/// hold spaces and parentheses, so fields are read after the last `)`.
pub(crate) fn parse_ppid(stat: &str) -> Option<i32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Every process below `root` in a `pid -> ppid` table.
pub(crate) fn below(root: i32, parents: &HashMap<i32, i32>) -> Vec<i32> {
    let mut found = vec![root];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next];
        next += 1;
        for (&pid, &ppid) in parents {
            if ppid == parent && !found.contains(&pid) {
                found.push(pid);
            }
        }
    }
    found.split_off(1)
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{below, parse_ppid};
    use anyhow::{Context, Result};
    use std::collections::HashMap;

    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::time::{Duration, Instant};

    /// Make the calling process a child subreaper.
    pub(crate) fn become_subreaper() -> std::io::Result<()> {
        // SAFETY: sets a process attribute only.
        if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// A handle on the one process that has `pid` now; a later process that
    /// reuses the number is not reachable through it.
    fn pidfd(pid: i32) -> std::io::Result<OwnedFd> {
        // SAFETY: pidfd_open takes two integers and returns a new descriptor.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        #[allow(clippy::cast_possible_truncation)]
        // SAFETY: the descriptor is new and owned by nothing else.
        Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
    }

    fn send(process: &OwnedFd, signal: i32) -> std::io::Result<()> {
        // SAFETY: a live pidfd, no siginfo, no flags.
        let sent = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                process.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if sent != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Whether this kernel lets the caller signal `pid` by pidfd.
    pub(crate) fn probe_pidfd(pid: i32) -> std::io::Result<()> {
        send(&pidfd(pid)?, 0)
    }

    /// Signal `pid` only if it is still below the calling process with no
    /// `spared` process on the way. The process is pinned first and its
    /// ancestry read second, so a pid reused since it was listed is never
    /// signalled. True if the signal was sent.
    pub(crate) fn signal_descendant(pid: i32, signal: i32, spared: impl Fn(i32) -> bool) -> bool {
        let Ok(process) = pidfd(pid) else {
            return false;
        };
        #[allow(clippy::cast_possible_wrap)]
        let own = std::process::id() as i32;
        let mut current = pid;
        // Bounded: reuse during the walk must not turn it into a cycle.
        for _ in 0..1024 {
            if current <= 1 || current == own || spared(current) {
                return false;
            }
            match ppid_of(current) {
                Some(ppid) if ppid == own => return send(&process, signal).is_ok(),
                Some(ppid) => current = ppid,
                None => return false,
            }
        }
        false
    }

    fn ppid_of(pid: i32) -> Option<i32> {
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        parse_ppid(&String::from_utf8_lossy(&stat))
    }

    /// Every process below the calling process: its children, those their
    /// children, and every orphan it adopted as a subreaper.
    pub(crate) fn descendants() -> Result<Vec<i32>> {
        descendants_excluding(|_| false)
    }

    /// [`descendants`] without the `spared` processes and all below them.
    pub(crate) fn descendants_excluding(spared: impl Fn(i32) -> bool) -> Result<Vec<i32>> {
        #[allow(clippy::cast_possible_wrap)]
        let own = std::process::id() as i32;
        below_excluding(own, spared)
    }

    /// `pid -> ppid` for every process now in the table.
    pub(crate) fn parent_table() -> Result<HashMap<i32, i32>> {
        let mut parents = HashMap::new();
        for entry in std::fs::read_dir("/proc").context("reading /proc")? {
            let Some(pid) = entry?.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            // A process that ended since the listing has no stat to read.
            if let Some(ppid) = ppid_of(pid) {
                parents.insert(pid, ppid);
            }
        }
        Ok(parents)
    }

    fn below_excluding(root: i32, spared: impl Fn(i32) -> bool) -> Result<Vec<i32>> {
        let mut parents = parent_table()?;
        for pid in below(root, &parents) {
            if spared(pid) {
                parents.remove(&pid);
            }
        }
        Ok(below(root, &parents))
    }

    /// How long [`kill_tree`] waits for what it killed to end.
    const KILLED_WAIT: Duration = Duration::from_secs(5);

    /// SIGKILL `root` and everything below it, except `spared` processes and
    /// theirs, and wait for them to end. For a caller outside the tree whose
    /// `root` is a supervisor: killing the supervisor alone would leave its
    /// whole tree running. The tree is stopped before it is killed, so that
    /// nothing forks away or is re-parented while it is being listed.
    ///
    /// True if `root` was signalled and all of it ended.
    pub(crate) fn kill_tree(root: i32, spared: impl Fn(i32) -> bool) -> bool {
        #[allow(clippy::cast_possible_wrap)]
        let own = std::process::id() as i32;
        if root <= 1 || root == own {
            return false;
        }
        let Ok(supervisor) = pidfd(root) else {
            return false;
        };
        if send(&supervisor, libc::SIGSTOP).is_err() {
            return false;
        }
        let mut frozen: HashMap<i32, OwnedFd> = HashMap::new();
        // Bounded: a tree that outruns the stop must not hold the caller.
        for _ in 0..100 {
            let Ok(tree) = below_excluding(root, &spared) else {
                break;
            };
            let before = frozen.len();
            // Never a tree that holds the caller.
            for pid in tree.into_iter().filter(|pid| *pid != own) {
                if let std::collections::hash_map::Entry::Vacant(slot) = frozen.entry(pid) {
                    if let Ok(process) = pidfd(pid) {
                        let _ = send(&process, libc::SIGSTOP);
                        slot.insert(process);
                    }
                }
            }
            if frozen.len() == before {
                break;
            }
        }
        for process in frozen.values() {
            let _ = send(process, libc::SIGKILL);
        }
        let killed = send(&supervisor, libc::SIGKILL).is_ok();
        let deadline = Instant::now() + KILLED_WAIT;
        let ended = frozen
            .values()
            .chain([&supervisor])
            .all(|process| wait_for_exit(process, deadline));
        killed && ended
    }

    /// A pidfd turns readable when its process exits, reaped or not.
    fn wait_for_exit(process: &OwnedFd, deadline: Instant) -> bool {
        let mut poll = libc::pollfd {
            fd: process.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let left = deadline.saturating_duration_since(Instant::now());
        let millis = i32::try_from(left.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: one valid pollfd for the duration of the call.
        unsafe { libc::poll(&mut poll, 1, millis) == 1 }
    }

    /// Reap every exited child, keeping `root`'s wait status in `status`.
    /// True once no child is left, which for a subreaper means no
    /// descendant is left.
    pub(crate) fn reap(root: i32, status: &mut Option<i32>) -> Result<bool> {
        loop {
            let mut raw = 0;
            // SAFETY: `raw` is a valid out-pointer for the duration of the call.
            let pid = unsafe { libc::waitpid(-1, &mut raw, libc::WNOHANG) };
            if pid == 0 {
                return Ok(false);
            }
            if pid < 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ECHILD) {
                    return Ok(true);
                }
                if error.kind() != std::io::ErrorKind::Interrupted {
                    return Err(error.into());
                }
            } else if pid == root {
                *status = Some(raw);
            }
        }
    }

    /// A child's wait status as this process's own: its exit code, or a
    /// death by the same signal, so the caller's `waitpid` sees no
    /// difference.
    pub(crate) fn pass_through(raw: i32) -> i32 {
        if libc::WIFEXITED(raw) {
            return libc::WEXITSTATUS(raw);
        }
        let signal = libc::WTERMSIG(raw);
        // SAFETY: restores the default action and signals this process only.
        // Core dumps are off so this process does not write a second one.
        unsafe {
            let none = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            libc::setrlimit(libc::RLIMIT_CORE, &none);
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
        128 + signal
    }

    /// Whether INT can only have come from the terminal, which has already
    /// delivered it to the command in this shared process group.
    pub(crate) fn terminal_foreground() -> bool {
        // SAFETY: both calls only read process state.
        unsafe { libc::tcgetpgrp(0) == libc::getpgrp() }
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::{
    become_subreaper, descendants, descendants_excluding, kill_tree, parent_table, pass_through,
    probe_pidfd, reap, signal_descendant, terminal_foreground,
};

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{below, parse_ppid};

    #[test]
    fn ppid_is_read_after_a_command_name_with_parentheses() {
        assert_eq!(parse_ppid("12 (a) b (c)) S 7 12 12 0"), Some(7));
        assert_eq!(parse_ppid("garbage"), None);
    }

    #[test]
    fn descendants_are_followed_by_parent_pid_only() {
        let table = [(2, 1), (3, 2), (4, 3), (5, 1), (6, 9)]
            .into_iter()
            .collect();
        let mut found = below(2, &table);
        found.sort_unstable();
        assert_eq!(found, [3, 4]);
    }

    #[test]
    fn only_an_unspared_descendant_is_signalled() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        // SAFETY: reads this process's parent pid.
        let parent = unsafe { libc::getppid() };
        assert!(!super::signal_descendant(parent, 0, |_| false), "not below us");
        assert!(!super::signal_descendant(pid, libc::SIGKILL, |p| p == pid));
        assert!(super::signal_descendant(pid, libc::SIGKILL, |_| false));
        child.wait().unwrap();
        assert!(!super::signal_descendant(pid, 0, |_| false), "reaped");
    }

    #[test]
    fn the_calling_process_tree_is_readable_and_excludes_the_caller() {
        let found = super::descendants().unwrap();
        assert!(
            !found.contains(&(std::process::id() as i32)),
            "the caller is not its own descendant: {found:?}"
        );
    }
}
