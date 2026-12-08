#!/usr/bin/env bash
# test-spawn-freehand.sh — Contract & security tests for spawn-freehand.sh,
# guard-freehand-bridge.sh, and LOOM_PROMPT_PROFILE=minimal (#17331).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
SPAWN="$REPO_ROOT/defaults/scripts/spawn-freehand.sh"
BRIDGE="$REPO_ROOT/defaults/hooks/guard-freehand-bridge.sh"
EXPANDER="$REPO_ROOT/defaults/scripts/lib/expand-role-prompt.sh"

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/test-freehand-XXXXXX")"
trap 'rm -rf "$TMP_ROOT"' EXIT

PASS=0
FAIL=0
assert_eq() {
    local label="$1" got="$2" want="$3"
    if [[ "$got" == "$want" ]]; then
        PASS=$((PASS + 1))
        printf '  PASS: %s\n' "$label"
    else
        FAIL=$((FAIL + 1))
        printf '  FAIL: %s (got=%q, want=%q)\n' "$label" "$got" "$want" >&2
    fi
}

assert_contains() {
    local label="$1" haystack="$2" needle="$3"
    if [[ "$haystack" == *"$needle"* ]]; then
        PASS=$((PASS + 1))
        printf '  PASS: %s\n' "$label"
    else
        FAIL=$((FAIL + 1))
        printf '  FAIL: %s (missing %q)\n' "$label" "$needle" >&2
    fi
}

echo "=== 1. Minimal role prompt expansion (LOOM_PROMPT_PROFILE=minimal vs stock) ==="
# shellcheck source=../lib/expand-role-prompt.sh
source "$EXPANDER"
MIN_BUILDER="$(LOOM_PROMPT_PROFILE=minimal loom_expand_role_prompt "/loom:builder 42" "$REPO_ROOT")"
STOCK_BUILDER="$(LOOM_PROMPT_PROFILE=stock loom_expand_role_prompt "/loom:builder 42" "$REPO_ROOT")"
assert_contains "minimal builder expands target argument" "$MIN_BUILDER" "Target: \`42\`"
if (( ${#MIN_BUILDER} < 3000 && ${#STOCK_BUILDER} > 30000 )); then
    PASS=$((PASS + 1))
    printf '  PASS: minimal builder is %d B vs stock %d B (>10x smaller)\n' "${#MIN_BUILDER}" "${#STOCK_BUILDER}"
else
    FAIL=$((FAIL + 1))
    printf '  FAIL: unexpected sizes minimal=%d stock=%d\n' "${#MIN_BUILDER}" "${#STOCK_BUILDER}" >&2
fi

echo "=== 2. guard-freehand-bridge.sh fail-closed & policy checks ==="
set +e
echo "" | bash "$BRIDGE" --project-root "$REPO_ROOT" 2>"$TMP_ROOT/empty.err"
rc_empty=$?
printf '{"event":"wrong","command":"ls"}\n' | bash "$BRIDGE" --project-root "$REPO_ROOT" 2>"$TMP_ROOT/wrong.err"
rc_wrong=$?
printf '{"event":"pre_bash","session":"s1","cwd":"%s","command":"gh pr merge 123"}\n' "$REPO_ROOT" \
    | bash "$BRIDGE" --project-root "$REPO_ROOT" 2>"$TMP_ROOT/merge.err"
rc_merge=$?
printf '{"event":"pre_bash","session":"s1","cwd":"%s","command":"git status"}\n' "$REPO_ROOT" \
    | bash "$BRIDGE" --project-root "$REPO_ROOT" 2>"$TMP_ROOT/safe.err"
rc_safe=$?
set -e
assert_eq "empty payload fails closed (exit 1)" "$rc_empty" "1"
assert_eq "wrong event fails closed (exit 1)" "$rc_wrong" "1"
assert_eq "gh pr merge blocked by guard-loom-workflow" "$rc_merge" "1"
assert_eq "git status allowed (exit 0)" "$rc_safe" "0"

echo "=== 3. spawn-freehand.sh mock CLI: fail-closed JSON status + config overlay ==="
MOCK_BIN="$TMP_ROOT/mock-freehand"
cat >"$MOCK_BIN" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
PROMPT_IN="$(cat)"
if [[ "${MOCK_MODE:-ok}" == "soft_error" ]]; then
    # Simulates freehand 0.1.3 exiting 0 even when status=="error"
    printf '{"type":"session","schema":1,"id":"s1","path":"/tmp/s1","version":"0.1.3","resumed":false}\n'
    printf '{"type":"result","status":"error","summary":"HTTP 429 limit exhausted","model":"gpt-6.2-astra","usage":{"model_calls":1,"tool_calls":0,"input_tokens":0,"cached_tokens":0,"cache_write_tokens":0,"output_tokens":0,"cost_usd":0.0}}\n'
    exit 0
fi
CFG_TRUST="$(python3 -c 'import json,os; d=json.load(open(os.environ["FREEHAND_HOME"]+"/config.json")); print(list(d["projects"].values())[0])')"
printf '{"type":"session","schema":1,"id":"s1","path":"/tmp/s1","version":"0.1.3","resumed":false}\n'
printf '{"type":"context_edit","turn":2}\n'
printf '{"type":"result","status":"ok","summary":"DONE trust=%s len=%d","model":"gpt-6.2-astra","usage":{"model_calls":3,"tool_calls":2,"input_tokens":1450,"cached_tokens":900,"cache_write_tokens":0,"output_tokens":210,"cost_usd":0.0204}}\n' "$CFG_TRUST" "${#PROMPT_IN}"
MOCK
chmod +x "$MOCK_BIN"

set +e
OUT_OK="$(LOOM_FREEHAND_BIN="$MOCK_BIN" LOOM_PROMPT_PROFILE=minimal "$SPAWN" --model gpt-6.2-astra --effort high -p "/loom:judge 99" 2>"$TMP_ROOT/ok.err")"
RC_OK=$?
OUT_ERR="$(MOCK_MODE=soft_error LOOM_FREEHAND_BIN="$MOCK_BIN" "$SPAWN" -p "hi" 2>"$TMP_ROOT/err.err")"
RC_ERR=$?
LOOM_FREEHAND_BIN="$MOCK_BIN" LOOM_FREEHAND_PROFILE="nonexistent-seat" "$SPAWN" -p "hi" >/dev/null 2>"$TMP_ROOT/prof.err"
RC_PROF=$?
set -e

assert_eq "ok result exits 0" "$RC_OK" "0"
assert_contains "minimal mode sets folder trust=untrusted by default" "$OUT_OK" "trust=untrusted"
assert_contains "usage footer logged to stderr" "$(cat "$TMP_ROOT/ok.err")" "# LOOM_FREEHAND_USAGE model=gpt-6.2-astra model_calls=3 tool_calls=2 context_edits=1 input_tokens=1450"
assert_eq "exit-0 error JSON fails closed (exit 1)" "$RC_ERR" "1"
assert_contains "error summary preserved on stdout" "$OUT_ERR" "HTTP 429"
assert_eq "missing requested profile exits 78 (EX_CONFIG)" "$RC_PROF" "78"

echo "=== Summary: $PASS passed, $FAIL failed ==="
[[ "$FAIL" -eq 0 ]]
