#!/usr/bin/env bash
# test-champion-ci-checks-no-checks-signal.sh - Regression tests for #6211:
# Champion's "no CI checks" merge-gate read couldn't distinguish genuine
# no-checks from a transient `gh pr checks` failure.
#
# Champion's ci-green criterion ("CI Status Check") in `champion-pr-merge.md` is
# prose an LLM instance reads and executes, not a standalone script (same
# situation as test-champion-critical-file-check.sh) — so this file extracts
# the documented `read_ci_checks()` helper and the criterion's decision block
# from the shipped markdown and runs them (only the 3s retry sleep is
# shortened), and pins the exact commands with `assert_doc_contains`.
#
# Bug recap (#6211, follow-up from #6169/PR #6212): both the ci-green criterion and
# the pre-merge-comment CI-status gather step treated ANY empty stdout from
# `gh pr checks --json bucket,name` as proof "no CI checks are configured
# for this PR" and therefore safe to auto-merge (`CHECKS=$(gh pr checks
# <number> --json bucket,name 2>/dev/null)`, stderr discarded, exit code
# never inspected). But `gh pr checks` can ALSO return empty stdout during a
# transient forge failure (e.g. the intermittent TLS handshake error #6169
# hit, observed ~1 call in 3 on one host) — indistinguishable from genuine
# "no checks configured" once stderr is thrown away. Since this is
# Champion's auto-merge gate, that ambiguity is a real false-positive path.
#
# Fix: `read_ci_checks()` only trusts "no checks" (NO_CHECKS="true") when it
# observes the DOCUMENTED genuine-no-checks signature -- empty stdout,
# nonzero exit, and stderr containing "no checks reported". Any other empty
# read is ambiguous, retried once, and if still ambiguous fails CLOSED
# (NO_CHECKS="unknown") rather than being trusted as "no checks". The
# genuine no-checks case is resolved on the FIRST read (no artificial wait
# for the common checkless-repo case); only an ambiguous read pays the one
# retry.
#
# This file asserts:
#   1. A confirmed genuine no-checks read (empty stdout, nonzero exit,
#      matching stderr) resolves to NO_CHECKS="true" on the first attempt --
#      no retry, no artificial wait.
#   2. A one-off ambiguous empty read (transient failure shape) that clears
#      on retry resolves to NO_CHECKS="false" with the real checks from the
#      retry -- and gh was called exactly twice.
#   3. An ambiguous empty read that persists through the retry resolves to
#      NO_CHECKS="unknown" (fail closed), not "true" -- the exact false
#      positive #6211 reports.
#   4. Real checks on the first read resolve to NO_CHECKS="false" with zero
#      retries (regression guard: the common healthy case is unaffected).
#   5. The shipped markdown in champion-pr-merge.md and
#      champion-reference.md carries the fixed `read_ci_checks()` logic and
#      no longer contains the old blanket-empty-stdout detection.
#   6. (#18135) A `pending` row whose check run has in fact finished is
#      re-bucketed through `loom-daemon forge settle-checks`, and the ci-green
#      decision and the greenCi condition then pass or fail on it. A row the verb leaves `pending`,
#      and every outcome in which the verb prints no usable rows, defers
#      exactly as before. The verb's own rule is covered in Rust
#      (`forge_settle_checks/tests.rs`), and the shipped reader runs against
#      the real verb in `loom-daemon/tests/champion_ci_settled_checks.rs`.
#
# Usage:
#   ./.loom/scripts/tests/test-champion-ci-checks-no-checks-signal.sh

set -uo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS_DIR="$(cd "$TEST_DIR/.." && pwd)"

# Two `..` reaches repo-root/.claude/commands/loom for an INSTALLED copy
# (SCRIPTS_DIR is .loom/scripts there); one `..` reaches defaults/.claude/
# commands/loom when running inside this source repo (SCRIPTS_DIR is
# defaults/scripts) -- the two layouts differ in depth, so probe both rather
# than hard-coding one (#6725).
if [[ -d "$SCRIPTS_DIR/../../.claude/commands/loom" ]]; then
    PROMPT_DIR="$(cd "$SCRIPTS_DIR/../../.claude/commands/loom" && pwd)"
