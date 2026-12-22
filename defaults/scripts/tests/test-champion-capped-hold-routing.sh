#!/usr/bin/env bash
# test-champion-capped-hold-routing.sh - #11905: the Capped-PR Recovery Pass
# routes a Champion-held PR at the Doctor-cycle cap to the operator inbox.
#
# Extract-and-execute (#7979): the SHIPPED bash block that follows "Route it
# to the operator inbox once" in champion-pr-merge.md is run with `gh`,
# `loom-daemon` and `post-comment.sh` stubbed. It must post the
# marker-opened recommendation and add `loom:operator` when
# `champion-hold capped-routing` answers `route`, never touch `loom:blocked`,
# and write nothing on any other answer (the episode is routed already, and a
# human may have removed `loom:operator` since; only a human removes it).
#
# #17616: the answer is once per cap episode, not once per PR. The daemon
# decides it from the trusted thread (`champion_hold::capped_routing`, whose
# unit tests carry the #17200 and #17475 threads); this test holds the block
# to that answer.
#
# Hermetic: no network, no forge, no tokens.
#
# Usage:
#   ./.loom/scripts/tests/test-champion-capped-hold-routing.sh

# SC2016: backticks in the asserted literals are Markdown, not expansions.
# shellcheck disable=SC2016

set -eEuo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS_DIR="$(cd "$TEST_DIR/.." && pwd)"
if [[ -d "$SCRIPTS_DIR/../../.claude/commands/loom" ]]; then
    PROMPT_DIR="$(cd "$SCRIPTS_DIR/../../.claude/commands/loom" && pwd)"
else
    PROMPT_DIR="$(cd "$SCRIPTS_DIR/../.claude/commands/loom" && pwd)"
fi
CHAMPION_MD="$PROMPT_DIR/champion-pr-merge.md"

TESTS_RUN=0
TESTS_FAILED=0
pass() { TESTS_RUN=$((TESTS_RUN + 1)); echo "  PASS: $1"; }
fail() { TESTS_RUN=$((TESTS_RUN + 1)); TESTS_FAILED=$((TESTS_FAILED + 1)); echo "  FAIL: $1"; }
assert_contains() {
    if grep -qF -- "$2" <<<"$1"; then pass "$3"; else fail "$3 (missing '$2' in: $1)"; fi
}
assert_lacks() {
    if grep -qF -- "$2" <<<"$1"; then fail "$3 (unexpected '$2' in: $1)"; else pass "$3"; fi
}

BLOCK=$(awk '
    /Route it to the operator inbox once/ { armed = 1; next }
    armed && /^```bash/ { inside = 1; next }
    inside && /^```/ { exit }
    inside { print }
' "$CHAMPION_MD")

echo "Test 1: the shipped block exists and is guarded by the daemon's answer"
if [[ -n "$BLOCK" ]]; then pass "block extracted"; else fail "block not found in $CHAMPION_MD"; fi
assert_contains "$BLOCK" '<!-- champion:capped-hold-recommendation -->' "posts under the recommendation marker"
assert_contains "$BLOCK" 'loom-daemon champion-hold capped-routing --pr "$PR_NUMBER")" = route' "writes only on an affirmative route"
assert_contains "$BLOCK" '--add-label "loom:operator"' "adds loom:operator"
assert_contains "$BLOCK" '--remove-label "loom:operator"' "takes its own label back when the comment does not land"

trap 'echo "fixture setup failed at line $LINENO ($BASH_COMMAND)" >&2' ERR
WORK=$(mktemp -d)
[[ -n "$WORK" && -d "$WORK" ]]
WORK=$(cd -- "$WORK" && pwd -P)
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$WORK/bin" "$WORK/.loom/scripts" "$WORK/home" "$WORK/gh-config"

# chmod alone can succeed on a noexec mount. Launch each mock by its exact path.
write_mock() {
    local path=$1
    {
        printf '%s\n' '#!/bin/sh' '[ "$1" != --probe ] || exit 0'
        cat
    } >"$path"
    chmod +x "$path"
    "$path" --probe
}
write_mock "$WORK/bin/gh" <<'EOF'
echo "gh $*" >>"$CALLS"
[ "$GH_FAILS" != true ]
EOF
write_mock "$WORK/.loom/scripts/post-comment.sh" <<'EOF'
echo "post-comment $1 $2" >>"$CALLS"
printf '%s\n' "$4" >"$BODY_FILE"
exit "${COMMENT_EXIT:-0}"
EOF
# `unreadable` is a failed read (exit 3); `old-daemon` is a loom-daemon
# without the verb (clap's usage error, exit 2). Neither prints an answer.
write_mock "$WORK/bin/loom-daemon" <<'EOF'
case "$*" in
    "champion-hold capped-recovery --pr 42") answer=$TEST_RECOVERY ;;
    "champion-hold capped-routing --pr 42") answer=$TEST_ROUTING ;;
    *) exit 3 ;;
