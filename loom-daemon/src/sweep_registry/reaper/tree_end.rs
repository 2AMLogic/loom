//! Ending a step's whole process tree on a hard escalation (#17984).
//!
//! A step's leader is its supervisor: it cannot catch SIGKILL, and what it
//! owns outside the process group would be handed to the user manager.

use super::*;

/// End everything under the leader of group `pgid`, and the leader, before
/// the group is SIGKILLed. False only when the leader was left running
/// because its tree could not be ended.
pub(super) fn end_leader_tree(pid: u32, pgid: u32) -> bool {
    #[cfg(target_os = "linux")]
    if let Ok(leader) = i32::try_from(pid) {
        // SAFETY: getpgid only reads a process group. A pid that no longer
        // leads the recorded group is not the leader.
        let leads = u32::try_from(unsafe { libc::getpgid(leader) }) == Ok(pgid);
        if pid == pgid && leads && pid != std::process::id() {
            return kill_step_tree(leader) || !crate::subreaper::still_running(leader);
        }
    }
    let _ = (pid, pgid);
    true
}

/// The leader's tree, the shared `sccache` server aside.
#[cfg(target_os = "linux")]
fn kill_step_tree(leader: i32) -> bool {
    crate::subreaper::kill_tree(leader, |pid| {
        std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|environ| {
            environ
                .split(|byte| *byte == 0)
                .any(|entry| entry.starts_with(b"SCCACHE_START_SERVER="))
        })
    })
}

/// Single-PID delivery, for a sweep with no usable process group. On Linux
/// the pid may be a step supervisor, so SIGKILL takes its whole tree and
/// returns once it has ended. A TERM the supervisor forwards itself.
pub(super) fn signal_sweep_pid(pid: u32, sig: i32) -> bool {
    #[cfg(target_os = "linux")]
    if sig == libc::SIGKILL {
        return i32::try_from(pid).is_ok_and(kill_step_tree);
    }
    send_signal(pid, sig)
}

impl SweepRegistry {
    /// After a failed SIGKILL: true if the leader is still running, so the
    /// sweep stays `Running` with its claim and the reaper tries again.
    pub(super) fn keep_unfinished_cancel(&mut self, sweep_id: &str, pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        if pid != std::process::id()
            && i32::try_from(pid).is_ok_and(|pid| pid > 1 && crate::subreaper::still_running(pid))
        {
            log::error!(
                "cancel_sweep: the process tree of sweep {sweep_id} (pid {pid}) has not ended; \
                 keeping its claim for a retry (#17984)"
            );
            self.unfinished_cancels.insert(sweep_id.to_string());
            return true;
        }
        let _ = (sweep_id, pid);
        false
    }

    /// Finish the cancellations whose process tree had not ended.
    pub(super) fn retry_unfinished_cancels(&mut self) {
        for sweep_id in std::mem::take(&mut self.unfinished_cancels) {
            let Some(info) = self.entries.get(&sweep_id) else {
                continue;
            };
            if matches!(info.state, SweepState::Running) {
                let (pid, kind, started_at) = (info.pid, info.kind.clone(), info.started_at);
                self.finish_cancel(&sweep_id, pid, &kind, started_at, false);
            }
        }
    }
}