else
    PROMPT_DIR="$(cd "$SCRIPTS_DIR/../.claude/commands/loom" && pwd)"
fi
CHAMPION_MD="$PROMPT_DIR/champion-pr-merge.md"
CHAMPION_REF_MD="$PROMPT_DIR/champion-reference.md"

# shellcheck source=lib/assert.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib/assert.sh"

# Pin a literal snippet as present verbatim in a doc file — catches drift
# between this test's mirrored function and the shipped markdown.

# Pin a literal snippet's ABSENCE from a doc file — catches a regression
# back to the unsafe blanket-empty-stdout detection.

# =====================================================================
# champion-pr-merge.md the ci-green criterion's read_ci_checks() and decision
# block, extracted from defaults/.claude/commands/loom/champion-pr-merge.md
# and run as shipped (#6211, #18135).
# =====================================================================
DOC_SRC="$(mktemp)"
DECISION_SRC="$(mktemp)"
awk '/^read_ci_checks\(\) \{/{f=1} f{print} f&&/^}/{exit}' "$CHAMPION_MD" \
    | sed 's/&& sleep 3$/\&\& sleep 0/' >"$DOC_SRC"
# From the criterion's own call to its final PASS line; the placeholder PR
# number becomes a real argument.
awk '/^read_ci_checks <number>$/{f=1} f{print} f&&/^echo "PASS: All CI checks passing"$/{exit}' "$CHAMPION_MD" \
    | sed 's/^read_ci_checks <number>$/read_ci_checks 123/' >"$DECISION_SRC"
# The `greenCi` arm of the standing-authorization conditions: the body between
# its `greenCi)` label and its `;;`.
GREEN_CI_SRC="$(mktemp)"
awk '/^        greenCi\)$/{f=1; next} f&&/^          ;;$/{exit} f{print}' "$CHAMPION_MD" >"$GREEN_CI_SRC"
# shellcheck disable=SC1090
source "$DOC_SRC"
if ! grep -q 'read_ci_checks "\$PR_NUMBER"' "$GREEN_CI_SRC" || ! grep -q 'CONDITIONS_HOLD=0' "$GREEN_CI_SRC"; then
    echo "FATAL: could not extract the greenCi condition from $CHAMPION_MD" >&2
    exit 1
fi
if ! declare -F read_ci_checks >/dev/null || ! grep -q 'sleep 0' "$DOC_SRC"; then
    echo "FATAL: could not extract read_ci_checks() from $CHAMPION_MD" >&2
    exit 1
fi
if ! grep -q '^echo "PASS: All CI checks passing"$' "$DECISION_SRC"; then
    echo "FATAL: could not extract the ci-green decision block from $CHAMPION_MD" >&2
    exit 1
fi

# --- Stub `gh` so `gh pr checks <number> --json bucket,name` returns canned
# (rc, stdout, stderr) triples in sequence, one per call. State lives in temp
# files so it survives the `$(...)` subshell forks read_ci_checks() makes on
# every call. ---
GH_CALLS_FILE="$(mktemp)"
GH_QUEUE_FILE="$(mktemp)"   # one entry per line: "rc<TAB>stdout<TAB>stderr"
SETTLE_LOG="$(mktemp)"      # one line per `forge settle-checks` call: "<argv><TAB><stdin>"
trap 'rm -f "$GH_CALLS_FILE" "$GH_QUEUE_FILE" "$SETTLE_LOG" "$DOC_SRC" "$DECISION_SRC" "$GREEN_CI_SRC"' EXIT

