//! #10640: the class, exit code and status message a launched-then-failed
//! role tick reports on its `loom.role_attempt` span.
#![allow(clippy::unwrap_used)]

use super::*;
use crate::ram_peaks::{MemoryEvents, ScopeMemory};

const ANCHOR: &str = "2026-10-06T03:00:00.123Z";
const LATER: &str = "2026-10-06T03:05:00.123Z";
const CLI_START: &str = "# LOOM_CLI_START runtime=codex";
const GIB: u64 = 1024 * 1024 * 1024;

/// One tick's region of a role log: its header line (carrying `anchor`),
/// then `body`.
fn tick_at(anchor: &str, body: &str) -> String {
    format!("\n==== loom-daemon role_runner: {anchor} role=judge model=default ====\n{body}\n")
}

fn tick(body: &str) -> String {
    tick_at(ANCHOR, body)
}

fn terminal(category: &str, code: i32) -> String {
    format!(
        "# LOOM_TERMINAL_RESULT v=2 provider=codex account=acct-1 category={category} \
         exit_code={code} model=gpt-5"
    )
}

#[cfg(unix)]
fn exit_with(code: i32) -> std::process::ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    std::process::ExitStatus::from_raw(code << 8)
}

#[test]
fn every_classifier_rung_has_its_class() {
    let cases: Vec<(String, Option<TerminalClassification>, &str)> = vec![
        // 1. The wrapper's auth pre-flight, which never reaches the CLI.
        ("# AUTH_PREFLIGHT_FAILED".into(), None, "preflight-auth-failed"),
        // 2. The sweep's pre-flight classifier.
        ("# MCP_PREFLIGHT_FAILED".into(), None, "preflight-mcp-failed"),
        (
            "spawn-claude: Token selection failed (exit 78)".into(),
            None,
            "preflight-token-selection-failed",
        ),
        ("spawn-codex: resolving account".into(), None, "preflight-no-cli-start"),
        // 3. Mid-run rotation exhaustion.
        (format!("{CLI_START}\n# ACCOUNT_POOL_EXHAUSTED"), None, "account-pool-exhausted"),
        // 4. The adapter's own verdict.
        (
            CLI_START.into(),
            Some(TerminalClassification::TokenExpired),
            "credential-expired",
        ),
        (
            CLI_START.into(),
            Some(TerminalClassification::TokenExhausted),
            "account-exhausted:token-exhausted",
        ),
        (CLI_START.into(), Some(TerminalClassification::SessionLimit), "session-limit"),
        (CLI_START.into(), Some(TerminalClassification::Fatal), "runtime-fatal"),
        // 5. The sweep's crash classifier, ending in the bare code.
        (
            format!("{CLI_START}\nYou've hit your usage limit"),
            None,
            "account-exhausted:rate-limited",
        ),
        (format!("{CLI_START}\nExecution error"), None, "execution-error"),
        (CLI_START.into(), None, "exit-1"),
        // RECOVERABLE is the adapter classifier's catch-all for an exit it did
        // not recognize: it names nothing more specific than the code.
        (CLI_START.into(), Some(TerminalClassification::Recoverable), "exit-1"),
    ];
    for (region, adapter, expected) in cases {
        assert_eq!(classify_exit(&region, adapter, 1), expected, "{region:?} / {adapter:?}");
    }
}

/// The pre-flight rungs outrank the adapter: a record that says
/// `RECOVERABLE` after an adapter that never started its CLI is still a
/// pre-flight death.
#[test]
fn a_pre_flight_death_outranks_the_adapter_verdict() {
    assert_eq!(
        classify_exit("# AUTH_PREFLIGHT_FAILED", Some(TerminalClassification::Recoverable), 1),
        "preflight-auth-failed"
    );
    assert_eq!(
        classify_exit("no cli here", Some(TerminalClassification::TokenExpired), 1),
        "preflight-no-cli-start"
    );
}

