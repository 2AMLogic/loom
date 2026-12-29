#!/usr/bin/env bash
# Test suite for the guard-destructive.sh DISPATCHER (#17242, #17941).
#
# Usage: ./tests/hooks/test-guard-destructive-dispatcher.sh
#
# The dispatcher runs the Rust command guard (`loom-daemon guard bash`) and
# nothing else. Only exit 10 is a decision; anything else (a missing binary, a
# build older than v0.20.192, a crash, a usage error, the binary's own
# deadline) is a deny, never an allow. No bash engine exists, a Repo Skills
# guard is never consulted, and guards.engine / LOOM_GUARD_ENGINE /
# REPO_GUARD_ENGINE select nothing.
#
# Every case runs through a stub daemon, so the suite is hermetic; the real
# binary's own contract is pinned in loom-daemon/tests/guard_shadow_hook.rs
# and its end-to-end path in loom-daemon/tests/guard_dispatcher_telemetry.rs.
# Exit 0 = all pass, 1 = failures.

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
DISPATCHER_SRC="$REPO_ROOT/defaults/hooks/guard-destructive.sh"

RED='\033[0;31m'
GREEN='\033[0;32m'
NC='\033[0m'
PASS=0
FAIL=0

check() {
  local desc="$1" expected="$2" actual="$3"
  if [[ "$expected" == "$actual" ]]; then
    echo -e "  ${GREEN}PASS${NC}: $desc"
    PASS=$((PASS + 1))
  else
    echo -e "  ${RED}FAIL${NC}: $desc (expected '$expected', got '$actual')"
    FAIL=$((FAIL + 1))
  fi
}

# A dangerous payload assembled so no literal appears in this file.
DANGER="rm -r""f /"

# A throwaway checkout with only the dispatcher installed. A Repo Skills
# guard that would deny every call and announce itself sits where the
# pre-#17242 dispatcher looked for one: it must never run.
ENGINE_RUNS="$(mktemp)"
export ENGINE_RUNS
trap 'rm -f "$ENGINE_RUNS"' EXIT

make_repo() { # [with-repo-skills]
  local repo
  repo="$(mktemp -d)"
  mkdir -p "$repo/.loom/hooks"
  cp "$DISPATCHER_SRC" "$repo/.loom/hooks/guard-destructive.sh"
  chmod +x "$repo/.loom/hooks/guard-destructive.sh"
  if [[ "${1:-}" == skills ]]; then
    mkdir -p "$repo/.claude/skills/repo/hooks"
    cat > "$repo/.claude/skills/repo/hooks/guard-destructive.sh" <<'STUB'
#!/usr/bin/env bash
# repo#29  worktree-write-confinement  --comment|--search  --arg|--argjson
# gh-comment-body-literal-at
echo repo-skills >> "$ENGINE_RUNS"
printf '%s\n' '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"repo-skills-stub"}}'
STUB
    chmod +x "$repo/.claude/skills/repo/hooks/guard-destructive.sh"
  fi
  printf '%s' "$repo"
}

# <shell body>: reads stdin first, as the real binary does.
stub_daemon() { # <repo> <body>
  printf '#!/usr/bin/env bash\ncat >/dev/null\n%s\n' "$2" > "$1/loom-daemon"
  chmod +x "$1/loom-daemon"
}

# Run the dispatcher in $1 on $2 with the stub daemon; print stdout.
run_dispatcher() {
  local repo="$1" cmd="$2"
  : > "$ENGINE_RUNS"
  printf '{"tool_input":{"command":"%s"},"cwd":"%s"}\n' "$cmd" "$repo" \
    | env -u LOOM_GUARD_ENGINE -u REPO_GUARD_ENGINE -u INPUT -u LOOM_GUARD_WIRING_FAILOPEN \
        LOOM_PROJECT_ROOT="$repo" LOOM_DAEMON_SELF_BIN="$repo/loom-daemon" \
        bash "$repo/.loom/hooks/guard-destructive.sh" 2>/dev/null
}