gh() {
    if [[ "${1:-}" == "pr" && "${2:-}" == "checks" ]]; then
        local n total idx line rc out err
        n=$(($(cat "$GH_CALLS_FILE") + 1))
        echo "$n" > "$GH_CALLS_FILE"
        total=$(wc -l < "$GH_QUEUE_FILE" | tr -d ' ')
        idx=$n
        [[ "$idx" -gt "$total" ]] && idx="$total"
        line=$(sed -n "${idx}p" "$GH_QUEUE_FILE")
        rc=$(printf '%s' "$line" | cut -f1)
        out=$(printf '%s' "$line" | cut -f2)
        err=$(printf '%s' "$line" | cut -f3)
        [[ -n "$out" ]] && printf '%s' "$out"
        [[ -n "$err" ]] && printf '%s' "$err" >&2
        return "$rc"
    fi
    command gh "$@"
}

reset_gh_stub() {
    echo 0 > "$GH_CALLS_FILE"
    : > "$GH_QUEUE_FILE"
    : > "$SETTLE_LOG"
    SETTLE_RC=1; SETTLE_OUT=""
}

# Stub `loom-daemon forge settle-checks <pr>` (#18135): logs its argv and the
# rows it was given on stdin, prints $SETTLE_OUT and returns $SETTLE_RC. The
# default (rc 1, no output) is the verb refusing: the rows must stand as read.
# The shell shard has no daemon build; the real verb is exercised in Rust.
SETTLE_RC=1; SETTLE_OUT=""
unset LOOM_DAEMON_BIN   # the shipped call honours it; the stub below must win
loom-daemon() {
    printf '%s\t%s\n' "$*" "$(cat)" >> "$SETTLE_LOG"
    [[ -n "$SETTLE_OUT" ]] && printf '%s\n' "$SETTLE_OUT"
    return "$SETTLE_RC"
}
settle_call_count() { wc -l < "$SETTLE_LOG" | tr -d ' '; }

# Runs the shipped ci-green decision block against the queued `gh` responses
# and the settle-checks stub; prints its output, then "rc=<exit status>".
ci_green() { ( source "$DECISION_SRC" ); echo "rc=$?"; }

# Runs the shipped `greenCi` condition the same way; prints "holds" when the
# condition still holds afterwards and "fails" when it cleared CONDITIONS_HOLD.
green_ci() {
    (
        # shellcheck disable=SC2034  # read by the sourced arm
        PR_NUMBER=123
        CONDITIONS_HOLD=1
        # shellcheck disable=SC1090
        source "$GREEN_CI_SRC"
        if [ "$CONDITIONS_HOLD" = "1" ]; then echo holds; else echo fails; fi
    )
}

# Appends one canned (rc, stdout, stderr) response to the gh-stub queue.
queue_gh_response() { printf '%s\t%s\t%s\n' "$1" "$2" "$3" >> "$GH_QUEUE_FILE"; }

gh_call_count() { cat "$GH_CALLS_FILE"; }

REAL_CHECKS_JSON='[{"bucket":"pass","name":"build"}]'

echo "--- read_ci_checks: confirmed genuine no-checks signature resolves immediately (#6211) ---"

# (a) The documented genuine-no-checks signature: empty stdout, nonzero
# exit, stderr matching "no checks reported". Must resolve on the FIRST
# read -- no retry, no artificial wait, since it matches immediately.
reset_gh_stub
queue_gh_response "1" "" "no checks reported on the 'feature/foo' branch"
CHECKS=""; NO_CHECKS=""
read_ci_checks "123"
calls="$(gh_call_count)"
assert_eq "true" "$NO_CHECKS" "(a) confirmed 'no checks reported' stderr resolves NO_CHECKS=true"
assert_eq "" "$CHECKS" "(a) CHECKS is empty on the genuine no-checks path"
assert_eq "1" "$calls" "(a) resolved on the FIRST read -- no retry for the common checkless-repo case"

echo
echo "--- read_ci_checks: ambiguous empty read (transient failure shape) that clears on retry (#6211) ---"

