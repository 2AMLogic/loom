#!/usr/bin/env bash
# guard-destructive.sh: the PreToolUse guard for Bash (#4041, #17177, #17242; ADR 0028).
#
# It runs the Rust command guard linked into loom-daemon, and nothing else:
#
#     "$LOOM_DAEMON_SELF_BIN" guard bash      (else loom-daemon on PATH)
#
# with the hook event on stdin. The binary prints nothing for allow, its
# hookSpecificOutput decision for ask and deny, and then exits 10. That exit
# code is the only proof of a decision (loom-daemon/src/guard_shadow.rs,
# DECIDED_EXIT): a build older than v0.20.192, a usage error, a panic, unreadable
# input and the binary's own deadline all exit 0 or crash. No decision is a
# DENY, never an allow, because an allow here would look exactly like a guard
# that ran and approved. LOOM_GUARD_WIRING_FAILOPEN=1 in the session's
# environment downgrades that deny to a warning, as hook-wiring.sh does for a
# missing hook (#7761).
#
# There is no bash engine. Loom's vendored guard-destructive-generic.sh and the
# Repo Skills guard it could defer to left this path in #17242, so guards.engine
# and LOOM_GUARD_ENGINE / REPO_GUARD_ENGINE select nothing: any value is
# ignored, and the same binary decides in every repository, with or without
# Repo Skills.
# requires-daemon: guard >= 0.20.192   #17242 — no bash engine: a missing or older binary never exits 10, so the call is denied and the repair named.

# Any unexpected error below must end in the deny too: an empty stdout IS the
# allow on this wire. _no_decision clears the trap before it prints.
_no_decision() {
    trap - ERR
    PROBLEM="${PROBLEM:-the dispatcher failed before it could run the guard}"
    echo "[loom] GUARD DID NOT DECIDE: $PROBLEM" >&2
    if [[ "${LOOM_GUARD_WIRING_FAILOPEN:-0}" == "1" ]]; then
        printf '{"systemMessage":"%s"}\n' "Commands are running unguarded (LOOM_GUARD_WIRING_FAILOPEN=1). The Rust command guard did not decide this call: $PROBLEM"
    else
        printf '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"%s"}}\n' \
            "BLOCKED: the Rust command guard did not decide this call: $PROBLEM. Every Bash command is denied until it does, so repair it from a terminal outside this session: update loom-daemon to v0.20.192 or later (on an installed host, .loom/scripts/cli/loom-daemon-update.sh; from the Loom source, install.sh --host --root DIR --channel NAME, with the link_root and channel recorded in .loom/install-metadata.json), then restart the session. To allow commands until then, set LOOM_GUARD_WIRING_FAILOPEN=1 in the environment that starts the session."
    fi
    exit 0
}
trap '_no_decision' ERR

# The hook event on stdin belongs to the guard. Unset first: an INPUT in the
# session's environment is not the hook event.
unset INPUT
INPUT="$(cat 2>/dev/null)" || INPUT=""

DAEMON="${LOOM_DAEMON_SELF_BIN:-loom-daemon}"
if command -v "$DAEMON" >/dev/null 2>&1; then
    RC=0
    DECISION="$(printf '%s' "$INPUT" | "$DAEMON" guard bash 2>/dev/null)" || RC=$?
    if [[ "$RC" -eq 10 ]]; then
        [[ -z "$DECISION" ]] || printf '%s\n' "$DECISION"
        exit 0
    fi
    PROBLEM="loom-daemon guard bash exited $RC without a decision (a binary older than v0.20.192, a crash, unreadable input, or its own deadline)"
else
    PROBLEM="the loom-daemon binary ($DAEMON) is not installed or not on PATH"
fi
_no_decision
