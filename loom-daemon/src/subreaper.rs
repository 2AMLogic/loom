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
    use std::collections::{HashMap, HashSet};
    use std::io;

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
    /// `spared` process on the way. True if the signal was sent.
    pub(crate) fn signal_descendant(pid: i32, signal: i32, spared: impl Fn(i32) -> bool) -> bool {
        #[allow(clippy::cast_possible_wrap)]
        let own = std::process::id() as i32;
        pin_descendant(own, pid, &spared)
            .is_ok_and(|process| process.is_some_and(|fd| send(&fd, signal).is_ok()))
    }

    /// Open first, then verify the pinned process still belongs to this tree.
    /// A missing process or a changed parent is an ordinary race. An inability
    /// to check ownership is an error that a hard teardown must retry.
    fn pin_descendant(
        root: i32,
        pid: i32,
        spared: &impl Fn(i32) -> bool,
    ) -> io::Result<Option<OwnedFd>> {
        let process = match pidfd(pid) {
            Ok(process) => process,
            Err(error) if vanished(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let belongs = has_ancestor(pid, root, spared)?;
        Ok(belongs.then_some(process))
    }

    fn has_ancestor(
        mut pid: i32,
        ancestor: i32,
        spared: &impl Fn(i32) -> bool,
    ) -> io::Result<bool> {
        for _ in 0..1024 {
            if pid <= 1 || spared(pid) {
                return Ok(false);
            }
            pid = match read_ppid(pid) {
                Ok(parent) => parent,
                Err(error) if vanished(&error) => return Ok(false),
                Err(error) => return Err(error),
            };
            if pid == ancestor {
                return Ok(true);
            }
        }
        Err(io::Error::other("could not establish process ancestry"))
    }

    fn read_ppid(pid: i32) -> io::Result<i32> {
        let stat = std::fs::read(format!("/proc/{pid}/stat"))?;
        parse_ppid(&String::from_utf8_lossy(&stat))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid proc stat"))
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
        Ok(below_excluding(own, parent_table()?, &spared))
    }

    /// `pid -> ppid` for every process now in the table.
    pub(crate) fn parent_table() -> Result<HashMap<i32, i32>> {
        read_parent_table(false)
    }

    fn read_parent_table(require_complete: bool) -> Result<HashMap<i32, i32>> {
        let mut parents = HashMap::new();
        for entry in std::fs::read_dir("/proc").context("reading /proc")? {
            let Some(pid) = entry?.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            // A process that ended since the listing has no stat to read.
            // Any other failure would silently shorten the tree.
            match read_ppid(pid) {
                Ok(ppid) => {
                    parents.insert(pid, ppid);
                }
                Err(error) if vanished(&error) || !require_complete => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("reading /proc/{pid}/stat"))
                }
            }
        }
        Ok(parents)
    }

    fn below_excluding(
        root: i32,
        mut parents: HashMap<i32, i32>,
        spared: &impl Fn(i32) -> bool,
    ) -> Vec<i32> {
        for pid in below(root, &parents) {
            if spared(pid) {
                parents.remove(&pid);
            }
        }
        below(root, &parents)
    }

    /// How long [`kill_tree`] waits for what it killed to end.
    const KILLED_WAIT: Duration = Duration::from_secs(5);

    fn vanished(error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
    }

    /// End a supervisor last so it retains ownership of detached descendants
    /// throughout escalation. Each signal uses a freshly validated pidfd. Only
    /// the root and one descendant need descriptors at the same time.
    pub(crate) fn kill_tree(root: i32, spared: impl Fn(i32) -> bool) -> Result<()> {
        let own = i32::try_from(std::process::id())?;
        anyhow::ensure!(root > 1 && root != own, "invalid step leader {root}");
        let supervisor = pidfd(root)?;
        anyhow::ensure!(!has_ancestor(own, root, &|_| false)?, "step tree contains the caller");
        // Once the leader is stopped it cannot fork or abandon its tree on
        // its own. Keep it stopped until the registry can complete a retry.
        let deadline = Instant::now() + KILLED_WAIT;
        stop_before_listing(root, &supervisor, deadline)?;
        let mut stopped = HashSet::new();
        loop {
            anyhow::ensure!(Instant::now() < deadline, "process tree {root} did not end in time");
            let tree = below_excluding(root, read_parent_table(true)?, &spared);
            // Freeze newly discovered descendants, then rescan for children
            // forked while the stops were being delivered.
            let mut discovered = false;
            for &pid in &tree {
                if stopped.insert(pid) {
                    if let Some(fd) = pin_descendant(root, pid, &spared)? {
                        stop_before_listing(pid, &fd, deadline)?;
                    }
                    discovered = true;
                }
            }
            if discovered {
                continue;
            }
            let mut rescan = false;
            // A child may itself be a subreaper. Confirm that each child has
            // ended before killing its parent; never lose a still-live subtree
            // because opening a pidfd or sending a signal failed.
            for pid in tree.into_iter().rev() {
                if let Some(fd) = pin_descendant(root, pid, &spared)? {
                    if !wait_for_exit(&fd, Instant::now()) {
                        send_if_present(&fd, libc::SIGKILL)?;
                        anyhow::ensure!(wait_for_exit(&fd, deadline), "pid {pid} did not exit");
                        rescan = true;
                    }
                } else {
                    // The snapshot raced a disappearance or adoption. Only
                    // a fresh listing can confirm where that subtree went.
                    rescan = true;
                }
            }
            if !rescan {
                send_if_present(&supervisor, libc::SIGKILL)?;
                anyhow::ensure!(wait_for_exit(&supervisor, deadline), "leader {root} did not exit");
                return Ok(());
            }
        }
    }

    /// Wait for the stop to take effect before relying on a child listing.
    /// A successful signal send alone still leaves a window to fork.
    fn stop_before_listing(pid: i32, fd: &OwnedFd, deadline: Instant) -> Result<()> {
        send_if_present(fd, libc::SIGSTOP)?;
        while !wait_for_exit(fd, Instant::now()) {
            match std::fs::read(format!("/proc/{pid}/stat")) {
                Ok(stat) => {
                    let rest = stat.rsplit(|&byte| byte == b')').next().unwrap_or_default();
                    if matches!(rest.get(1), Some(b'T' | b't')) {
                        return Ok(());
                    }
                }
                Err(error) if vanished(&error) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
            anyhow::ensure!(Instant::now() < deadline, "pid {pid} did not stop");
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    fn send_if_present(fd: &OwnedFd, signal: i32) -> io::Result<()> {
        match send(fd, signal) {
            Err(error) if vanished(&error) => Ok(()),
            result => result,
        }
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

    /// Set in the re-run of this test binary that lowers its own limit.
    const LIMITED: &str = "LOOM_TEST_SUBREAPER_FD_LIMIT";

    /// A tree larger than the caller's descriptor limit still ends whole.
    #[test]
    fn a_tree_larger_than_the_descriptor_limit_is_ended() {
        if std::env::var_os(LIMITED).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "subreaper::tests::a_tree_larger_than_the_descriptor_limit_is_ended",
                ])
                .env(LIMITED, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        let mut parent = std::process::Command::new("bash")
            .args([
                "-c",
                "for i in {1..20}; do sleep 30 & done; : >\"$1\"; wait",
                "_",
            ])
            .arg(&ready)
            .spawn()
            .unwrap();
        while !ready.exists() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let root = i32::try_from(parent.id()).unwrap();
        let children: Vec<i32> = super::below(root, &super::parent_table().unwrap());
        assert_eq!(children.len(), 20);
        let limit = libc::rlimit {
            rlim_cur: 12,
            rlim_max: 12,
        };
        // SAFETY: lowers this re-run test process's own limit.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        super::kill_tree(root, |_| false).unwrap();
        for pid in children {
            assert!(
                !crate::live_claim::pid_is_live_process(u32::try_from(pid).unwrap()),
                "{pid} survived"
            );
        }
        parent.wait().unwrap();
    }
}