# (b) THE bug, reproduced: the first read is empty stdout with a nonzero
# exit but stderr that does NOT match the genuine no-checks signature (a
# transient forge failure -- e.g. an intermittent TLS error, possibly with
# swallowed/blank stderr). Before the fix, empty stdout alone was trusted as
# "no checks" here -- a false positive. After the fix it must retry, and
# once the retry returns real check data, NO_CHECKS must be "false" (checks
# exist), never "true".
reset_gh_stub
queue_gh_response "1" "" ""
queue_gh_response "0" "$REAL_CHECKS_JSON" ""
CHECKS=""; NO_CHECKS=""
read_ci_checks "123"
calls="$(gh_call_count)"
assert_eq "false" "$NO_CHECKS" "(b) an ambiguous empty first read that clears on retry resolves NO_CHECKS=false (checks exist), NOT true"
assert_eq "$REAL_CHECKS_JSON" "$CHECKS" "(b) CHECKS holds the real data recovered on retry"
assert_eq "2" "$calls" "(b) gh was called exactly twice (one retry, not trusting the first empty read)"

echo
echo "--- read_ci_checks: ambiguous empty read that persists fails CLOSED, not as 'no checks' (#6211) ---"

# (c) The literal false-positive #6211 reports: EVERY read comes back
# ambiguous-empty (ordinary empty stdout, nonzero exit, no matching
# stderr -- indistinguishable from a persistent transient failure). This
# must NOT resolve as NO_CHECKS="true" (which would auto-merge over
# possibly-real pending CI) -- it must fail closed as "unknown".
reset_gh_stub
queue_gh_response "1" "" "unexpected EOF"
queue_gh_response "1" "" "unexpected EOF"
CHECKS=""; NO_CHECKS=""
read_ci_checks "123"
rc=$?
calls="$(gh_call_count)"
assert_eq "unknown" "$NO_CHECKS" "(c) a persistently ambiguous empty read resolves NO_CHECKS=unknown (fail closed), NEVER true"
assert_eq "1" "$rc" "(c) read_ci_checks returns nonzero (not settled) on the ambiguous-after-retry outcome"
assert_eq "2" "$calls" "(c) gh was called exactly twice (one retry) before giving up"

echo
echo "--- read_ci_checks: real checks on the first read need no retry (regression guard) ---"

# (d) The ordinary healthy case: real check data on the very first read.
# Must resolve immediately with no unnecessary retry.
reset_gh_stub
queue_gh_response "0" "$REAL_CHECKS_JSON" ""
CHECKS=""; NO_CHECKS=""
read_ci_checks "123"
calls="$(gh_call_count)"
assert_eq "false" "$NO_CHECKS" "(d) real checks present on the first read resolve NO_CHECKS=false"
assert_eq "$REAL_CHECKS_JSON" "$CHECKS" "(d) CHECKS holds the first-read data"
assert_eq "1" "$calls" "(d) only ONE gh call needed for the common healthy case (no unnecessary retry)"

echo
echo "--- read_ci_checks: a finished check gh still buckets pending is settled by its conclusion (#18135) ---"

STALE_JSON='[{"bucket":"pending","name":"build"}]'

# (e) THE bug, reproduced: gh buckets a finished run `pending`. The verb
# re-buckets it as passed; the reader must hand the decision the settled rows.
reset_gh_stub
queue_gh_response "0" "$STALE_JSON" ""
SETTLE_RC=0; SETTLE_OUT='[{"bucket":"pass","name":"build"}]'
CHECKS=""; NO_CHECKS=""
read_ci_checks "123"
assert_eq "false" "$NO_CHECKS" "(e) a settled read still resolves NO_CHECKS=false"
assert_eq '[{"bucket":"pass","name":"build"}]' "$CHECKS" "(e) CHECKS holds the rows as forge settle-checks re-bucketed them"
assert_eq "forge settle-checks 123	$STALE_JSON" "$(cat "$SETTLE_LOG")" "(e) forge settle-checks ran once, for this PR, with gh's rows on stdin"
assert_eq "1" "$(gh_call_count)" "(e) no second gh read: settling is not a retry"

