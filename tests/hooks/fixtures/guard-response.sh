#!/usr/bin/env bash
# Stub for the harness protocol assertions. The probe can run on a noexec TMPDIR.
set -eu
cat >/dev/null
decision='{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"fixture"}}'
case "$HARNESS_BASELINE_RESPONSE" in
  single) printf '%s\n' "$decision" ;;
  multiple) printf '%s\n' "$decision" "$decision" ;;
  missing-event) echo '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"fixture"}}' ;;
  error) printf '%s\n' "$decision"; exit 9 ;;
  silent) ;;
  newline) printf '\n' ;;
  *) exit 1 ;;
esac