esac
[ "$answer" != unreadable ] || exit 3
[ "$answer" != old-daemon ] || exit 2
echo "$answer"
EOF
trap - ERR

# The shipped blocks use only shell builtins and these three mocks. Give them
# a fresh shell with no host credentials, exported functions, or fallback PATH.
CALLS="$WORK/calls.log"
run_block() (
    cd "$WORK"
    : >"$CALLS"
    : >"$WORK/body.txt"
    env -i HOME="$WORK/home" GH_CONFIG_DIR="$WORK/gh-config" PATH="$WORK/bin" \
        CALLS="$CALLS" BODY_FILE="$WORK/body.txt" \
        PR_NUMBER=42 PRIOR_GRANTS=0 "${@:2}" "$BASH" -uo pipefail -c "$1"
)

echo "Test 2: a cap episode with no routing -> the label, then the recommendation"
run_block "$BLOCK" TEST_ROUTING=route
OUT=$(cat "$CALLS")
assert_contains "$OUT" "post-comment 42 --pr" "posts one comment"
assert_contains "$OUT" 'gh pr edit 42 --add-label loom:operator' "adds loom:operator"
BODY=$(cat "$WORK/body.txt")
if [[ "$BODY" == "<!-- champion:capped-hold-recommendation -->"* ]]; then
    pass "the comment opens with the marker"
else
    fail "the comment must open with the marker: $BODY"
fi
assert_contains "$BODY" 'remove both `loom:blocked` and `loom:operator` to release the hold' "names the release"
assert_contains "$BODY" '`<!-- loom:doctor-cycle-grant head=<sha> -->`' "names the scoped grant marker"
FIRST=$(head -n 1 <<<"$OUT")
if [[ "$FIRST" == "gh pr edit 42 --add-label loom:operator" ]]; then
    pass "the label goes on before the comment (a failed label write leaves no marker)"
else
    fail "loom:operator must be added first, got: $FIRST"
fi
assert_lacks "$OUT" "loom:blocked" "never edits loom:blocked"
if [[ "$(grep -c . "$CALLS")" -eq 2 ]]; then
    pass "one label write and one comment, nothing else"
else
    fail "expected exactly two forge writes, got: $OUT"
fi
if grep -q '^<!-- loom:doctor-cycle-grant' <<<"$BODY"; then
    fail "the recommendation must not carry a grant marker on a line of its own: $BODY"
else
    pass "names the grant marker in prose only (a grant is a human's own comment)"
fi

echo "Test 3: the episode is routed already -> no comment, no label (idempotent)"
# `routed`: the recommendation stands and no later cap record opened a new
# episode, whether or not a human has removed loom:operator since.
# `restoring`: the grant close owes the label. `granted`: an operator's grant
# answers the cap. A failed read and an older daemon answer nothing.
for answer in routed restoring granted ineligible unreadable old-daemon ""; do
    run_block "$BLOCK" TEST_ROUTING="$answer"
    OUT=$(cat "$CALLS")
    if [[ -z "$OUT" ]]; then
        pass "no forge writes on '${answer:-<empty>}'"
    else
        fail "expected no writes on '${answer:-<empty>}', got: $OUT"
    fi
