//! The `loom.failure_class` of a role tick that launched and then failed
//! (#10640), built at the site in [`super::run_role_with_timeout`] that
//! observed the cause and handed to the span through
//! [`crate::observability::lifecycle::note_role_failure`].
//!
//! The vocabulary is the sweep `failure_class`'s wherever the two describe
//! the same shape, because the same classifiers read the same adapter
//! output: a role tick's own region of `role-<role>.log` (from its
//! `tick_anchor` header to the next tick's header) is the counterpart of a
//! sweep's newest dispatch region.
//!
//! | Class | Observed |
//! |---|---|
//! | `launch-failed` | `Command::spawn` returned an error; no child ran |
//! | `wait-failed` | polling the child for its exit returned an error |
//! | `timeout-ceiling` | the role timeout fired and the child was terminated |
//! | `killed-by-signal` | the child was ended by a signal it did not send itself |
//! | `memory-ceiling` | a SIGKILL-shaped death (signal 9, or 137) whose scope the kernel OOM-killed, or that touched its `MemoryMax` (#16273); the peak and the limit ride the close as `loom.scope.peak_bytes` / `.limit_bytes` |
//! | `toolless-launch` | exit 0, but the native launch never offered the `loom_*` tools (#8448) |
//! | `sandbox-unavailable` | exit 0, but the runtime sandbox refused every tool call (#10003) |
//! | `hook-denied` | exit 0, but a guard hook denied every tool call (#11727) |
//! | `preflight-auth-failed` | the wrapper's auth pre-flight refused the session |
//! | `session-down`, `session-mount-stale` | a `session-exec` refusal (#10455, #10364): the account's session container was down, or did not mount the workdir |
//! | `hooks-untrusted` | a private-clone session refused the role: its guard hook could not be proven (#15397) |
//! | `preflight-mcp-failed`, `preflight-token-selection-failed`, `preflight-no-cli-start` | the sweep's pre-flight classifier: the adapter died before its CLI started |
//! | `account-pool-exhausted` | the wrapper's rotation ran out of accounts mid-run |
//! | `credential-expired`, `account-exhausted:<category>`, `session-limit`, `runtime-timeout`, `runtime-fatal`, `cwd-deleted`, `model-refusal` | the runtime adapter's own terminal verdict (`# LOOM_TERMINAL_RESULT`) |
//! | `no-usable-account`, `account-exhausted:<signature>`, `execution-error`, `self-kill:background-wait`, `exit-<code>` | the sweep's crash classifier, ending in the bare exit code |
//!
//! A non-zero exit therefore always gets a class. The explicit
//! `unclassified:after-launch` fallback is reserved for a failure no site
//! noted at all ([`crate::observability::lifecycle::UNCLASSIFIED`]).
//!
//! Every status message is a fixed template plus a code, a signal number, a
//! timeout in seconds, an `io::ErrorKind` or an adapter category. No log
//! text, argv, environment or path reaches the span.

use super::*;
use crate::observability::lifecycle::{RoleFailure, MEMORY_CEILING_CLASS};
use crate::ram_peaks::ScopeMemory;
use crate::sweep_registry::PreflightOutcome;
use crate::tokens_pool::TerminalClassification;

/// The wrapper's auth pre-flight sentinel (`failure_sentinel`'s table). The
/// sweep pre-flight table does not carry it, and without it the absence of a
/// CLI start would report the generic `preflight-no-cli-start`.
const AUTH_PREFLIGHT_SENTINEL: &str = "# AUTH_PREFLIGHT_FAILED";
/// The wrapper's mid-run rotation-exhausted sentinel (`failure_sentinel`'s
/// table), which the sweep exhaustion signatures do not match.
const ACCOUNT_POOL_EXHAUSTED_SENTINEL: &str = "# ACCOUNT_POOL_EXHAUSTED";

