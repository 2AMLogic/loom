//! The watched process of a loop `start` was given no `--watch-pid` for: the
//! Rust twin of the shared pid-liveness block `sweep-lease-renew.sh` and
//! `sweep-run-registry.sh` carry (#4691, #7825). That block stays byte-
//! identical in the two scripts (their suites diff it); this is its port,
//! not a third copy.

use super::super::lease_ensure::session::parse_ps_ppid_comm;
use super::super::lease_renewer::process_argv;

/// Maximum ancestor hops the walk takes, as the shell's `depth < 8`.
const MAX_HOPS: u8 = 8;

fn base_of(comm: &str) -> String {
    let base = comm.rsplit('/').next().unwrap_or(comm);
    base.strip_prefix('-').unwrap_or(base).to_string()
}

/// `/proc/<pid>/stat` on Linux (`comm` may hold spaces and parentheses, so
/// everything through the LAST `)` is stripped first; the parent is the
/// second field after it), `ps -o ppid=,comm=` elsewhere.
fn proc_info(pid: u32) -> Option<(u32, String)> {
    #[cfg(target_os = "linux")]
    if let Some(info) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| linux_stat(&stat))
    {
        return Some(info);
    }
    let out = std::process::Command::new("ps")
        .args(["-o", "ppid=,comm=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_ps_ppid_comm(&String::from_utf8_lossy(&out.stdout)).map(|i| (i.ppid, i.comm))
}

/// `(ppid, comm)` out of a Linux `/proc/<pid>/stat` line: `comm` may hold
/// spaces and parentheses, so everything through the LAST `)` is stripped
/// first; the parent is the second field after it.
#[cfg(target_os = "linux")]
fn linux_stat(stat: &str) -> Option<(u32, String)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = stat[open + 1..close].to_string();
    let ppid = stat[close + 1..].split_whitespace().nth(1)?.parse().ok()?;
    Some((ppid, comm))
}

/// Is `pid` a one-shot `<shell> -c …` wrapper? An agent harness spawns a fresh
/// shell per tool call and reaps it the moment the call returns, so it is
/// never a liveness handle for work that spans many calls; the `-c` flag, not
/// merely "is a shell", is the discriminator.
pub(super) fn is_oneshot_shell(pid: u32) -> bool {
    let Some((_, comm)) = proc_info(pid) else {
        return false;
    };
    if !matches!(
        base_of(&comm).as_str(),
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "ksh93" | "mksh"
    ) {
        return false;
    }
    // argv[1] carries the flags; `-c`, `-lc`, `-ec` … all mean "run this string".
    process_argv(pid)
        .and_then(|argv| argv.into_iter().nth(1))
        .is_some_and(|a1| a1.starts_with('-') && a1.contains('c'))
}

/// Is `pid` a session or service supervisor that must never serve as a
/// liveness handle for work? A denylist, not an allowlist: it only names the
/// handful of processes known to outlive all work, and anything unrecognised
/// keeps the ordinary behaviour (#7825).
pub(super) fn is_supervisor_process(pid: u32) -> bool {
    if pid <= 1 {
        return true;
    }
    let Some((_, comm)) = proc_info(pid) else {
        return false;
    };
    let base = base_of(&comm);
    matches!(
        base.as_str(),
        "init"
            | "systemd"
            | "launchd"
            | "upstart"
            | "screen"
            | "sshd"
            | "login"
            | "getty"
            | "supervisord"
            | "s6-svscan"
            | "runsvdir"
            | "runsv"
            | "tini"
            | "docker-init"
            | "dumb-init"
            | "cron"
            | "crond"
            | "atd"
    ) || base.starts_with("tmux")
}

/// This process's parent: the shell's `$PPID`.
pub(super) fn parent_pid() -> u32 {
    proc_info(std::process::id()).map_or_else(std::process::id, |(ppid, _)| ppid)
}

/// The pid to watch for a `start` that named none: walk up from `parent`
/// past every one-shot shell wrapper to the first ancestor that outlives a
/// single tool call, never ascending into a supervisor and never handing one
/// back. When no valid work-liveness handle exists the honest answer is this
/// process's own pid: a caller that watches it stops within one tick and
/// lets the lease age out.
pub(super) fn resolve_liveness_pid(parent: u32) -> u32 {
    let self_pid = std::process::id();
    let mut pid = parent;
    let mut depth = 0_u8;
    while depth < MAX_HOPS {
        if !is_oneshot_shell(pid) {
            break;
        }
        // Stop at an unreadable parent, or at pid 1 (init is not a sweep owner).
        let Some((ppid, _)) = proc_info(pid).filter(|(ppid, _)| *ppid > 1) else {
            break;
        };
        if is_supervisor_process(ppid) {
            break;
        }
        pid = ppid;
        depth += 1;
    }
    if is_supervisor_process(pid) {
        return self_pid;
    }
    pid
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_login_shell_keeps_its_basename_and_the_denylist_names_supervisors_only() {
        assert_eq!(base_of("-zsh"), "zsh");
        assert_eq!(base_of("/usr/bin/bash"), "bash");
        assert!(is_supervisor_process(1));
        assert!(is_supervisor_process(0));
        assert!(!is_supervisor_process(std::process::id()));
        assert!(proc_info(std::process::id()).is_some_and(|(ppid, _)| ppid >= 1));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stat_line_with_parens_in_the_comm_is_split_at_the_last_one() {
        assert_eq!(linux_stat("42 (a (b) c) S 7 1 0 0"), Some((7, "a (b) c".to_string())));
        assert_eq!(linux_stat("42 (bash) S 1"), Some((1, "bash".to_string())));
        assert_eq!(linux_stat("42 (bash"), None);
    }

    #[test]
    fn the_walk_starts_at_the_parent_it_was_given() {
        // This test binary is no `-c` shell, so the walk stops at once.
        assert_eq!(resolve_liveness_pid(std::process::id()), std::process::id());
    }
}