/// The 2026-10-05 loom-worker-2 shape behind most of the issue's 849
/// failures: Codex started, exited 1 in ~380 ms, and its adapter reported the
/// `RECOVERABLE` catch-all. The span now says all three facts.
#[cfg(unix)]
#[test]
fn a_fast_codex_exit_reports_its_code_and_the_adapter_verdict() {
    let log = tick(&format!(
        "{CLI_START}\nError: something codex said\n{}",
        terminal("RECOVERABLE", 1)
    ));
    let failure = exited(exit_with(1), &log, ANCHOR);
    assert_eq!(failure.class(), "exit-1");
    assert_eq!(failure.exit_code(), Some(1));
    assert_eq!(
        failure.message(),
        "role child exited with code 1; runtime adapter reported RECOVERABLE"
    );
}

/// Only this tick's own region counts: a sentinel or terminal record from an
/// earlier tick in the append-only log classifies nothing.
#[cfg(unix)]
#[test]
fn an_earlier_ticks_markers_do_not_classify_this_one() {
    let earlier = format!(
        "==== earlier tick ====\n# AUTH_PREFLIGHT_FAILED\n{}\n",
        terminal("TOKEN_EXPIRED", 1)
    );
    let log = format!("{earlier}{}", tick(&format!("{CLI_START}\nboom")));
    let failure = exited(exit_with(2), &log, ANCHOR);
    assert_eq!(failure.class(), "exit-2");
    assert_eq!(failure.message(), "role child exited with code 2");
}

/// #15491: the terminal record is read from this tick's own section, which
/// ends at the next tick's header. A tick with no record of its own never
/// borrows the next tick's.
#[cfg(unix)]
#[test]
fn a_tick_without_a_record_does_not_read_the_next_ticks() {
    let log = format!(
        "{}{}",
        tick_at(ANCHOR, &format!("{CLI_START}\nboom")),
        tick_at(LATER, &terminal("TOKEN_EXPIRED", 1))
    );
    let failure = exited(exit_with(2), &log, ANCHOR);
    assert_eq!(failure.class(), "exit-2");
    assert_eq!(failure.message(), "role child exited with code 2");
}

/// #15491: a tick whose own record differs from the next tick's keeps its
/// own, rather than being left with none (two records fail closed) or read
/// as the next tick's.
#[cfg(unix)]
#[test]
fn a_tick_keeps_its_own_record_beside_a_different_later_one() {
    let log = format!(
        "{}{}",
        tick_at(ANCHOR, &format!("{CLI_START}\n{}", terminal("FATAL", 3))),
        tick_at(LATER, &terminal("TOKEN_EXPIRED", 1))
    );
    let failure = exited(exit_with(3), &log, ANCHOR);
    assert_eq!(failure.class(), "runtime-fatal");
    assert_eq!(
        failure.message(),
        "role child exited with code 3; runtime adapter reported FATAL"
    );
}

/// #15491: the sentinel and crash-signature reads are bounded the same way,
/// so the next tick's pre-flight sentinel never relabels this tick.
#[cfg(unix)]
#[test]
fn the_next_ticks_sentinels_do_not_classify_this_one() {
    let log = format!(
        "{}{}",
        tick_at(ANCHOR, &format!("{CLI_START}\nboom")),
        tick_at(LATER, "# AUTH_PREFLIGHT_FAILED")
    );
    let failure = exited(exit_with(2), &log, ANCHOR);
    assert_eq!(failure.class(), "exit-2");
}