/// Whether a failure `class` is **deterministic** — the same launch will fail
/// the same way next tick — and so counts toward the per-workspace
/// launch-failure hold (`runtime_preference::launch_failure_hold`, #11453).
///
/// An explicit allowlist: every class not named here is transient and keeps
/// today's retry-next-tick behaviour, so a misclassification fails open to
/// the status quo. Deliberately absent:
///
/// - `sandbox-unavailable` — owned by `sandbox_hold` (#10003); never
///   double-armed.
/// - `account-exhausted:*`, `account-pool-exhausted`, `session-limit`,
///   `no-usable-account` — rate/quota, self-healing, already pool holds.
/// - `runtime-timeout`, `timeout-ceiling`, `killed-by-signal`, `wait-failed`,
///   `runtime-fatal`, `execution-error` — network, slowness, ops.
/// - `session-down`, `session-mount-stale` — own handling (#10454/#10364).
/// - `model-refusal`, `cwd-deleted`, and any other `exit-<code>`.
///
/// `memory-ceiling` (#16273) counts: the same work in the same scope hits the
/// same `MemoryMax`, so a retry next tick only burns a seat's quota into the
/// same kill. The hold skips the tap for its cooldown and then probes once.
#[must_use]
pub(crate) fn is_deterministic(class: &str) -> bool {
    matches!(
        class,
        "launch-failed"
            | "toolless-launch"
            | "hook-denied"
            | "preflight-auth-failed"
            | "credential-expired"
            | "preflight-no-cli-start"
            | "preflight-mcp-failed"
            | "preflight-token-selection-failed"
            | "exit-78"
            | "exit-126"
            | "exit-127"
            | MEMORY_CEILING_CLASS
    )
}

/// `Command::spawn` failed: no child process exists.
pub(super) fn launch_failed(error: &std::io::Error) -> RoleFailure {
    RoleFailure::new(
        "launch-failed",
        None,
        &format!("role launcher could not be spawned ({:?})", error.kind()),
    )
}

/// `try_wait` failed, so the child's exit was never observed.
pub(super) fn wait_failed(error: &std::io::Error) -> RoleFailure {
    RoleFailure::new(
        "wait-failed",
        None,
        &format!("could not poll the role child for its exit ({:?})", error.kind()),
    )
}

/// The role timeout fired and the child's process group was terminated.
pub(super) fn timed_out(timeout: Duration) -> RoleFailure {
    RoleFailure::new(
        "timeout-ceiling",
        None,
        &format!(
            "role child ran past the {} s role timeout and was terminated",
            timeout.as_secs()
        ),
    )
}

/// Exit 0 from a native launch that never offered the `loom_*` tools.
pub(super) fn toolless_launch() -> RoleFailure {
    RoleFailure::new(
        "toolless-launch",
        Some(0),
        "role child exited 0 but its native launch never offered the loom tools",
    )
}

/// Exit 0 from a session whose sandbox refused every tool call.
pub(super) fn sandbox_unavailable() -> RoleFailure {
    RoleFailure::new(
        "sandbox-unavailable",
        Some(0),
        "role child exited 0 but the runtime sandbox refused every tool call",
    )
}

/// Exit 0 from a session whose every tool call a guard hook denied (#11727).
pub(super) fn hook_denied() -> RoleFailure {
    RoleFailure::new(
        super::hook_denied::CLASS,
        Some(0),
        "role child exited 0 but a guard hook denied every tool call",
    )
}

/// A child that exited unsuccessfully, read against this tick's own section
/// of its role log (`full_log` is the whole append-only file): from its
/// `tick_anchor` header to the next tick's header, so a later tick's record
/// or sentinel classifies nothing here (#15491). An empty or absent anchor
/// keeps the whole-log fallback of `failure_sentinel::tick_region`.
/// The launch site reads the scope's memory facts first
/// ([`exited_with_memory`]); this is that, for a run with no scope.
#[cfg(test)]
pub(super) fn exited(
    status: std::process::ExitStatus,
    full_log: &str,
    tick_anchor: &str,
) -> RoleFailure {
    exited_with_memory(status, full_log, tick_anchor, None)
}

