#!/usr/bin/env bash
# test-champion-protected-merge.sh - tests for Champion's protected-merge
# safeguards (#16712, operator ruling 2026-12-03 in #16708).
#
# champion-protected-merge.md is prose an LLM executes, so this extracts the
# shipped `protected_merge_*` functions from it and drives them against stub
# `loom-daemon` / `gh` binaries. It exercises the decision for: a hook
# refactor with complete evidence (admitted), a permission increase (operator,
# even with other evidence missing), unreadable grant evidence, a critical
# change whose reversal cannot be established, incomplete and failing required
# checks, a moved head, and the two sibling seams (#16709, #16710) absent -- the
# state before those slices land, which must keep the hold. It then pins the
# call sites in champion-pr-merge.md and champion-critical-file-hold.md.
#
# Usage:
#   ./defaults/scripts/tests/test-champion-protected-merge.sh

# shellcheck disable=SC2015,SC2016  # pass/fail chains; literal prompt text
set -uo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS_DIR="$(cd "$TEST_DIR/.." && pwd)"

if [[ -d "$SCRIPTS_DIR/../../.claude/commands/loom" ]]; then
    PROMPT_DIR="$(cd "$SCRIPTS_DIR/../../.claude/commands/loom" && pwd)"
else
    PROMPT_DIR="$(cd "$SCRIPTS_DIR/../.claude/commands/loom" && pwd)"
fi
PROTECTED_MD="$PROMPT_DIR/champion-protected-merge.md"
CHAMPION_MD="$PROMPT_DIR/champion-pr-merge.md"
CF_HOLD_MD="$PROMPT_DIR/champion-critical-file-hold.md"

# shellcheck source=lib/assert.sh
source "$TEST_DIR/lib/assert.sh"

SRC="$(mktemp)"
STUB_DIR="$(mktemp -d)"
trap 'rm -f "$SRC"; rm -rf "$STUB_DIR"' EXIT

for fn in protected_merge_judge_evidence protected_merge_register_watch \
    protected_merge_required_ci_green protected_merge_eval protected_merge_admits_critical; do
    awk -v fn="$fn" '$0 ~ "^"fn"\\(\\) \\{"{f=1} f{print} f&&/^}/{exit}' "$PROTECTED_MD" >>"$SRC"
    grep -q "^$fn() {" "$SRC" && pass "$fn is shipped in champion-protected-merge.md" \
        || fail "$fn is shipped in champion-protected-merge.md"
done

HEAD=0123456789abcdef0123456789abcdef01234567
OTHER=fedcba9876543210fedcba9876543210fedcba98
GREEN_CHECKS='[{"name":"ci","bucket":"pass"},{"name":"lint","bucket":"skipping"}]'

# Stubs read their behaviour from the environment and log every call.
cat >"$STUB_DIR/loom-daemon" <<'EOF'
#!/usr/bin/env bash
echo "loom-daemon $*" >>"$STUB_LOG"
case "$1 $2" in
  "forge grant-widening") printf '%s\n' "${STUB_GRANT_OUT:-GRANT_WIDENING=0}"; exit "${STUB_GRANT_RC:-0}" ;;
  "forge revert-safety") printf '%s\n' "${STUB_REVERT_OUT:-REVERT_SAFETY=1}"; exit "${STUB_REVERT_RC:-0}" ;;
  # Before #16709 / #16710 land, clap rejects the unknown subcommand with 2.
  "forge distinct-runtime-approvals") exit "${STUB_JUDGE_RC:-2}" ;;
  "main-ci-watch register") exit "${STUB_WATCH_RC:-2}" ;;
esac
exit 2
EOF
cat >"$STUB_DIR/gh" <<'EOF'
#!/usr/bin/env bash
echo "gh $*" >>"$STUB_LOG"
case "$1 $2" in
  "pr checks") printf '%s' "${STUB_CHECKS-}"; exit "${STUB_CHECKS_RC:-0}" ;;
  "pr view") printf '%s\n' "${STUB_LIVE_HEAD-}"; exit 0 ;;
esac
exit 1
EOF
chmod +x "$STUB_DIR/loom-daemon" "$STUB_DIR/gh"

# decide [VAR=value ...] -- head: prints "RESULT|WHY", leaves the call log in $STUB_DIR/log.
decide() {
    local head="$1"; shift
    : >"$STUB_DIR/log"
    env STUB_LOG="$STUB_DIR/log" STUB_CHECKS="$GREEN_CHECKS" STUB_LIVE_HEAD="$HEAD" \
        STUB_JUDGE_RC=0 STUB_WATCH_RC=0 "$@" PATH="$STUB_DIR:$PATH" \
        bash -c "$(cat "$SRC")"'
protected_merge_eval 7 "$0"; printf "%s|%s" "$PROTECTED_MERGE_RESULT" "$PROTECTED_MERGE_WHY"' "$head"
}
result() { printf '%s' "${1%%|*}"; }
why() { printf '%s' "${1#*|}"; }
called() { grep -q "$1" "$STUB_DIR/log"; }

