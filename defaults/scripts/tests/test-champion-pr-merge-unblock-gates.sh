#!/usr/bin/env bash
# test-champion-pr-merge-unblock-gates.sh - #15942: Champion Step 5's
# `ALL_RESOLVED=true` branch must not promote an unblocked issue to
# `loom:issue` unless guide.md's `check_and_unblock` would.
#
# Step 5 used to run an unconditional
#   gh issue edit "$blocked" --remove-label "loom:blocked" --add-label "loom:issue"
# so (a) an issue parked `by=curator` BEFORE approval was pushed straight
# into the Builder queue with no points estimate and no Champion evaluation,
# and (b) a split tracker whose last child had just merged was re-promoted
# (#13635, the failure Guide's split-state gate exists for). Step 5 now runs
# the same two gates, in the same order, as guide.md -> check_and_unblock:
#   1. `loom-daemon forge parent split-state --parent "$blocked"` - any exit
#      but 1 removes ONLY `loom:blocked` (fail closed);
#   2. `was_previously_approved "$blocked"` - true restores `loom:issue`,
#      false removes only `loom:blocked` (back to curation/approval).
#
# Extract-and-execute (#7979), not a mirror: the `ALL_RESOLVED=true` branch
# and `was_previously_approved()` are lifted VERBATIM out of
# champion-pr-merge.md and run against stubbed `gh`, `loom-daemon` and
# post-comment.sh. The approval read is the REAL extracted function over
# canned label-event history, so "never approved" is driven by events, not by
# a canned `echo false`. The function text is also asserted byte-identical to
# guide.md's, so the two prompts cannot drift into divergent definitions.
#
# Hermetic: no network, no forge, no tokens.
#
# Usage:
#   ./.loom/scripts/tests/test-champion-pr-merge-unblock-gates.sh

# SC2034: blocked / PR_NUMBER / CLOSED_ISSUE / ALL_RESOLVED are read by the
# eval'd shipped branch. SC2016: the single-quoted needles are the literal
# text of the shipped code, not expansions.
# shellcheck disable=SC2034,SC2016

set -uo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS_DIR="$(cd "$TEST_DIR/.." && pwd)"
# Installed (.loom/scripts -> ../../.claude) vs. source (defaults/scripts ->
# ../.claude) layouts differ in depth; probe both (#6725).
if [[ -d "$SCRIPTS_DIR/../../.claude/commands/loom" ]]; then
    PROMPT_DIR="$(cd "$SCRIPTS_DIR/../../.claude/commands/loom" && pwd)"
else
    PROMPT_DIR="$(cd "$SCRIPTS_DIR/../.claude/commands/loom" && pwd)"
fi
CHAMPION_MD="$PROMPT_DIR/champion-pr-merge.md"
GUIDE_MD="$PROMPT_DIR/guide.md"

source "$TEST_DIR/lib/assert.sh"

if ! command -v jq >/dev/null 2>&1; then
    echo "SKIP: jq not available"
    exit 0
fi

# ---- extraction -------------------------------------------------------------
# Step 5's ```bash block: the first one after the "### Step 5:" heading
# (not Step 5.5's).
STEP5="$(awk -v m='### Step 5: Unblock Dependent Issues' '
    f == 0 && index($0, m) == 1 { f = 1; next }
    f == 1 && /^```bash$/  { f = 2; next }
    f == 2 && /^```$/      { exit }
    f == 2                 { print }
' "$CHAMPION_MD")"

# The ALL_RESOLVED=true branch: from its `if` line to the first `  fi` at the
# same indent (the nested split-gate `fi` sits one level deeper, at 4 spaces).
UNBLOCK_BRANCH="$(awk -v s='  if [ "$ALL_RESOLVED" = true ]; then' -v e='  fi' '
    $0 == s { f = 1 }
    f       { print }
    f && $0 == e { exit }
' <<<"$STEP5")"