reset_gh_stub
queue_gh_response "0" "$STALE_JSON" ""
SETTLE_RC=0; SETTLE_OUT='[{"bucket":"pass","name":"build"}]'
assert_eq $'PASS: All CI checks passing\nrc=0' "$(ci_green)" "(e) ci-green PASSES a finished, successful check gh left pending"
reset_gh_stub
queue_gh_response "0" "$STALE_JSON" ""
SETTLE_RC=0; SETTLE_OUT='[{"bucket":"pass","name":"build"}]'
assert_eq "holds" "$(green_ci)" "(e) greenCi HOLDS on a finished, successful check gh left pending"

# (f) The same stale bucket over a finished FAILURE: named as failing, not
# deferred and never passed.
reset_gh_stub
queue_gh_response "0" "$STALE_JSON" ""
SETTLE_RC=0; SETTLE_OUT='[{"bucket":"fail","name":"build"}]'
assert_eq $'FAIL: CI checks failing:\nbuild\nrc=1' "$(ci_green)" "(f) ci-green FAILS, naming the check, on a finished failure gh left pending"
reset_gh_stub
queue_gh_response "0" "$STALE_JSON" ""
SETTLE_RC=0; SETTLE_OUT='[{"bucket":"fail","name":"build"}]'
assert_eq "fails" "$(green_ci)" "(f) greenCi does not hold on a finished failure gh left pending"

# (g) A genuinely unfinished check: the verb returns the rows unchanged.
reset_gh_stub
queue_gh_response "0" "$STALE_JSON" ""
SETTLE_RC=0; SETTLE_OUT="$STALE_JSON"
assert_eq $'SKIP: CI checks still running:\nbuild\nrc=1' "$(ci_green)" "(g) ci-green still SKIPS a check the raw evidence leaves unfinished"
reset_gh_stub
queue_gh_response "0" "$STALE_JSON" ""
SETTLE_RC=0; SETTLE_OUT="$STALE_JSON"
assert_eq "fails" "$(green_ci)" "(g) greenCi does not hold on a check the raw evidence leaves unfinished"

# (h) A settled success next to other rows: only the settled row changes.
reset_gh_stub
queue_gh_response "0" '[{"bucket":"pending","name":"build"},{"bucket":"pending","name":"lint"}]' ""
SETTLE_RC=0; SETTLE_OUT='[{"bucket":"pass","name":"build"},{"bucket":"pending","name":"lint"}]'
assert_eq $'SKIP: CI checks still running:\nlint\nrc=1' "$(ci_green)" "(h) a settled success does not hide another pending check"

echo
echo "--- read_ci_checks: unreadable evidence never turns a pending check green (#18135) ---"

# (i) The verb refuses (unreadable forge read): exit 1, nothing on stdout.
reset_gh_stub
queue_gh_response "0" "$STALE_JSON" ""
CHECKS=""; NO_CHECKS=""
read_ci_checks "123"
assert_eq "$STALE_JSON" "$CHECKS" "(i) a refusing forge settle-checks leaves the rows as gh read them"
assert_eq "false" "$NO_CHECKS" "(i) ...and the read still resolves NO_CHECKS=false"
reset_gh_stub
queue_gh_response "0" "$STALE_JSON" ""
assert_eq $'SKIP: CI checks still running:\nbuild\nrc=1' "$(ci_green)" "(i) ci-green SKIPS when the completion evidence cannot be read"
reset_gh_stub
queue_gh_response "0" "$STALE_JSON" ""
assert_eq "fails" "$(green_ci)" "(i) greenCi does not hold when the completion evidence cannot be read"

# (j) A daemon without the verb: clap's exit 2, or 127 for no binary. Output
# on a failing exit is never used, whatever it says.
for rc in 2 127; do
    reset_gh_stub
    queue_gh_response "0" "$STALE_JSON" ""
    SETTLE_RC="$rc"; SETTLE_OUT='[{"bucket":"pass","name":"build"}]'
    CHECKS=""; NO_CHECKS=""
    read_ci_checks "123"
    assert_eq "$STALE_JSON" "$CHECKS" "(j) forge settle-checks exiting $rc leaves the rows pending, ignoring its stdout"
done