echo "--- a hook refactor with every safeguard in place is admitted ---"
out=$(decide "$HEAD")
assert_eq ADMIT "$(result "$out")" "kept-set refactor, no widening, reversal, CI, two runtimes, watch -> ADMIT"
called "main-ci-watch register --pr 7 --head $HEAD" && pass "the revert watch is registered for the admitted head" \
    || fail "the revert watch is registered for the admitted head"
called "forge grant-widening 7 --head $HEAD" && pass "the grant check is pinned to the head" \
    || fail "the grant check is pinned to the head"

echo "--- before #16709 / #16710 land, the seams keep the hold ---"
out=$(decide "$HEAD" STUB_JUDGE_RC=2 STUB_WATCH_RC=2)
assert_eq WAIT "$(result "$out")" "no distinct-runtime-approvals verb -> WAIT"
assert_contains "$(why "$out")" "#16709" "the reason names the missing second-runtime Judge"
called "main-ci-watch register" && fail "no watch registration without the Judge evidence" \
    || pass "no watch registration without the Judge evidence"
out=$(decide "$HEAD" STUB_WATCH_RC=2)
assert_eq WAIT "$(result "$out")" "no main-ci-watch verb -> WAIT"
assert_contains "$(why "$out")" "#16710" "the reason names the missing revert watch"
out=$(decide "$HEAD" STUB_JUDGE_RC=1)
assert_eq WAIT "$(result "$out")" "one approval, or two on the same runtime -> WAIT"

echo "--- a permission increase is the one human class ---"
out=$(decide "$HEAD" STUB_GRANT_RC=1 STUB_JUDGE_RC=2 STUB_WATCH_RC=2 \
    STUB_GRANT_OUT=$'GRANT_WIDENING=1\nGRANT_WIDENING_REASON=.github/workflows/ci.yml: token:contents: read -> write')
assert_eq OPERATOR "$(result "$out")" "a widening -> OPERATOR, even with other evidence missing"
assert_contains "$(why "$out")" "token:contents: read -> write" "the reason quotes the widening"
called "forge revert-safety" && fail "nothing after the widening is asked" || pass "nothing after the widening is asked"
out=$(decide "$HEAD" STUB_GRANT_RC=3 STUB_GRANT_OUT=$'GRANT_WIDENING=unknown\nGRANT_WIDENING_REASON=HTTP 502')
assert_eq WAIT "$(result "$out")" "unreadable grant evidence defers (WAIT, not OPERATOR, not ADMIT)"
assert_contains "$(why "$out")" "HTTP 502" "the deferral names the failed read"
out=$(decide "$HEAD" STUB_GRANT_RC=2 STUB_GRANT_OUT=)
assert_eq WAIT "$(result "$out")" "a daemon without forge grant-widening defers"

echo "--- a critical change whose reversal cannot be established waits ---"
out=$(decide "$HEAD" STUB_REVERT_RC=1 \
    STUB_REVERT_OUT=$'REVERT_SAFETY=0\nREVERT_SAFETY_UNPROVEN=db/migrations/0002.sql: DROP TABLE')
assert_eq WAIT "$(result "$out")" "unproven reversal -> WAIT (rework or evidence), not OPERATOR"
assert_contains "$(why "$out")" "db/migrations/0002.sql" "the reason names the file"

echo "--- required CI must be complete and green on the head ---"
out=$(decide "$HEAD" STUB_CHECKS='[{"name":"ci","bucket":"pending"}]' STUB_CHECKS_RC=8)
assert_eq WAIT "$(result "$out")" "incomplete required checks -> WAIT"
assert_contains "$(why "$out")" "incomplete: ci" "the reason names the pending check"
out=$(decide "$HEAD" STUB_CHECKS='[{"name":"ci","bucket":"fail"}]' STUB_CHECKS_RC=1)
assert_eq WAIT "$(result "$out")" "a failing required check -> WAIT"
out=$(decide "$HEAD" STUB_CHECKS='[{"name":"ci","bucket":"cancel"}]' STUB_CHECKS_RC=1)
assert_eq WAIT "$(result "$out")" "a cancelled required check -> WAIT"
out=$(decide "$HEAD" STUB_CHECKS= STUB_CHECKS_RC=1)
assert_eq WAIT "$(result "$out")" "no required checks, or an unreadable read -> WAIT"