done

echo "Test 3b: a failed label write posts no recommendation (the next pass retries)"
run_block "$BLOCK" TEST_ROUTING=route GH_FAILS=true || true   # the block reports the failed write
OUT=$(cat "$CALLS")
assert_contains "$OUT" 'gh pr edit 42 --add-label loom:operator' "the label write was attempted"
assert_lacks "$OUT" "post-comment" "no marker without the label"

echo "Test 3c: a deferred or failed comment takes the label back off (the next pass retries both)"
# post-comment.sh exits 75 when the content budget holds the comment and
# nothing is sent. The label alone would hide the PR from the discovery query
# with no marker on the thread, so the episode would never be routed.
for code in 75 1; do
    run_block "$BLOCK" TEST_ROUTING=route COMMENT_EXIT="$code" || true
    OUT=$(cat "$CALLS")
    WANT='gh pr edit 42 --add-label loom:operator
post-comment 42 --pr
gh pr edit 42 --remove-label loom:operator'
    if [[ "$OUT" == "$WANT" ]]; then
        pass "comment exit $code: label added, comment tried, label removed"
    else
        fail "comment exit $code: expected add, comment, remove; got: $OUT"
    fi
    assert_lacks "$OUT" "loom:blocked" "comment exit $code: never edits loom:blocked"
done
if run_block "$BLOCK" TEST_ROUTING=route COMMENT_EXIT=75; then
    fail "a deferred comment must report the failed routing"
else
    pass "a deferred comment reports the failed routing"
fi
# The retry: the label is off again, so the query selects the PR, the verb
# still answers route, and the next pass writes both.
run_block "$BLOCK" TEST_ROUTING=route
if [[ "$(grep -c . "$CALLS")" -eq 2 ]] && ! grep -q -- '--remove-label' "$CALLS"; then
    pass "the next pass routes the episode in full"
else
    fail "the retry must add the label and post the comment: $(cat "$CALLS")"
fi

echo "Test 4: the forward-progress exception respects the operator cycle"
RECOVERY_BLOCK=$(awk '
    /^### Step 4a: Outcome — grant another Doctor cycle/ { armed=1; next }
    armed && /^```bash/ { inside=1; next }
    inside && /^```/ { exit }
    inside && !/^PR_NUMBER=<number>/ { print }
' "$CHAMPION_MD")
for result in parked unreadable eligible; do
    run_block "$RECOVERY_BLOCK" TEST_RECOVERY="$result"
    if [[ "$result" == eligible ]]; then
        assert_contains "$(cat "$CALLS")" 'gh pr edit 42 --remove-label loom:blocked' "ordinary capped recovery can proceed"
    elif [[ -s "$CALLS" ]]; then
        fail "$result must leave the sweep cap in place"
    else
        pass "$result preserves the park"
    fi
done

echo "Test 5: docs agree"
LSM="$PROMPT_DIR/../../../docs/label-state-machine.md"
[[ -f "$LSM" ]] || LSM="$SCRIPTS_DIR/../docs/label-state-machine.md"
if grep -qF '(the inbox, #11905)' "$LSM" 2>/dev/null; then
    pass "label-state-machine.md names the inbox routing"
else
    fail "label-state-machine.md must name the inbox routing ($LSM)"
fi
if grep -qF 'once per cap episode (#17616)' "$LSM" 2>/dev/null; then
    pass "label-state-machine.md says when a re-capped held PR is routed again"
else
    fail "label-state-machine.md must say when a re-capped held PR is routed again ($LSM)"
fi
if grep -qF 'once per cap episode (#11905, #17616)' "$CHAMPION_MD"; then
    pass "the pass text says the same"
else
    fail "champion-pr-merge.md must say the routing is once per cap episode"
fi

echo
echo "$TESTS_RUN tests, $TESTS_FAILED failed"
[[ "$TESTS_FAILED" -eq 0 ]]
