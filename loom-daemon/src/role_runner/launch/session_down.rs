//! A Codex tick refused because its account's session container was not
//! running (#10455).
//!
//! `loom-daemon session-exec host` refuses such a dispatch with exit 78 and
//! announces `SESSION_DOWN` (`session_exec::refusal`); the terminal-record
//! parser applies that to the adapter script's generic record. Without a
//! distinct outcome that failure reads as a bare `RECOVERABLE`/78 config
//! error, indistinguishable from a real fault in the (repo, role). This module turns the tick's own terminal
//! record into a failure reason with a stable [`REASON_PREFIX`], which
//! `observability::lifecycle::admission_attributes` projects to a distinct
//! `loom.admission.reason = "session-down"` on the `loom.role_attempt` span so
//! the role-failure watch can group by cause. The account records no hold:
//! see `TerminalClassification::SessionDown`.

use crate::tokens_pool::health::TerminalClassification;

use crate::role_tick_telemetry::SESSION_DOWN_REASON_PREFIX as REASON_PREFIX;

/// The failure reason for the tick whose header carries `tick_anchor`, when
/// its own terminal record says the session container was down.
pub(super) fn reason_in(contents: &str, tick_anchor: &str) -> Option<String> {
    if tick_anchor.is_empty() {
        return None;
    }
    let region = super::super::model_resolution::role_log_section(contents, tick_anchor)?;
    let result = crate::sweep_registry::parse_terminal_result_in(region)?;
    (result.category == TerminalClassification::SessionDown).then(|| {
        format!(
            "{REASON_PREFIX}: the Codex session container for account {} was not running \
             (#10455)",
            result.account
        )
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::role_tick_telemetry::{
        is_session_down_reason as is_session_down, session_refusal_account,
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

    #[test]
    fn a_session_down_record_gets_the_distinct_reason() {
        let log = tick(ANCHOR, &record("agent-1", "SESSION_DOWN"));
        let reason = reason_in(&log, ANCHOR).unwrap();
        assert!(is_session_down(&reason));
        assert_eq!(session_refusal_account(&reason), Some("agent-1"), "{reason}");
    }

    #[test]
    fn a_refusal_announced_by_session_exec_relabels_the_scripts_generic_record() {
        // What the tick log holds since the mapping moved out of the shell:
        // `session-exec host` announces the cause, the script reports 78.
        let log = tick(
            ANCHOR,
            &format!(
                "# LOOM_SESSION_REFUSAL v=1 category=SESSION_DOWN\nsession-exec: Session \
                 container 'loom-codex-session-agent-1' is not running.\n{}",
                record("agent-1", "RECOVERABLE")
            ),
        );
        let reason = reason_in(&log, ANCHOR).unwrap();
        assert!(is_session_down(&reason) && reason.contains("agent-1"));
    }

    #[test]
    fn a_recoverable_record_does_not() {
        let log = tick(ANCHOR, &record("agent-1", "RECOVERABLE"));
        assert!(reason_in(&log, ANCHOR).is_none());
        assert!(reason_in("", ANCHOR).is_none());
    }

    /// #15491: the read stops at the next tick's header. A tick with no
    /// terminal record of its own never borrows the next tick's.
    #[test]
    fn a_tick_without_a_record_does_not_read_the_next_ticks() {
        let log = format!(
            "{}{}",
            tick(ANCHOR, "the agent did some work and exited 78\n"),
            tick(LATER, &record("agent-2", "SESSION_DOWN"))
        );
        assert!(reason_in(&log, ANCHOR).is_none());
    }

    /// #15491: a tick whose own record differs from the next tick's keeps its
    /// own — neither relabelled by the next tick's `SESSION_DOWN` nor made
    /// ambiguous by it.
    #[test]
    fn a_tick_keeps_its_own_record_beside_a_different_later_one() {
        let later = tick(LATER, &record("agent-2", "SESSION_DOWN"));
        let recoverable = format!("{}{later}", tick(ANCHOR, &record("agent-1", "RECOVERABLE")));
        assert!(reason_in(&recoverable, ANCHOR).is_none());

        let own = format!("{}{later}", tick(ANCHOR, &record("agent-1", "SESSION_DOWN")));
        let reason = reason_in(&own, ANCHOR).unwrap();
        assert_eq!(session_refusal_account(&reason), Some("agent-1"), "{reason}");
    }
}