# [<VAR=value> ...]: as run_dispatcher, with the daemon replaced by $1.
run_with_daemon() {
  local repo daemon cmd
  repo="$1"; daemon="$2"; cmd="$3"
  shift 3
  : > "$ENGINE_RUNS"
  printf '{"tool_input":{"command":"%s"},"cwd":"%s"}\n' "$cmd" "$repo" \
    | env -u LOOM_GUARD_ENGINE -u REPO_GUARD_ENGINE -u INPUT -u LOOM_GUARD_WIRING_FAILOPEN \
        LOOM_PROJECT_ROOT="$repo" LOOM_DAEMON_SELF_BIN="$daemon" "$@" \
        bash "$repo/.loom/hooks/guard-destructive.sh" 2>/dev/null
}

decision_of() { # <stdout>
  jq -rs 'if length == 1 then .[0].hookSpecificOutput | "\(.hookEventName) \(.permissionDecision)" else "\(length) documents" end' <<<"$1" 2>/dev/null
}

# check_undecided <label> <stdout>: ONE valid PreToolUse deny naming the
# problem, the repair and the environment-only way out.
check_undecided() {
  local label="$1" out="$2" reason want
  check "$label: one valid PreToolUse deny on stdout" "PreToolUse deny" "$(decision_of "$out")"
  reason="$(jq -r '.hookSpecificOutput.permissionDecisionReason' <<<"$out" 2>/dev/null)"
  for want in "did not decide" "loom-daemon-update.sh" "v0.20.192" "LOOM_GUARD_WIRING_FAILOPEN=1"; do
    check "$label: the reason names '$want'" "yes" "$([[ "$reason" == *"$want"* ]] && echo yes || echo no)"
  done
}

echo "Case 1: a deciding daemon's verdict is the dispatcher's verdict"
REPO="$(make_repo skills)"
stub_daemon "$REPO" 'exit 10'
check "exit 10 and no output is an allow" "" "$(run_dispatcher "$REPO" "$DANGER")"
stub_daemon "$REPO" "printf '%s\\n' '{\"hookSpecificOutput\":{\"hookEventName\":\"PreToolUse\",\"permissionDecision\":\"deny\",\"permissionDecisionReason\":\"BLOCKED by loom-guard rule catastrophic:rm-root (deny): rm of the filesystem root.\"}}'; exit 10"
OUT="$(run_dispatcher "$REPO" "$DANGER")"
check "a deny passes through unchanged" "PreToolUse deny" "$(decision_of "$OUT")"
check "the deny reason passes through unchanged" "yes" "$([[ "$OUT" == *"rule catastrophic:rm-root"* ]] && echo yes || echo no)"
check "the Repo Skills guard never runs" "" "$(cat "$ENGINE_RUNS")"
rm -rf "$REPO"

echo "Case 2: a repo without Repo Skills decides the same"
REPO="$(make_repo)"
stub_daemon "$REPO" 'exit 10'
check "allow without Repo Skills" "" "$(run_dispatcher "$REPO" "ls -la")"
stub_daemon "$REPO" 'exit 0'
check_undecided "without Repo Skills, an older binary or its deadline" "$(run_dispatcher "$REPO" "$DANGER")"
stub_daemon "$REPO" 'kill -KILL $$'
check_undecided "without Repo Skills, a crash" "$(run_dispatcher "$REPO" "$DANGER")"
check_undecided "without Repo Skills, a missing binary" "$(run_with_daemon "$REPO" "$REPO/absent" "$DANGER")"
rm -rf "$REPO"