/// Whether `status` is a SIGKILL-shaped death (#16273): ended by signal 9, or
/// exited 137 — the shell's `128 + 9`, which the wrapper passes through for a
/// CLI the kernel killed and the reaper reports for a leader it saw die. The
/// only shape a scope's memory facts can explain.
#[must_use]
pub(super) fn sigkill_shaped(status: std::process::ExitStatus) -> bool {
    status.code() == Some(137) || exit_signal(status) == Some(9)
}

/// [`exited`] with the scope's memory facts at the death (#16273). A
/// SIGKILL-shaped death whose scope hit its memory ceiling
/// ([`ScopeMemory::hit_ceiling`]) is `memory-ceiling`, ahead of every rung
/// below, so a kill at the ceiling is never a bare `killed-by-signal` or
/// `exit-137`. `memory` is `None` for a run with no scope (nothing is read
/// here: the launch site reads it, and only for this shape).
pub(super) fn exited_with_memory(
    status: std::process::ExitStatus,
    full_log: &str,
    tick_anchor: &str,
    memory: Option<&ScopeMemory>,
) -> RoleFailure {
    if sigkill_shaped(status) {
        if let Some(memory) = memory.filter(|m| m.hit_ceiling()) {
            return RoleFailure::memory_ceiling(memory, status.code());
        }
    }
    let Some(code) = status.code() else {
        let message = match exit_signal(status) {
            Some(signal) => format!("role child was killed by signal {signal}"),
            None => "role child was killed by a signal".to_string(),
        };
        return RoleFailure::new("killed-by-signal", None, &message);
    };
    let section = super::super::model_resolution::role_log_section(full_log, tick_anchor);
    let adapter = section
        .and_then(sweep_registry::parse_terminal_result_in)
        .map(|result| result.category);
    let message = match adapter {
        Some(category) => format!(
            "role child exited with code {code}; runtime adapter reported {}",
            adapter_wire_name(category)
        ),
        None => format!("role child exited with code {code}"),
    };
    let region = section
        .unwrap_or_else(|| super::super::failure_sentinel::tick_region(full_log, tick_anchor));
    RoleFailure::new(classify_exit(region, adapter, code), Some(code), &message)
}

/// The class of a non-zero exit with `code`, most specific first:
///
/// 1. the wrapper's auth pre-flight sentinel;
/// 2. a `session-exec` refusal the adapter's terminal record carries
///    (`SESSION_DOWN` / `SESSION_MOUNT_STALE`): it refuses before the CLI
///    runs, so without this rung step 3's "no `# LOOM_CLI_START`" inference
///    would hide the named cause. It matches the span's
///    `loom.admission.reason`;
/// 3. the sweep pre-flight classifier (an explicit pre-flight marker, or no
///    `# LOOM_CLI_START` at all — the adapter died before its CLI ran);
/// 4. the wrapper's mid-run account-rotation exhaustion sentinel;
/// 5. the runtime adapter's own terminal category, unless it is the
///    `RECOVERABLE` catch-all (which says only "unrecognized");
/// 6. the sweep crash classifier, whose last resort is `exit-<code>`.
#[must_use]
pub(super) fn classify_exit(
    region: &str,
    adapter: Option<TerminalClassification>,
    code: i32,
) -> String {
    region_class(region, adapter, Some(code)).unwrap_or_else(|| format!("exit-{code}"))
}

/// The class of a `loom.runtime.run` whose child failed (#17686), from what
/// its close holds: [`classify_exit`] over the launch's own log `region`, so
/// the run and the `loom.role_attempt` above it name one cause. With no
/// region the code alone speaks, as `exit-<code>`; with no code only a
/// signature in the region does. `None` when neither names anything.
///
/// The run closes before the launch site reads the scope's memory facts, so a
/// kill at the memory ceiling reads `exit-137` here and `memory-ceiling` on
/// the attempt or step close.
#[must_use]
pub(crate) fn run_exit_class(region: Option<&str>, code: Option<i32>) -> Option<String> {
    let Some(region) = region else {
        return code.map(|code| format!("exit-{code}"));
    };
    let adapter = sweep_registry::parse_terminal_result_in(region).map(|result| result.category);
    region_class(region, adapter, code)
}