extract_fn() { sed -n "/^$1() {\$/,/^}\$/p" "$2"; }
WPA_CHAMPION="$(extract_fn was_previously_approved "$CHAMPION_MD")"
WPA_GUIDE="$(extract_fn was_previously_approved "$GUIDE_MD")"

# ---- sandbox + forge stubs --------------------------------------------------
WORK="$(mktemp -d)" && trap 'rm -rf "$WORK"' EXIT
mkdir -p "$WORK/.loom/scripts" "$WORK/events"
cat >"$WORK/.loom/scripts/post-comment.sh" <<'EOF'
#!/usr/bin/env bash
# args: <number> --body <text>
echo "POST issue=$1" >>"$STUB_LOG"
printf '%s' "$3" >"${POST_BODY:-/dev/null}"
EOF
chmod +x "$WORK/.loom/scripts/post-comment.sh"

# Label-event history per issue (oldest-first, like the real endpoint).
# 42: approved, then parked - `loom:issue` was applied and later removed.
echo '[{"event":"labeled","label":{"name":"loom:curated"}},{"event":"labeled","label":{"name":"loom:issue"}},{"event":"unlabeled","label":{"name":"loom:issue"}},{"event":"labeled","label":{"name":"loom:blocked"}}]' >"$WORK/events/events-42.json"
# 1998: the #15942 shape - parked by the Curator before estimation/promotion;
# never carried `loom:issue`.
echo '[{"event":"labeled","label":{"name":"loom:triage"}},{"event":"labeled","label":{"name":"loom:blocked"}}]' >"$WORK/events/events-1998.json"
# 7: a split tracker that once carried `loom:issue` (an operator's accidental
# add/remove) - approval archaeology alone would promote it.
cp "$WORK/events/events-42.json" "$WORK/events/events-7.json"

gh() {
    case "${1:-} ${2:-}" in
        "issue edit") echo "EDIT $*" >>"$STUB_LOG" ;;
        "api --paginate")
            local path="" filter="" a
            local -a args=("$@")
            for ((a = 0; a < ${#args[@]}; a++)); do
                [[ "${args[a]}" == "--jq" ]] && filter="${args[a + 1]}"
            done
            path="${args[2]}"
            echo "API $path" >>"$STUB_LOG"
            [[ "$path" =~ ^repos/\{owner\}/\{repo\}/issues/([0-9]+)/events\?per_page=100$ ]] || { echo "unexpected gh api path: $path" >&2; return 99; }
            jq -r "$filter" "$WORK/events/events-${BASH_REMATCH[1]}.json" ;;
        *) echo "unexpected gh call: $*" >&2; return 99 ;;
    esac
}
loom-daemon() {
    case "${1:-} ${2:-} ${3:-}" in
        "forge parent split-state")
            [[ "${4:-}" == "--parent" ]] || { echo "unexpected split-state args: $*" >&2; return 99; }
            echo "SPLIT $5" >>"$STUB_LOG"
            echo "$SPLIT_OUT"
            return "$SPLIT_RC" ;;
        *) echo "unexpected loom-daemon: $*" >&2; return 99 ;;
    esac
}
export -f gh loom-daemon

# Run the extracted function + branch once for issue $1 with `split-state`
# answering rc $2 / stdout $3. Prints the branch's own output and the stub log.
run_unblock() {
    (
        cd "$WORK" || exit 1
        export STUB_LOG="$WORK/log"; : >"$STUB_LOG"
        export POST_BODY="$WORK/last_post"; : >"$POST_BODY"
        SPLIT_RC="$2" SPLIT_OUT="$3"
        blocked="$1" PR_NUMBER=2000 CLOSED_ISSUE=1957 ALL_RESOLVED=true
        eval "$WPA_CHAMPION"
        eval "$UNBLOCK_BRANCH"
        cat "$STUB_LOG"
    )
}
edits() { grep '^EDIT ' "$WORK/log" | sed 's/^EDIT //'; }
last_post() { cat "$WORK/last_post"; }

echo "=== test-champion-pr-merge-unblock-gates.sh ==="
echo