echo "Case 3: a daemon that does not decide is a deny, never an allow (#17242)"
REPO="$(make_repo skills)"
stub_daemon "$REPO" 'exit 0'
OUT="$(run_dispatcher "$REPO" "ls -la")"; RC=$?
check_undecided "exit 0 (an older binary, or its deadline)" "$OUT"
check "undecided: exit 0" "0" "$RC"
check "undecided: stderr names the problem" "yes" "$([[ "$(printf '{"tool_input":{"command":"ls"},"cwd":"%s"}' "$REPO" | LOOM_DAEMON_SELF_BIN="$REPO/loom-daemon" bash "$REPO/.loom/hooks/guard-destructive.sh" 2>&1 >/dev/null)" == *"GUARD DID NOT DECIDE"* ]] && echo yes || echo no)"
stub_daemon "$REPO" 'echo RUST; exit 0'
check_undecided "output without exit 10 is discarded" "$(run_dispatcher "$REPO" "$DANGER")"
stub_daemon "$REPO" 'exit 2'
check_undecided "a usage error" "$(run_dispatcher "$REPO" "$DANGER")"
stub_daemon "$REPO" 'kill -KILL $$'
check_undecided "a crash" "$(run_dispatcher "$REPO" "$DANGER")"
stub_daemon "$REPO" 'exit 10'
check_undecided "a missing binary" "$(run_with_daemon "$REPO" "$REPO/absent" "$DANGER")"
# bash itself must stay reachable for the test to run; loom-daemon is not in
# the system directories.
check_undecided "no self binary and nothing on PATH" "$(run_with_daemon "$REPO" "" "$DANGER" PATH=/usr/bin:/bin)"
check "undecided: the Repo Skills guard still never runs" "" "$(cat "$ENGINE_RUNS")"
check "undecided: an INPUT in the environment is not the hook event" "PreToolUse deny" \
  "$(decision_of "$(run_with_daemon "$REPO" "$REPO/absent" "$DANGER" INPUT='{}')")"
rm -rf "$REPO"

echo "Case 4: the environment-only way out, as for a missing hook (#7761)"
REPO="$(make_repo)"
stub_daemon "$REPO" 'exit 0'
OUT="$(run_with_daemon "$REPO" "$REPO/loom-daemon" "$DANGER" LOOM_GUARD_WIRING_FAILOPEN=1)"
check "LOOM_GUARD_WIRING_FAILOPEN=1: allowed, with one warning on stdout" "null yes" \
  "$(jq -r '"\(.hookSpecificOutput.permissionDecision) \(if (.systemMessage | contains("unguarded")) then "yes" else "no" end)"' <<<"$OUT" 2>/dev/null)"
rm -rf "$REPO"

echo "Case 5: guards.engine and the two environment names select nothing"
REPO="$(make_repo skills)"
stub_daemon "$REPO" 'exit 10'
for env in LOOM_GUARD_ENGINE=bash REPO_GUARD_ENGINE=bash REPO_GUARD_ENGINE=shadow \
           LOOM_GUARD_ENGINE=off LOOM_GUARD_ENGINE=rust REPO_GUARD_ENGINE=rust; do
  check "$env: the daemon still decides" "" "$(run_with_daemon "$REPO" "$REPO/loom-daemon" "$DANGER" "$env")"
done
mkdir -p "$REPO/.loom-project"
printf '%s' '{"guards":{"engine":"bash","genericGuard":"vendored"}}' > "$REPO/.loom/config.json"
printf '%s' '{"guards":{"engine":"bash"}}' > "$REPO/.loom-project/project.json"
check "guards.engine bash in both config tiers: the daemon still decides" "" "$(run_dispatcher "$REPO" "$DANGER")"
stub_daemon "$REPO" 'exit 0'
check_undecided "guards.engine bash with an undecided daemon: a deny, not the Repo Skills guard" "$(run_dispatcher "$REPO" "$DANGER")"
check "the Repo Skills guard never ran in this case" "" "$(cat "$ENGINE_RUNS")"
rm -rf "$REPO"

echo "Case 6: no bash engine ships, and the dispatcher consults no guard file"
check "no vendored engine beside the dispatcher" "" "$(ls "$REPO_ROOT/defaults/hooks/guard-destructive-generic.sh" 2>/dev/null)"
check "no vendored engine in the installed mirror" "" "$(ls "$REPO_ROOT/.loom/hooks/guard-destructive-generic.sh" 2>/dev/null)"
check "the installed mirror matches defaults/" "" "$(diff -q "$DISPATCHER_SRC" "$REPO_ROOT/.loom/hooks/guard-destructive.sh" 2>&1)"
check "the dispatcher names no Repo Skills path" "no" "$(grep -q 'skills/repo' "$DISPATCHER_SRC" && echo yes || echo no)"
check "the dispatcher runs exactly one engine: the daemon's guard bash" "1" "$(grep -c '"\$DAEMON" guard bash' "$DISPATCHER_SRC")"

echo ""
echo "========================================="
echo -e "Results: ${PASS} passed, ${FAIL} failed"
echo "========================================="
[[ "$FAIL" -eq 0 ]] || exit 1
