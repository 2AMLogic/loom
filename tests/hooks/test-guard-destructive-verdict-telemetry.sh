#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — guard.verdict
# telemetry (epic #17177).
#
# Every deny/ask hands the verdict to `loom-daemon guards verdict`, which
# journals one `guard.verdict` span into the execution's trace journal
# (LOOM_TRACE_CONTEXT_FILE). This suite pins the hook side:
#   * a deny or an ask writes exactly one journal record, an allow writes none;
#   * the command travels on stdin, never argv;
#   * no traced execution (no journal env) means no spawn, same verdict;
#   * a missing, failing or noisy binary never changes the verdict or the
#     hook's JSON output.
# By default it drives a stub binary that appends one line per call to the
# journal path the real one would use (<context>.jsonl). Set
# GUARD_VERDICT_TEST_BIN to a built loom-daemon to run the record assertions
# against the real journal writer as well; the Rust end-to-end test
# loom-daemon/tests/guard_verdict_hook.rs always does.
#
# Usage: ./tests/hooks/test-guard-destructive-verdict-telemetry.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

GV_DIR=$(mktemp -d)
GV_CTX="$GV_DIR/trace/context.json"
GV_JOURNAL="$GV_DIR/trace/context.jsonl"
GV_ARGV="$GV_DIR/argv.log"
GV_TP="00-0123456789abcdef0123456789abcdef-0123456789abcdef-01"
mkdir -p "$GV_DIR/trace"

# The stub: one journal line per call, argv logged separately so the suite can
# prove the command is not in it.
GV_STUB="$GV_DIR/loom-daemon"
cat > "$GV_STUB" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$GV_ARGV_LOG"
body=$(cat)
jq -cn --arg args "$*" --arg len "${#body}" '{name:"guard.verdict", args:$args, stdin_len:$len}' \
    >> "${LOOM_TRACE_CONTEXT_FILE%.json}.jsonl"
STUB
chmod +x "$GV_STUB"

# A binary that fails loudly: stdout noise, stderr noise, non-zero exit.
GV_BAD="$GV_DIR/bad-daemon"
printf '#!/usr/bin/env bash\necho NOT-JSON\necho oops >&2\nexit 7\n' > "$GV_BAD"
chmod +x "$GV_BAD"

# gv_run <bin|-> <command> [extra env assignment...]: run the guard with the
# trace env set (bin "-" leaves LOOM_DAEMON_SELF_BIN unset). Echoes the output.
# The Rust guard shadow is off here: it spawns the same binary on every call
# and has its own suite (test-guard-destructive-rust-shadow.sh).
gv_run() {
    local bin="$1" cmd="$2"
    shift 2
    local -a envs=(LOOM_TRACE_CONTEXT_FILE="$GV_CTX" LOOM_TRACEPARENT="$GV_TP"
        GV_ARGV_LOG="$GV_ARGV" LOOM_ROLE=builder LOOM_GUARD_RUST_SHADOW=0 "$@")
    [[ "$bin" != "-" ]] && envs+=(LOOM_DAEMON_SELF_BIN="$bin")
    make_input "$cmd" "$TEST_REPO" | env "${envs[@]}" "$GUARD" 2>/dev/null || true
}

gv_reset() { rm -f "$GV_JOURNAL" "$GV_ARGV"; }
gv_lines() { if [[ -f "$1" ]]; then wc -l < "$1" | tr -d ' '; else echo 0; fi; }
gv_decision() {
    [[ -z "$1" ]] && { echo allow; return; }
    printf '%s' "$1" | jq -r '.hookSpecificOutput.permissionDecision // "allow"' 2>/dev/null || echo invalid
}

_DANGER="git push --force origin ma""in"
_SECRET_CMD="$_DANGER # token=s3cr3t-value"

echo -e "${YELLOW}--- guard.verdict telemetry (#17177) ---${NC}"

gv_reset
out=$(gv_run "$GV_STUB" "$_SECRET_CMD")
dl_assert "deny: verdict unchanged" "$([[ $(gv_decision "$out") == deny ]] && echo 0 || echo 1)" "got: $out"
dl_assert "deny: exactly one journal record" "$([[ $(gv_lines "$GV_JOURNAL") == 1 ]] && echo 0 || echo 1)" \
    "journal: $(cat "$GV_JOURNAL" 2>/dev/null)"
dl_assert "deny: argv names the verdict and the rule tag" \
    "$(grep -q -- '--verdict deny --rule catastrophic:' "$GV_ARGV" 2>/dev/null && echo 0 || echo 1)" "argv: $(cat "$GV_ARGV" 2>/dev/null)"