# (k) Exit 0 with rows that are not the rows it was given (empty, a shorter
# array, not JSON): not trusted.
for bad in '' '[]' 'LOOM-CHECKS-GREEN' '[{"bucket":"pass","name":"build"},{"bucket":"pass","name":"x"}]'; do
    reset_gh_stub
    queue_gh_response "0" "$STALE_JSON" ""
    SETTLE_RC=0; SETTLE_OUT="$bad"
    CHECKS=""; NO_CHECKS=""
    read_ci_checks "123"
    assert_eq "$STALE_JSON" "$CHECKS" "(k) a settle-checks answer of a different length ('$bad') leaves the rows pending"
done

echo
echo "--- read_ci_checks: forge settle-checks runs only for a read with a pending row (#18135) ---"

# (l) Nothing pending: no verb call, no extra forge read.
reset_gh_stub
queue_gh_response "0" '[{"bucket":"pass","name":"build"},{"bucket":"fail","name":"lint"},{"bucket":"skipping","name":"docs"},{"bucket":"cancel","name":"e2e"}]' ""
SETTLE_RC=0; SETTLE_OUT='[{"bucket":"pass","name":"build"},{"bucket":"pass","name":"lint"},{"bucket":"pass","name":"docs"},{"bucket":"pass","name":"e2e"}]'
CHECKS=""; NO_CHECKS=""
read_ci_checks "123"
assert_eq "0" "$(settle_call_count)" "(l) a read with no pending row never calls forge settle-checks"
assert_eq $'FAIL: CI checks failing:\nlint\ne2e\nrc=1' "$(reset_gh_stub; queue_gh_response "0" '[{"bucket":"pass","name":"build"},{"bucket":"fail","name":"lint"},{"bucket":"skipping","name":"docs"},{"bucket":"cancel","name":"e2e"}]' ""; ci_green)" "(l) failing and cancelled checks still FAIL ci-green (policy unchanged)"

# (m) Confirmed absence of checks, and an ambiguous empty read: no verb call;
# the first still passes ci-green, the second still skips.
reset_gh_stub
queue_gh_response "1" "" "no checks reported on the 'feature/foo' branch"
SETTLE_RC=0; SETTLE_OUT='[{"bucket":"pass","name":"build"}]'
assert_eq $'PASS: No CI checks required\nrc=0' "$(ci_green)" "(m) confirmed absence of checks still PASSES ci-green"
assert_eq "0" "$(settle_call_count)" "(m) ...without calling forge settle-checks"
reset_gh_stub
queue_gh_response "1" "" "unexpected EOF"
queue_gh_response "1" "" "unexpected EOF"
SETTLE_RC=0; SETTLE_OUT='[{"bucket":"pass","name":"build"}]'
out="$(ci_green)"
assert_contains "$out" "SKIP: gh pr checks returned an ambiguous empty read twice in a row" "(m) an ambiguous empty read still SKIPS ci-green after one retry"
assert_contains "$out" "rc=1" "(m) ...with a non-zero exit"
assert_eq "0" "$(settle_call_count)" "(m) ...without calling forge settle-checks"
assert_eq "2" "$(gh_call_count)" "(m) ...after exactly one retry"
reset_gh_stub
queue_gh_response "1" "" "no checks reported on the 'feature/foo' branch"
assert_eq "fails" "$(green_ci)" "(m) greenCi does not hold on confirmed absence of checks (ci-green only)"
reset_gh_stub
queue_gh_response "1" "" "unexpected EOF"
queue_gh_response "1" "" "unexpected EOF"
assert_eq "fails" "$(green_ci)" "(m) greenCi does not hold on an ambiguous empty read"

echo
echo "--- Doc pins: champion-pr-merge.md ships the fixed read_ci_checks() (#6211) ---"

assert_doc_contains "$CHAMPION_MD" \
    'read_ci_checks() {' \
    "the ci-green criterion defines the read_ci_checks() helper"

assert_doc_contains "$CHAMPION_MD" \
    'if [ "$rc" -ne 0 ] && printf '"'"'%s'"'"' "$err" | grep -qi "no checks reported"; then' \
    "read_ci_checks() only trusts 'no checks' on the confirmed rc!=0 + stderr-text signature"

