#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — the Rust guard
# shadow (epic #17177).
#
# Inside a traced execution the bash guard, after deciding, pipes the same
# hook JSON to `loom-daemon guard bash --shadow --bash-verdict <v> --bash-rule
# <tag>` from an EXIT trap; the binary records a guard.shadow span and prints
# nothing. This suite pins the hook side:
#   * every exit path spawns it once: a silent allow, a deny, an ask;
#   * bash's verdict and rule tag travel in argv, the command only on stdin;
#   * no traced execution, or LOOM_GUARD_RUST_SHADOW=0, means no spawn;
#   * a missing, failing or noisy binary never changes the verdict, the
#     hook's output or its exit status.
# By default it drives a stub binary. Set GUARD_SHADOW_TEST_BIN to a built
# loom-daemon to also check the real journal writer; the Rust end-to-end test
# loom-daemon/tests/guard_shadow_hook.rs always does.
#
# Usage: ./tests/hooks/test-guard-destructive-rust-shadow.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

RS_DIR=$(mktemp -d)
RS_CTX="$RS_DIR/trace/context.json"
RS_JOURNAL="$RS_DIR/trace/context.jsonl"
RS_ARGV="$RS_DIR/argv.log"
RS_STDIN="$RS_DIR/stdin.log"
RS_TP="00-0123456789abcdef0123456789abcdef-0123456789abcdef-01"
mkdir -p "$RS_DIR/trace"

# The stub: logs argv for every call (the deny path also runs `guards
# verdict`), and the stdin of each `guard bash` call.
RS_STUB="$RS_DIR/loom-daemon"
cat > "$RS_STUB" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$RS_ARGV_LOG"
body=$(cat)
if [[ "$1 $2" == "guard bash" ]]; then
    printf '%s\n' "$body" >> "$RS_STDIN_LOG"
fi
STUB
chmod +x "$RS_STUB"

# A binary that fails loudly: stdout noise, stderr noise, non-zero exit.
RS_BAD="$RS_DIR/bad-daemon"
printf '#!/usr/bin/env bash\ncat >/dev/null\necho NOT-JSON\necho oops >&2\nexit 7\n' > "$RS_BAD"
chmod +x "$RS_BAD"

# rs_run <bin> <command> [extra env assignment...]: run the guard traced.
# Echoes the output, then a last line `exit=<status>`.
rs_run() {
    local bin="$1" cmd="$2"
    shift 2
    local -a envs=(LOOM_TRACE_CONTEXT_FILE="$RS_CTX" LOOM_TRACEPARENT="$RS_TP"
        RS_ARGV_LOG="$RS_ARGV" RS_STDIN_LOG="$RS_STDIN" LOOM_DAEMON_SELF_BIN="$bin"
        LOOM_GUARD_SHADOW_DEADLINE_MS=10000 "$@")
    local out rc=0
    out=$(make_input "$cmd" "$TEST_REPO" | env "${envs[@]}" "$GUARD" 2>/dev/null) || rc=$?
    printf '%s\nexit=%s\n' "$out" "$rc"
}

rs_reset() { rm -f "$RS_JOURNAL" "$RS_ARGV" "$RS_STDIN"; }
rs_shadow_calls() { if [[ -f "$RS_ARGV" ]]; then grep -c '^guard bash --shadow' "$RS_ARGV" || true; else echo 0; fi; }
rs_output() { printf '%s' "$1" | sed '$d'; }
rs_exit() { printf '%s' "$1" | tail -1; }
rs_decision() {
    local o
    o=$(rs_output "$1")
    [[ -z "$o" ]] && { echo allow; return; }
    printf '%s' "$o" | jq -r '.hookSpecificOutput.permissionDecision // "allow"' 2>/dev/null || echo invalid
}

_DANGER="git push --force origin ma""in"
_SECRET_CMD="$_DANGER # token=s3cr3t-value"

echo -e "${YELLOW}--- Rust guard shadow (#17177) ---${NC}"

rs_reset
res=$(rs_run "$RS_STUB" "git status")
dl_assert "allow: verdict unchanged, exit 0" \
    "$([[ $(rs_decision "$res") == allow && $(rs_exit "$res") == exit=0 ]] && echo 0 || echo 1)" "got: $res"
dl_assert "allow: one shadow call naming bash's allow" \
    "$([[ $(rs_shadow_calls) == 1 ]] && grep -q -- '^guard bash --shadow --bash-verdict allow --bash-rule $' "$RS_ARGV" && echo 0 || echo 1)" \
    "argv: $(cat "$RS_ARGV" 2>/dev/null)"
dl_assert "allow: the hook JSON is on stdin" \
    "$(jq -e '.tool_input.command == "git status"' "$RS_STDIN" >/dev/null 2>&1 && echo 0 || echo 1)" \
    "stdin: $(cat "$RS_STDIN" 2>/dev/null)"