echo "--- a moved head waits, and registers nothing ---"
out=$(decide "$HEAD" STUB_LIVE_HEAD="$OTHER")
assert_eq WAIT "$(result "$out")" "head moved after the evidence was read -> WAIT"
called "main-ci-watch register" && fail "a moved head registers no watch" || pass "a moved head registers no watch"
for bad in "" "not-a-sha"; do
    out=$(decide "$bad")
    assert_eq WAIT "$(result "$out")" "unpinned head '$bad' -> WAIT"
done

echo "--- one evaluation per PR head per pass ---"
: >"$STUB_DIR/log"
out=$(env STUB_LOG="$STUB_DIR/log" STUB_CHECKS="$GREEN_CHECKS" STUB_LIVE_HEAD="$HEAD" STUB_JUDGE_RC=0 STUB_WATCH_RC=0 \
    PATH="$STUB_DIR:$PATH" bash -c "$(cat "$SRC")"'
protected_merge_eval 7 "$0"; protected_merge_eval 7 "$0"; printf "%s" "$PROTECTED_MERGE_RESULT"' "$HEAD")
assert_eq ADMIT "$out" "a repeat ask returns the cached result"
assert_eq 1 "$(grep -c 'main-ci-watch register' "$STUB_DIR/log")" "the watch is registered once, not per criterion"

echo "--- the critical-files check-loop's question ---"
out=$(env STUB_LOG="$STUB_DIR/log" STUB_CHECKS="$GREEN_CHECKS" STUB_LIVE_HEAD="$HEAD" STUB_JUDGE_RC=0 STUB_WATCH_RC=0 \
    EXPECTED_HEAD="$HEAD" PATH="$STUB_DIR:$PATH" bash -c "$(cat "$SRC")"'
if protected_merge_admits_critical package.json 7; then echo admit; else echo hold; fi')
assert_eq admit "$out" "an additive critical change with every safeguard is admitted"
out=$(env STUB_LOG="$STUB_DIR/log" STUB_CHECKS="$GREEN_CHECKS" STUB_LIVE_HEAD="$HEAD" STUB_JUDGE_RC=0 STUB_WATCH_RC=0 \
    STUB_REVERT_RC=1 EXPECTED_HEAD="$HEAD" PATH="$STUB_DIR:$PATH" bash -c "$(cat "$SRC")"'
if protected_merge_admits_critical db/migrations/1.sql 7; then echo admit; else echo hold; fi')
assert_eq hold "$out" "a critical change with no established reversal is not admitted"
out=$(bash -c 'if protected_merge_admits_critical x 7 2>/dev/null; then echo admit; else echo hold; fi')
assert_eq hold "$out" "an older prompt without the function holds (the check-loop's elif)"

echo "--- call sites ---"
assert_doc_contains "$CHAMPION_MD" 'protected_merge_eval "$PR_NUMBER" "$(jq -r '"'"'.headRefOid'"'"' <<<"$PR_JSON")"' \
    "the kept-set branch of Self-release asks the safeguards"
assert_doc_contains "$CHAMPION_MD" 'elif protected_merge_admits_critical "$file" <number> 2>/dev/null; then' \
    "the critical-files check-loop asks the safeguards before it can FAIL"
assert_doc_contains "$CHAMPION_MD" '${PROTECTED_MERGE_BLOCK:-}' "the pre-merge comment carries the admission record"
assert_doc_contains "$CHAMPION_MD" 'EXPECTED_HEAD=<PROTECTED_MERGE_HEAD>' "Step 3 pins the merge to the admitted head"
assert_doc_contains "$CHAMPION_MD" '<!-- champion:protected-merge state=operator' "the merge-risk hold notice marks the human class"
assert_doc_contains "$CHAMPION_MD" '<!-- champion:protected-merge state=waiting' "the merge-risk hold notice marks a PR waiting for evidence"
assert_doc_contains "$CF_HOLD_MD" '<!-- champion:protected-merge state=operator' "the critical-file hold notice marks the human class"
assert_doc_contains "$CF_HOLD_MD" '<!-- champion:protected-merge state=waiting' "the critical-file hold notice marks a PR waiting for evidence"
assert_doc_contains "$CHAMPION_MD" 'kept set, protected-merge `ADMIT` (#16712)' "a previously held PR is released through the sticky-hold table"
# The kept set still never self-releases on confidence.
assert_doc_contains "$CHAMPION_MD" "A kept-set PR is never self-released at any confidence" \
    "self-release still never reaches the kept set"

echo
echo "Results: $TESTS_PASSED/$TESTS_RUN passed, $TESTS_FAILED failed"
[[ $TESTS_FAILED -eq 0 ]] || exit 1