echo "Test 0: the shipped branch and function are extractable (this suite RUNS them, it does not mirror them)"
assert_contains "$STEP5" 'Checking for issues blocked by' "Step 5 block extracted"
assert_contains "$UNBLOCK_BRANCH" 'All dependencies resolved - unblocking' "ALL_RESOLVED=true branch extracted"
if [[ -n "$WPA_CHAMPION" ]]; then
    pass "was_previously_approved() is defined in champion-pr-merge.md"
else
    fail "was_previously_approved() is not defined in champion-pr-merge.md"
fi
echo

echo "Test 1: was_previously_approved is guide.md's definition, not a divergent variant"
assert_eq "$WPA_GUIDE" "$WPA_CHAMPION" "champion-pr-merge.md's was_previously_approved() is byte-identical to guide.md's"
echo

echo "Test 2: the branch runs both gates, split-state first"
assert_contains "$UNBLOCK_BRANCH" 'loom-daemon forge parent split-state --parent "$blocked"' "branch consults forge parent split-state"
assert_contains "$UNBLOCK_BRANCH" 'was_previously_approved "$blocked"' "branch consults was_previously_approved"
if [[ "${UNBLOCK_BRANCH%%loom-daemon forge parent split-state*}" != *was_previously_approved* ]]; then
    pass "split-state precedes the approval read"
else
    fail "was_previously_approved runs before split-state"
fi
echo

echo "Test 3: previously approved + not split -> loom:issue restored"
OUT=$(run_unblock 42 1 "NOT_SPLIT")
assert_eq "issue edit 42 --remove-label loom:blocked --add-label loom:issue" "$(edits)" "loom:blocked removed and loom:issue restored"
assert_contains "$OUT" "POST issue=42" "unblock comment posted"
assert_contains "$(last_post)" 'Restored `loom:issue`' "comment says loom:issue was restored"
echo

echo "Test 4: THE #15942 REGRESSION - parked by the Curator before approval, not split -> NO loom:issue"
OUT=$(run_unblock 1998 1 "NOT_SPLIT")
assert_eq "issue edit 1998 --remove-label loom:blocked" "$(edits)" "only loom:blocked is removed; the issue is not promoted"
assert_contains "$OUT" "POST issue=1998" "unblock comment posted"
assert_contains "$(last_post)" "re-enters curation/approval" "comment says it re-enters curation/approval"
assert_not_contains "$(last_post)" "Restored \`loom:issue\`" "comment does not claim a restore"
echo

echo "Test 5: THE #13635 REGRESSION - split tracker, children all closed, previously approved -> NO loom:issue"
OUT=$(run_unblock 7 0 "SPLIT_ALL_CLOSED #11 #12")
assert_eq "issue edit 7 --remove-label loom:blocked" "$(edits)" "only loom:blocked is removed; the tracker is not promoted"
assert_contains "$OUT" "POST issue=7" "unblock comment posted"
assert_contains "$(last_post)" "Not restoring \`loom:issue\`" "comment says loom:issue is not restored"
assert_contains "$(last_post)" "#11 #12" "comment names the closed children"
assert_not_contains "$OUT" "API " "the split gate decides first; the approval history is never read"
echo

echo "Test 6: split-state unreadable (any exit but 0/1) + previously approved -> fail closed, NO loom:issue"
OUT=$(run_unblock 42 2 "")
assert_eq "issue edit 42 --remove-label loom:blocked" "$(edits)" "loom:blocked still cleared, loom:issue not granted on an unreadable answer"
assert_contains "$OUT" "POST issue=42" "unblock comment posted"
assert_contains "$(last_post)" "not restored" "comment says loom:issue was not restored"
assert_not_contains "$OUT" "API " "an unreadable split answer never reaches the approval read"
echo

echo "Results: $TESTS_PASSED/$TESTS_RUN passed, $TESTS_FAILED failed"
[[ $TESTS_FAILED -eq 0 ]]