rs_reset
res=$(rs_run "$RS_STUB" "$_SECRET_CMD")
dl_assert "deny: verdict unchanged, exit 0" \
    "$([[ $(rs_decision "$res") == deny && $(rs_exit "$res") == exit=0 ]] && echo 0 || echo 1)" "got: $res"
dl_assert "deny: one shadow call naming bash's deny and rule" \
    "$([[ $(rs_shadow_calls) == 1 ]] && grep -q -- '^guard bash --shadow --bash-verdict deny --bash-rule catastrophic:' "$RS_ARGV" && echo 0 || echo 1)" \
    "argv: $(cat "$RS_ARGV" 2>/dev/null)"
dl_assert "deny: the command is on stdin, not argv" \
    "$( (! grep -q 's3cr3t' "$RS_ARGV") && grep -q 's3cr3t' "$RS_STDIN" && echo 0 || echo 1)"

rs_reset
res=$(rs_run "$RS_STUB" "git reset --hard HEAD~1" LOOM_FORCE_SCOPE=all)
dl_assert "ask: verdict unchanged" "$([[ $(rs_decision "$res") == ask ]] && echo 0 || echo 1)" "got: $res"
dl_assert "ask: one shadow call naming bash's ask" \
    "$([[ $(rs_shadow_calls) == 1 ]] && grep -q -- '^guard bash --shadow --bash-verdict ask --bash-rule force-op:all$' "$RS_ARGV" && echo 0 || echo 1)" \
    "argv: $(cat "$RS_ARGV" 2>/dev/null)"

# Off switches: no traced execution, or the env opt-out.
rs_reset
out=$(make_input "$_DANGER" "$TEST_REPO" | env LOOM_DAEMON_SELF_BIN="$RS_STUB" RS_ARGV_LOG="$RS_ARGV" \
    RS_STDIN_LOG="$RS_STDIN" "$GUARD" 2>/dev/null || true)
dl_assert "no traced execution: deny unchanged, never spawned" \
    "$([[ $(rs_decision "$out
exit=0") == deny && ! -e "$RS_ARGV" ]] && echo 0 || echo 1)" "got: $out"
for off in 0 false no off; do
    rs_reset
    res=$(rs_run "$RS_STUB" "git status" LOOM_GUARD_RUST_SHADOW="$off")
    dl_assert "LOOM_GUARD_RUST_SHADOW=$off: no shadow call" \
        "$([[ $(rs_decision "$res") == allow && $(rs_shadow_calls) == 0 ]] && echo 0 || echo 1)" "argv: $(cat "$RS_ARGV" 2>/dev/null)"
done

# Missing binary: same verdict, exit 0.
rs_reset
res=$(rs_run "$RS_DIR/does-not-exist" "$_DANGER")
dl_assert "missing binary: deny unchanged, exit 0" \
    "$([[ $(rs_decision "$res") == deny && $(rs_exit "$res") == exit=0 ]] && echo 0 || echo 1)" "got: $res"

# Failing, noisy binary: same verdict, its output never reaches the hook's.
for cmd in "$_DANGER" "git status"; do
    rs_reset
    res=$(rs_run "$RS_BAD" "$cmd")
    want=deny
    [[ "$cmd" == "git status" ]] && want=allow
    dl_assert "failing binary ($want): verdict unchanged, no noise, exit 0" \
        "$([[ $(rs_decision "$res") == "$want" && "$res" != *NOT-JSON* && $(rs_exit "$res") == exit=0 ]] && echo 0 || echo 1)" "got: $res"
done

# Optional: the real binary and journal writer.
if [[ -n "${GUARD_SHADOW_TEST_BIN:-}" && -x "${GUARD_SHADOW_TEST_BIN}" ]]; then
    rs_reset
    res=$(rs_run "$GUARD_SHADOW_TEST_BIN" "$_SECRET_CMD")
    dl_assert "real binary: deny unchanged" "$([[ $(rs_decision "$res") == deny ]] && echo 0 || echo 1)" "got: $res"
    dl_assert "real binary: one guard.shadow record, no command text" \
        "$([[ $(grep -c '"guard.shadow"' "$RS_JOURNAL" 2>/dev/null) == 1 ]] && ! grep -q 's3cr3t\|push --force' "$RS_JOURNAL" && echo 0 || echo 1)" \
        "journal: $(cat "$RS_JOURNAL" 2>/dev/null)"
    rs_reset
    res=$(rs_run "$GUARD_SHADOW_TEST_BIN" "git status")
    dl_assert "real binary: agreeing clean allow writes nothing" \
        "$([[ $(rs_decision "$res") == allow && ! -e "$RS_JOURNAL" ]] && echo 0 || echo 1)" "journal: $(cat "$RS_JOURNAL" 2>/dev/null)"
else
    echo "  (GUARD_SHADOW_TEST_BIN unset: real-binary checks skipped; see loom-daemon/tests/guard_shadow_hook.rs)"
fi

rm -rf "$RS_DIR"
print_summary