dl_assert "deny: the command is on stdin, not argv" \
    "$( (! grep -q 's3cr3t' "$GV_ARGV") && jq -e '.stdin_len | tonumber > 0' "$GV_JOURNAL" >/dev/null 2>&1 && echo 0 || echo 1)"

gv_reset
out=$(gv_run "$GV_STUB" "git reset --hard HEAD~1" LOOM_FORCE_SCOPE=all)
dl_assert "ask: verdict unchanged" "$([[ $(gv_decision "$out") == ask ]] && echo 0 || echo 1)" "got: $out"
dl_assert "ask: exactly one journal record" "$([[ $(gv_lines "$GV_JOURNAL") == 1 ]] && echo 0 || echo 1)"
dl_assert "ask: argv names the ask verdict" \
    "$(grep -q -- '--verdict ask --rule force-op:all' "$GV_ARGV" 2>/dev/null && echo 0 || echo 1)" "argv: $(cat "$GV_ARGV" 2>/dev/null)"

for allowed in "git status" "echo hello && git log --oneline -1" "cat README.md | head -5"; do
    gv_reset
    out=$(gv_run "$GV_STUB" "$allowed")
    dl_assert "allow ($allowed): no journal record and no spawn" \
        "$([[ $(gv_decision "$out") == allow && ! -e "$GV_JOURNAL" && ! -e "$GV_ARGV" ]] && echo 0 || echo 1)" "got: $out"
done

# No traced execution: no spawn, same verdict.
gv_reset
out=$(make_input "$_DANGER" "$TEST_REPO" | env LOOM_DAEMON_SELF_BIN="$GV_STUB" GV_ARGV_LOG="$GV_ARGV" "$GUARD" 2>/dev/null || true)
dl_assert "no journal env: deny unchanged, binary never spawned" \
    "$([[ $(gv_decision "$out") == deny && ! -e "$GV_ARGV" ]] && echo 0 || echo 1)" "got: $out"
gv_reset
out=$(make_input "$_DANGER" "$TEST_REPO" | env LOOM_DAEMON_SELF_BIN="$GV_STUB" GV_ARGV_LOG="$GV_ARGV" \
    LOOM_TRACE_CONTEXT_FILE="$GV_CTX" "$GUARD" 2>/dev/null || true)
dl_assert "no traceparent: deny unchanged, binary never spawned" \
    "$([[ $(gv_decision "$out") == deny && ! -e "$GV_ARGV" ]] && echo 0 || echo 1)" "got: $out"

# Missing binary: same verdict, valid JSON.
gv_reset
out=$(gv_run "$GV_DIR/does-not-exist" "$_DANGER")
dl_assert "missing binary: deny unchanged" "$([[ $(gv_decision "$out") == deny ]] && echo 0 || echo 1)" "got: $out"

# Failing, noisy binary: same verdict, its stdout never reaches the hook output.
gv_reset
out=$(gv_run "$GV_BAD" "$_DANGER")
dl_assert "failing binary: deny unchanged, output is one JSON object" \
    "$([[ $(gv_decision "$out") == deny && "$out" != *NOT-JSON* ]] && echo 0 || echo 1)" "got: $out"

# Optional: the real journal writer.
if [[ -n "${GUARD_VERDICT_TEST_BIN:-}" && -x "${GUARD_VERDICT_TEST_BIN}" ]]; then
    gv_reset
    out=$(gv_run "$GUARD_VERDICT_TEST_BIN" "$_SECRET_CMD")
    dl_assert "real binary: deny unchanged" "$([[ $(gv_decision "$out") == deny ]] && echo 0 || echo 1)" "got: $out"
    dl_assert "real binary: one guard.verdict record, no command text" \
        "$([[ $(grep -c '"guard.verdict"' "$GV_JOURNAL" 2>/dev/null) == 1 ]] && ! grep -q 's3cr3t\|push --force' "$GV_JOURNAL" && echo 0 || echo 1)" \
        "journal: $(cat "$GV_JOURNAL" 2>/dev/null)"
    gv_reset
    out=$(gv_run "$GUARD_VERDICT_TEST_BIN" "git status")
    dl_assert "real binary: allow writes nothing" "$([[ ! -e "$GV_JOURNAL" ]] && echo 0 || echo 1)"
else
    echo "  (GUARD_VERDICT_TEST_BIN unset: real-binary checks skipped; see loom-daemon/tests/guard_verdict_hook.rs)"
fi

rm -rf "$GV_DIR"
print_summary