/// Nothing the child wrote reaches the class or the message.
#[cfg(unix)]
#[test]
fn no_log_text_reaches_the_span() {
    let leak = "LEAK-fake-credential-SECRET --model opus HOME=/Users/someone";
    let log = tick(&format!("{CLI_START}\n{leak}\n{}", terminal("FATAL", 3)));
    let failure = exited(exit_with(3), &log, ANCHOR);
    assert_eq!(failure.class(), "runtime-fatal");
    for value in failure.attributes().values() {
        for fragment in ["LEAK", "SECRET", "--model", "HOME", "/Users"] {
            assert!(!value.contains(fragment), "{fragment} leaked into {value:?}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_signal_death_names_the_signal_and_no_exit_code() {
    use std::os::unix::process::ExitStatusExt;
    let failure = exited(std::process::ExitStatus::from_raw(9), &tick(CLI_START), ANCHOR);
    assert_eq!(failure.class(), "killed-by-signal");
    assert_eq!(failure.exit_code(), None);
    assert_eq!(failure.message(), "role child was killed by signal 9");
}

/// #16273: a SIGKILL-shaped death whose scope the kernel OOM-killed is
/// `memory-ceiling`, with the scope's peak and limit beside it — never the
/// bare `killed-by-signal` of the signal nor `exit-137` of the wrapper's
/// code. So is a 137 behind a limit the scope touched with no kill counted.
#[cfg(unix)]
#[test]
fn a_sigkill_at_the_scope_memory_ceiling_is_memory_ceiling() {
    use std::os::unix::process::ExitStatusExt;
    let oom_killed = ScopeMemory {
        peak_bytes: 8 * GIB,
        limit_bytes: Some(8 * GIB),
        events: MemoryEvents {
            max: 12,
            oom_kill: 1,
        },
    };
    let by_signal = exited_with_memory(
        std::process::ExitStatus::from_raw(9),
        &tick(CLI_START),
        ANCHOR,
        Some(&oom_killed),
    );
    assert_eq!(by_signal.class(), "memory-ceiling");
    assert_eq!(by_signal.exit_code(), None);
    assert_eq!(by_signal.scope(), Some((8 * GIB, Some(8 * GIB))));
    assert!(
        by_signal.message().ends_with(
            "agent was killed at its scope's memory ceiling (MemoryMax=8589934592, peak=8589934592 bytes)"
        ),
        "{}",
        by_signal.message()
    );
    let touched = ScopeMemory {
        events: MemoryEvents {
            max: 1,
            oom_kill: 0,
        },
        ..oom_killed
    };
    let by_code = exited_with_memory(exit_with(137), &tick(CLI_START), ANCHOR, Some(&touched));
    assert_eq!(by_code.class(), "memory-ceiling");
    assert_eq!(by_code.exit_code(), Some(137));
    // Without the scope's facts the same deaths keep their bare classes.
    assert_eq!(exited(exit_with(137), &tick(CLI_START), ANCHOR).class(), "exit-137");
    assert_eq!(
        exited_with_memory(exit_with(137), &tick(CLI_START), ANCHOR, None).class(),
        "exit-137"
    );
    // The class is deterministic: the launch-failure hold counts it (#11453).
    assert!(is_deterministic("memory-ceiling"));
    assert!(!is_deterministic("killed-by-signal"));
}

/// #16273 edge: `oom_kill = 0` with no limit touched is a plain SIGKILL, and
/// stays `killed-by-signal`; an OOM kill of something that did not end the
/// child (any other exit) classifies nothing.
#[cfg(unix)]
#[test]
fn a_plain_sigkill_and_a_survived_oom_kill_keep_their_classes() {
    use std::os::unix::process::ExitStatusExt;
    let plain = ScopeMemory {
        peak_bytes: 3 * GIB,
        limit_bytes: Some(8 * GIB),
        events: MemoryEvents::default(),
    };
    let failure = exited_with_memory(
        std::process::ExitStatus::from_raw(9),
        &tick(CLI_START),
        ANCHOR,
        Some(&plain),
    );
    assert_eq!(failure.class(), "killed-by-signal");
    assert_eq!(failure.scope(), None);
    let survived = ScopeMemory {
        events: MemoryEvents {
            max: 0,
            oom_kill: 1,
        },
        ..plain
    };
    assert_eq!(
        exited_with_memory(exit_with(1), &tick(CLI_START), ANCHOR, Some(&survived)).class(),
        "exit-1"
    );
    assert!(sigkill_shaped(std::process::ExitStatus::from_raw(9)));
    assert!(sigkill_shaped(exit_with(137)));
    assert!(!sigkill_shaped(exit_with(143)), "SIGTERM is not the OOM killer's shape");
    assert!(!sigkill_shaped(std::process::ExitStatus::from_raw(15)));
}

#[test]
fn the_launch_side_failures_have_fixed_classes() {
    let error = std::io::Error::from(std::io::ErrorKind::NotFound);
    let launch = launch_failed(&error);
    assert_eq!(launch.class(), "launch-failed");
    assert_eq!(launch.exit_code(), None);
    assert_eq!(launch.message(), "role launcher could not be spawned (NotFound)");
    assert_eq!(wait_failed(&error).class(), "wait-failed");
    let timeout = timed_out(Duration::from_secs(1800));
    assert_eq!(timeout.class(), "timeout-ceiling");
    assert_eq!(timeout.exit_code(), None);
    assert_eq!(
        timeout.message(),
        "role child ran past the 1800 s role timeout and was terminated"
    );
    assert_eq!(toolless_launch().class(), "toolless-launch");
    assert_eq!(toolless_launch().exit_code(), Some(0));
    assert_eq!(sandbox_unavailable().class(), "sandbox-unavailable");
    assert_eq!(sandbox_unavailable().exit_code(), Some(0));
}

/// Every adapter category the parser accepts has a wire name that parses
/// back to itself, so the message quotes exactly what the adapter wrote.
#[test]
fn adapter_wire_names_round_trip() {
    use TerminalClassification as C;
    for category in [
        C::Success,
        C::TokenExpired,
        C::TokenExhausted,
        C::ModelCreditsExhausted,
        C::Recoverable,
        C::Timeout,
        C::Fatal,
        C::CwdDeleted,
        C::ModelRefusal,
        C::SessionLimit,
        C::SandboxUnavailable,
        C::SessionDown,
        C::SessionMountStale,
        C::HooksUntrusted,
    ] {
        let parsed: TerminalClassification = adapter_wire_name(category).parse().unwrap();
        assert_eq!(parsed, category);
    }
}

/// #10455 / #10364: a `session-exec` refusal happens before the CLI starts,
/// so its region has no `# LOOM_CLI_START`. Its named cause must still win
/// over the "no CLI start" pre-flight inference, and agree with the span's
/// `loom.admission.reason`.
#[test]
fn a_session_refusal_outranks_the_no_cli_start_inference() {
    let region = "# LOOM_ACCOUNT name=alice";
    assert_eq!(
        classify_exit(region, Some(TerminalClassification::SessionDown), 78),
        "session-down"
    );
    assert_eq!(
        classify_exit(region, Some(TerminalClassification::SessionMountStale), 78),
        "session-mount-stale"
    );
    assert_eq!(
        classify_exit(region, Some(TerminalClassification::HooksUntrusted), 78),
        "hooks-untrusted"
    );
    // Without the refusal the same region is still a pre-flight death.
    assert_eq!(classify_exit(region, None, 78), "preflight-no-cli-start");
}

/// The mount-stale refusal is announced by `session-exec`, and the adapter
/// packages only a generic `RECOVERABLE`; the record parser applies the
/// announcement, so the span still names the refusal and quotes it.
#[cfg(unix)]
#[test]
fn an_announced_mount_stale_refusal_classifies_from_the_log() {
    let log = tick(&format!(
        "# LOOM_ACCOUNT name=alice\n# LOOM_SESSION_REFUSAL v=1 category=SESSION_MOUNT_STALE\n{}",
        terminal("RECOVERABLE", 78)
    ));
    let failure = exited(exit_with(78), &log, ANCHOR);
    let attrs = failure.attributes();
    assert_eq!(attrs["loom.failure_class"], "session-mount-stale");
    assert_eq!(attrs["loom.exit_code"], "78");
    assert_eq!(
        attrs[crate::telemetry::trace::STATUS_MESSAGE],
        "role child exited with code 78; runtime adapter reported SESSION_MOUNT_STALE"
    );
}

/// #15397: the in-container hook-trust refusal is announced by
/// `private-workspace execute` (worker side), the adapter packages only a
/// generic `RECOVERABLE` 78, and the record parser applies the announcement —
/// so the span names `hooks-untrusted` instead of a transient failure.
#[cfg(unix)]
#[test]
fn an_announced_hooks_untrusted_refusal_classifies_from_the_log() {
    let log = tick(&format!(
        "# LOOM_ACCOUNT name=alice\n# LOOM_SESSION_REFUSAL v=1 category=HOOKS_UNTRUSTED\n{}",
        terminal("RECOVERABLE", 78)
    ));
    let failure = exited(exit_with(78), &log, ANCHOR);
    let attrs = failure.attributes();
    assert_eq!(attrs["loom.failure_class"], "hooks-untrusted");
    assert_eq!(attrs["loom.exit_code"], "78");
    assert_eq!(
        attrs[crate::telemetry::trace::STATUS_MESSAGE],
        "role child exited with code 78; runtime adapter reported HOOKS_UNTRUSTED"
    );
}

/// #11453: the launch-failure hold counts only an explicit allowlist of
/// deterministic classes. Every other class this module can emit is transient
/// (fail open to today's retry-next-tick), and `sandbox-unavailable` is owned
/// by `sandbox_hold`, so it must never double-arm.
#[test]
fn only_the_allowlisted_classes_are_deterministic() {
    let deterministic = [
        "launch-failed",
        "toolless-launch",
        "hook-denied",
        "preflight-auth-failed",
        "credential-expired",
        "preflight-no-cli-start",
        "preflight-mcp-failed",
        "preflight-token-selection-failed",
        "exit-78",
        "exit-126",
        "exit-127",
    ];
    let transient = [
        "wait-failed",
        "timeout-ceiling",
        "killed-by-signal",
        "sandbox-unavailable",
        "session-down",
        "session-mount-stale",
        "account-pool-exhausted",
        "account-exhausted:token-exhausted",
        "account-exhausted:model-credits-exhausted",
        "account-exhausted:rate-limited",
        "session-limit",
        "runtime-timeout",
        "runtime-fatal",
        "cwd-deleted",
        "model-refusal",
        "no-usable-account",
        "execution-error",
        "self-kill:background-wait",
        "exit-1",
        "exit-2",
        "exit-75",
        "exit-137",
        crate::observability::lifecycle::UNCLASSIFIED,
        "",
    ];
    for class in deterministic {
        assert!(is_deterministic(class), "{class} must count toward the hold");
    }
    for class in transient {
        assert!(!is_deterministic(class), "{class} must stay transient");
    }
    // The classes the launch-side constructors build, checked through them.
    let spawn_error = std::io::Error::from(std::io::ErrorKind::ArgumentListTooLong);
    assert!(is_deterministic(launch_failed(&spawn_error).class()));
    assert!(is_deterministic(toolless_launch().class()));
    assert_eq!(hook_denied().class(), "hook-denied");
    assert_eq!(hook_denied().exit_code(), Some(0));
    assert!(is_deterministic(hook_denied().class()));
    assert!(!is_deterministic(sandbox_unavailable().class()));
    assert!(!is_deterministic(timed_out(Duration::from_secs(1)).class()));
    assert!(!is_deterministic(wait_failed(&spawn_error).class()));
    // A RECOVERABLE adapter verdict (#6201's shape) falls to `exit-<code>`.
    let recoverable = classify_exit(CLI_START, Some(TerminalClassification::Recoverable), 1);
    assert!(!is_deterministic(&recoverable), "{recoverable}");
}

/// #17686: the run span's class is the attempt's own ladder over the same
/// section, and each half of the evidence stands in for a missing other.
#[test]
fn a_run_exit_reads_its_region_then_its_code() {
    let expired = format!("{CLI_START}\n{}", terminal("TOKEN_EXPIRED", 1));
    for (region, code, want) in [
        (Some(expired.as_str()), Some(1), Some("credential-expired")),
        (Some("# AUTH_PREFLIGHT_FAILED"), Some(1), Some("preflight-auth-failed")),
        (Some(CLI_START), Some(1), Some("exit-1")),
        (None, Some(2), Some("exit-2")),
        (Some(expired.as_str()), None, Some("credential-expired")),
        (Some(CLI_START), None, None),
        (None, None, None),
    ] {
        assert_eq!(run_exit_class(region, code).as_deref(), want, "{region:?} / {code:?}");
    }
}
