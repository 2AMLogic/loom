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

    /// Every process below the calling process: its children, those their
    /// children, and every orphan it adopted as a subreaper.
    pub(crate) fn descendants() -> Result<Vec<i32>> {
        let mut parents = HashMap::new();
        for entry in std::fs::read_dir("/proc").context("reading /proc")? {
            let Some(pid) = entry?.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            // A process that ended since the listing has no stat to read.
            let Ok(stat) = std::fs::read(format!("/proc/{pid}/stat")) else {
                continue;
            };
            if let Some(ppid) = parse_ppid(&String::from_utf8_lossy(&stat)) {
                parents.insert(pid, ppid);
            }
        }
        #[allow(clippy::cast_possible_wrap)]
        Ok(below(std::process::id() as i32, &parents))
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
pub(crate) use linux::{descendants, pass_through, reap, terminal_foreground};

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
    fn the_calling_process_tree_is_readable_and_excludes_the_caller() {
        let found = super::descendants().unwrap();
        assert!(
            !found.contains(&(std::process::id() as i32)),
            "the caller is not its own descendant: {found:?}"
        );
    }
}