/// [`classify_exit`]'s ladder, for a `code` that may not have been observed.
fn region_class(
    region: &str,
    adapter: Option<TerminalClassification>,
    code: Option<i32>,
) -> Option<String> {
    if region.contains(AUTH_PREFLIGHT_SENTINEL) {
        return Some("preflight-auth-failed".to_string());
    }
    if let Some(class) = adapter.and_then(session_refusal_class) {
        return Some(class.to_string());
    }
    if let PreflightOutcome::Preflight(label) =
        sweep_registry::classify_preflight_outcome(Some(region))
    {
        return Some(label.to_string());
    }
    if region.contains(ACCOUNT_POOL_EXHAUSTED_SENTINEL) {
        return Some("account-pool-exhausted".to_string());
    }
    if let Some(class) = adapter.and_then(adapter_class) {
        return Some(class.to_string());
    }
    sweep_registry::classify_crash(region, code)
}

/// The class of a `session-exec` refusal category (#10455, #10364, #15397) —
/// the same literals as `loom.admission.reason` — or `None` for any other
/// category.
fn session_refusal_class(category: TerminalClassification) -> Option<&'static str> {
    match category {
        TerminalClassification::SessionDown => Some("session-down"),
        TerminalClassification::SessionMountStale => Some("session-mount-stale"),
        TerminalClassification::HooksUntrusted => Some("hooks-untrusted"),
        _ => None,
    }
}

/// The class a runtime adapter's terminal category names, or `None` when it
/// names nothing more specific than the exit itself.
fn adapter_class(category: TerminalClassification) -> Option<&'static str> {
    use TerminalClassification as C;
    match category {
        C::TokenExpired => Some("credential-expired"),
        C::TokenExhausted => Some("account-exhausted:token-exhausted"),
        C::ModelCreditsExhausted => Some("account-exhausted:model-credits-exhausted"),
        C::SessionLimit => Some("session-limit"),
        C::Timeout => Some("runtime-timeout"),
        C::Fatal => Some("runtime-fatal"),
        C::CwdDeleted => Some("cwd-deleted"),
        C::ModelRefusal => Some("model-refusal"),
        C::SandboxUnavailable => Some("sandbox-unavailable"),
        C::SessionDown | C::SessionMountStale | C::HooksUntrusted => {
            session_refusal_class(category)
        }
        C::Recoverable | C::Success => None,
    }
}

/// The category exactly as the adapter wrote it in its terminal record.
fn adapter_wire_name(category: TerminalClassification) -> &'static str {
    use TerminalClassification as C;
    match category {
        C::Success => "SUCCESS",
        C::TokenExpired => "TOKEN_EXPIRED",
        C::TokenExhausted => "TOKEN_EXHAUSTED",
        C::ModelCreditsExhausted => "MODEL_CREDITS_EXHAUSTED",
        C::Recoverable => "RECOVERABLE",
        C::Timeout => "TIMEOUT",
        C::Fatal => "FATAL",
        C::CwdDeleted => "CWD_DELETED",
        C::ModelRefusal => "MODEL_REFUSAL",
        C::SessionLimit => "SESSION_LIMIT",
        C::SandboxUnavailable => "SANDBOX_UNAVAILABLE",
        C::SessionDown => "SESSION_DOWN",
        C::SessionMountStale => "SESSION_MOUNT_STALE",
        C::HooksUntrusted => "HOOKS_UNTRUSTED",
    }
}

#[cfg(unix)]
fn exit_signal(status: std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_: std::process::ExitStatus) -> Option<i32> {
    None
}

#[cfg(test)]
mod tests;
