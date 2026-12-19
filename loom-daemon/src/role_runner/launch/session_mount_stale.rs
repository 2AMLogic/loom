//! A Codex tick refused because its account's session container did not
//! mount the tick's working directory (#10364).
//!
//! A host-mode session container bind-mounts each registered repository
//! separately, and that set is fixed when the container is created. A repo
//! registered afterwards is not inside it, so `docker exec --workdir <repo>`
//! fails with `chdir to cwd … no such file or directory`. `session-exec host`
//! now checks the mounts before exec, refuses with exit 78 and announces the
//! cause, which the terminal-record parser applies as
//! `category=SESSION_MOUNT_STALE` (`session_exec::refusal`). This
//! module turns the tick's own terminal record into a failure reason with a stable
//! [`REASON_PREFIX`], which `observability::lifecycle::admission_attributes`
//! projects to `loom.admission.reason = "session-mount-stale"`. The account
//! records no hold: see `TerminalClassification::SessionMountStale`.

use crate::tokens_pool::health::TerminalClassification;

use crate::role_tick_telemetry::SESSION_MOUNT_STALE_REASON_PREFIX as REASON_PREFIX;

/// The failure reason for the tick whose header carries `tick_anchor`, when
/// its own terminal record says the session container lacked the mount.
pub(super) fn reason_in(contents: &str, tick_anchor: &str) -> Option<String> {
    if tick_anchor.is_empty() {
        return None;
    }
    let region = super::super::model_resolution::role_log_section(contents, tick_anchor)?;
    let result = crate::sweep_registry::parse_terminal_result_in(region)?;
    (result.category == TerminalClassification::SessionMountStale).then(|| {
        format!(
            "{REASON_PREFIX}: the Codex session container for account {} does not mount this \
             repository; when the session reconciler is enabled it recreates the container once \
             idle, otherwise run `loom-daemon accounts session stop` then `session start` for \
             that account (#10364)",
            result.account
        )
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::role_tick_telemetry::{
        is_session_down_reason, is_session_mount_stale_reason, session_refusal_account,
    };

    const ANCHOR: &str = "2026-10-02T21:04:42.924756Z";
    const LATER: &str = "2026-10-02T21:05:42.924756Z";

    /// One tick's region of a role log: its header line (carrying `anchor`),
    /// then `body`.
    fn tick(anchor: &str, body: &str) -> String {
        format!("\n==== loom-daemon role_runner: {anchor} role=judge model=default ====\n{body}")
    }

    fn record(account: &str, category: &str) -> String {
        format!(
            "# LOOM_TERMINAL_RESULT v=2 provider=codex account={account} category={category} \
             exit_code=78 model=none\n"
        )
    }

    fn log(category: &str) -> String {
        tick(ANCHOR, &record("agent-3", category))
    }

    #[test]
    fn a_mount_stale_record_gets_the_distinct_reason() {
        let reason = reason_in(&log("SESSION_MOUNT_STALE"), ANCHOR).unwrap();
        assert!(is_session_mount_stale_reason(&reason), "{reason}");
        assert!(!is_session_down_reason(&reason), "{reason}");
        assert_eq!(session_refusal_account(&reason), Some("agent-3"), "{reason}");
    }

    #[test]
    fn session_down_and_recoverable_records_do_not() {
        assert!(reason_in(&log("SESSION_DOWN"), ANCHOR).is_none());
        assert!(reason_in(&log("RECOVERABLE"), ANCHOR).is_none());
        assert!(reason_in("", ANCHOR).is_none());
        assert!(reason_in(&log("SESSION_MOUNT_STALE"), "").is_none());
    }

    /// #15491: the read stops at the next tick's header. A tick with no
    /// terminal record of its own never borrows the next tick's.
    #[test]
    fn a_tick_without_a_record_does_not_read_the_next_ticks() {
        let contents = format!(
            "{}{}",
            tick(ANCHOR, "the agent did some work and exited 78\n"),
            tick(LATER, &record("agent-4", "SESSION_MOUNT_STALE"))
        );
        assert!(reason_in(&contents, ANCHOR).is_none());
    }

    /// #15491: a tick whose own record differs from the next tick's keeps its
    /// own — neither relabelled by the next tick's `SESSION_MOUNT_STALE` nor
    /// made ambiguous by it.
    #[test]
    fn a_tick_keeps_its_own_record_beside_a_different_later_one() {
        let later = tick(LATER, &record("agent-4", "SESSION_MOUNT_STALE"));
        let session_down = format!("{}{later}", tick(ANCHOR, &record("agent-3", "SESSION_DOWN")));
        assert!(reason_in(&session_down, ANCHOR).is_none());

        let own = format!("{}{later}", tick(ANCHOR, &record("agent-3", "SESSION_MOUNT_STALE")));
        let reason = reason_in(&own, ANCHOR).unwrap();
        assert_eq!(session_refusal_account(&reason), Some("agent-3"), "{reason}");
    }
}