assert_doc_contains "$CHAMPION_MD" \
    'CHECKS=""; NO_CHECKS="unknown"' \
    "read_ci_checks() fails closed to NO_CHECKS=unknown on a persistently ambiguous empty read"

assert_doc_contains "$CHAMPION_MD" \
    'read_ci_checks <number>' \
    "the ci-green criterion's check-loop calls read_ci_checks before evaluating buckets"

assert_doc_contains "$CHAMPION_MD" \
    'echo "SKIP: gh pr checks returned an ambiguous empty read twice in a row' \
    "the ci-green criterion SKIPs (does not merge) on the ambiguous-after-retry NO_CHECKS=unknown outcome"

assert_doc_lacks "$CHAMPION_MD" \
    'if [ -z "$CHECKS" ] || [ "$(printf '"'"'%s\n'"'"' "$CHECKS" | jq '"'"'length'"'"')" = "0" ]; then' \
    "the ci-green criterion no longer trusts bare empty stdout alone as 'no checks'"

assert_doc_contains "$CHAMPION_MD" \
    "#6211" \
    "champion-pr-merge.md documents the #6211 fix"

assert_doc_contains "$CHAMPION_MD" \
    'settled=$(printf '"'"'%s\n'"'"' "$out" | "${LOOM_DAEMON_BIN:-loom-daemon}" forge settle-checks "$number" 2>/dev/null)' \
    "read_ci_checks() settles stale pending rows through loom-daemon forge settle-checks (#18135)"

assert_doc_contains "$CHAMPION_MD" \
    "if printf '%s\\n' \"\$out\" | jq -e 'any(.[]; .bucket == \"pending\")' >/dev/null 2>&1; then" \
    "read_ci_checks() calls forge settle-checks only for a read with a pending row (#18135)"

assert_doc_contains "$CHAMPION_MD" \
    "#18135" \
    "champion-pr-merge.md documents the #18135 fix"

echo
echo "--- Doc pins: pre-merge-comment CI-status gather re-uses read_ci_checks() too (#6211) ---"

assert_doc_contains "$CHAMPION_MD" \
    'read_ci_checks "$PR_NUMBER"' \
    "pre-merge-comment CI-status gather step calls read_ci_checks() (both call sites fixed)"

assert_doc_lacks "$CHAMPION_MD" \
    'CHECKS=$(gh pr checks "$PR_NUMBER" --json bucket,name 2>/dev/null)' \
    "pre-merge-comment CI-status gather step no longer reads gh pr checks with stderr discarded and no retry"

echo
echo "--- Doc pins: champion-reference.md Edge Case 1 matches the fixed behavior (#6211) ---"

assert_doc_contains "$CHAMPION_REF_MD" \
    'read_ci_checks "$PR_NUMBER"' \
    "champion-reference.md Edge Case 1 documents the read_ci_checks() call"

assert_doc_contains "$CHAMPION_REF_MD" \
    'NO_CHECKS="unknown"' \
    "champion-reference.md Edge Case 1 documents the fail-closed 'unknown' outcome"

assert_doc_lacks "$CHAMPION_REF_MD" \
    'CHECKS=$(gh pr checks "$PR_NUMBER" --json bucket,name 2>/dev/null)' \
    "champion-reference.md Edge Case 1 no longer reads gh pr checks with stderr discarded and no retry"

assert_doc_lacks "$CHAMPION_REF_MD" \
    'if [ -z "$CHECKS" ] || [ "$(printf '"'"'%s\n'"'"' "$CHECKS" | jq '"'"'length'"'"')" = "0" ]; then' \
    "champion-reference.md Edge Case 1 no longer trusts bare empty stdout alone as 'no checks'"

assert_doc_contains "$CHAMPION_REF_MD" \
    "#6211" \
    "champion-reference.md documents the #6211 fix"

echo
echo "Results: $TESTS_PASSED/$TESTS_RUN passed, $TESTS_FAILED failed"
[[ $TESTS_FAILED -eq 0 ]] || exit 1
