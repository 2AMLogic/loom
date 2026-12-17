#!/usr/bin/env bash
# test-champion-resync-waiver.sh - Regression tests for the Champion resync
# waiver (#13096): a `chore(loom): resync installed Loom to vX` PR passes the
# merge-risk kept-set hold only when every changed kept-set file has the same
# blob SHA as its defaults/ counterpart at tag vX. Newly mapped Repo Skills
# reference guides require a base pin and hold on head-only merge writes.
#
# The rules live once, in loom-daemon (fleet_sync/workspace_resync/waiver.rs,
# unit-tested there; #13487). champion-pr-merge.md is prose an LLM executes, so
# this extracts the real resync_waiver_eval wrapper from it and runs it against
# a stubbed `loom-daemon forge resync-waiver`. Only an explicit release waiver
# authorizes a head-pinned merge. Content-only evidence holds. #15867: on a
# hold, the proof's stderr reason (`not a resync PR`) reaches the hold text.
#
# Usage:
#   ./.loom/scripts/tests/test-champion-resync-waiver.sh

set -uo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS_DIR="$(cd "$TEST_DIR/.." && pwd)"
if [[ -d "$SCRIPTS_DIR/../../.claude/commands/loom" ]]; then
    PROMPT_DIR="$(cd "$SCRIPTS_DIR/../../.claude/commands/loom" && pwd)"
else
    PROMPT_DIR="$(cd "$SCRIPTS_DIR/../.claude/commands/loom" && pwd)"
fi
CHAMPION_MD="$PROMPT_DIR/champion-pr-merge.md"
CHAMPION_REF_MD="$PROMPT_DIR/champion-reference.md"

# shellcheck source=lib/assert.sh
source "$TEST_DIR/lib/assert.sh"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
export TMPDIR="$WORK/tmp"
mkdir -p "$TMPDIR" "$WORK/repo"
git init -q -b main "$WORK/repo"
cd "$WORK/repo" || exit 1
source "$TEST_DIR/lib/champion-merge-pass.sh"
CHAMPION_STATE_DIR=$(champion_test_state_dir) || exit 1
trap 'rm -rf "$WORK" "$CHAMPION_STATE_DIR"' EXIT
CHAMPION_KEY=${CHAMPION_STATE_DIR##*/}

# --- extract the shipped code -------------------------------------------------
SRC="$WORK/src.sh"
awk '/^champion_record_merge_decision\(\) \{/{f=1} f{print} f&&/^}/{exit}' "$CHAMPION_MD" >"$SRC"
awk '/^resync_waiver_eval\(\) \{/{f=1} f{print} f&&/^}/{exit}' "$CHAMPION_MD" >>"$SRC"
if grep -q "resync_waiver_eval" "$SRC"; then pass "extracted resync_waiver_eval from champion-pr-merge.md"; else fail "could not extract resync_waiver_eval"; fi
assert_not_contains "$(cat "$SRC")" "gh api" "the wrapper holds no second copy of the rules (no forge reads)"

# --- loom-daemon stub -----------------------------------------------------------
STUB="$WORK/loom-daemon"
cat >"$STUB" <<'STUBEOF'
#!/usr/bin/env bash
case "$*" in
    "champion-hold classify "*) echo "LOOM-CHAMPION-HOLD state=clear pr=7 detail=-"; exit 0 ;;
    "forge merge-queue step "*) echo "$*" >> "$TEST_WRITES"; echo LOOM-MERGE-QUEUE-DIRECT; exit 0 ;;
esac
[ "$1 $2" = "forge resync-waiver" ] || exit 2
[ -f "$FX/stdout" ] && cat "$FX/stdout"
[ -f "$FX/stderr" ] && cat "$FX/stderr" >&2
exit "$(cat "$FX/rc" 2>/dev/null || echo 0)"
STUBEOF
chmod +x "$STUB"

# Exercise the pass allocation from the live PR-facts block as well.
awk '/^PASS_DIR=\$\(mktemp -d /{on=1} on{print} /^echo "CHAMPION_PASS=/{exit}' "$CHAMPION_MD" > "$WORK/start-pass.sh"
new_pass() {
    local facts
    facts=$(jq -n --arg head "$PROOF_HEAD" '{head:{sha:$head}}') || return 1
    # Supply the same loop and inputs as the installed block.
    P="$facts" CHAMPION_KEY="$CHAMPION_KEY" bash -c '
        for PR_NUMBER in "${@:2}"; do source "$1"; done
    ' _ "$WORK/start-pass.sh" 7 | sed -n 's/^CHAMPION_PASS=\([^ ]*\) .*/\1/p'
}
new_fx() { FX="$(mktemp -d "$WORK/fx.XXXXXX")"; }
# run_eval [bin]: prints "<RESULT>|<TAG>|<RECORD>|<REASON>"
run_eval() {
    local token=${EVAL_PASS:-$(new_pass)}
    CHAMPION_PASS="$token" FX="$FX" LOOM_DAEMON_BIN="${1:-$STUB}" bash -c '
        set -u
        PR_NUMBER=7
        source "'"$SRC"'"
        resync_waiver_eval
        printf "%s|%s|%s|%s" "$RESYNC_WAIVER_RESULT" "$RESYNC_WAIVER_TAG" "$RESYNC_WAIVER_RECORD" "$RESYNC_WAIVER_REASON"
    '
}
result_of() { printf '%s' "${1%%|*}"; }
reason_of() { printf '%s' "${1##*|}"; }

echo "--- a content-only answer ---"
new_fx
PROOF_HEAD=1111111111111111111111111111111111111111
PROOF_BASE=2222222222222222222222222222222222222222
echo 3 >"$FX/rc"
printf 'RESYNC_WAIVER=CONTENT_VERIFIED\nRESYNC_WAIVER_TAG=v0.19.1209\nRESYNC_WAIVER_RECORD=.loom/scripts/spawn-claude.sh: aaa111\nRESYNC_WAIVER_RECORD=.loom/scripts/guard-foo.sh: bbb222\n' >"$FX/stdout"
printf 'RESYNC_WAIVER_HEAD=%s\nRESYNC_WAIVER_BASE=%s\n' "$PROOF_HEAD" "$PROOF_BASE" >>"$FX/stdout"
out="$(run_eval)"
assert_eq "NOT ELIGIBLE" "$(result_of "$out")" "a read-only proof cannot authorize a head-only merge"
assert_contains "$out" "|v0.19.1209|" "the tag is carried through"
assert_contains "$out" ".loom/scripts/spawn-claude.sh: aaa111" "the record lists each file with its blob SHA"
assert_contains "$out" ".loom/scripts/guard-foo.sh: bbb222" "the record lists every kept-set file"
assert_contains "$(reason_of "$out")" "cannot enforce the proven base" "a successful content proof explains the protected hold"

echo "--- everything else fails closed ---"
sed -i.bak '/^RESYNC_WAIVER_BASE=/d' "$FX/stdout"
assert_eq "NOT ELIGIBLE" "$(result_of "$(run_eval)")" "a content proof without the required base holds"
new_fx; printf 'RESYNC_WAIVER=NOT_ELIGIBLE\n' >"$FX/stdout"; echo 1 >"$FX/rc"
assert_eq "NOT ELIGIBLE" "$(result_of "$(run_eval)")" "a NOT_ELIGIBLE answer holds"
new_fx; printf 'RESYNC_WAIVER=ELIGIBLE\nRESYNC_WAIVER_TAG=v1.2.3\nRESYNC_WAIVER_RECORD=a: b\n' >"$FX/stdout"; echo 1 >"$FX/rc"
assert_eq "NOT ELIGIBLE" "$(result_of "$(run_eval)")" "ELIGIBLE text with a non-zero exit holds"
new_fx; printf 'RESYNC_WAIVER=ELIGIBLE\n' >"$FX/stdout"
assert_eq "NOT ELIGIBLE" "$(result_of "$(run_eval)")" "ELIGIBLE without a tag or record holds"
new_fx; printf 'something else\n' >"$FX/stdout"
assert_eq "NOT ELIGIBLE" "$(result_of "$(run_eval)")" "unrecognised output holds"
new_fx
assert_eq "NOT ELIGIBLE" "$(result_of "$(run_eval "$WORK/no-such-daemon")")" "a missing binary holds"
new_fx; echo 2 >"$FX/rc"
assert_eq "NOT ELIGIBLE" "$(result_of "$(run_eval)")" "a daemon that predates the verb (clap exit 2) holds"

echo "--- the hold text states the proof's reason (#15867) ---"
# The proof prints WHY on stderr (`not a resync PR`, a file outside the install
# set, a failed read). The wrapper sent it to /dev/null, so a `chore: resync
# installed Loom surfaces` PR could only be held as "exit 1" and an operator
# could not tell an ineligible title from an off-surface file.
new_fx; printf 'RESYNC_WAIVER=NOT_ELIGIBLE\n' >"$FX/stdout"; printf 'not a resync PR\n' >"$FX/stderr"; echo 1 >"$FX/rc"
out="$(run_eval)"
assert_eq "NOT ELIGIBLE" "$(result_of "$out")" "a NOT_ELIGIBLE proof with a reason holds"
assert_contains "$out" "waiver proof did not hold (exit 1)" "the exit is still reported"
assert_contains "$out" "not a resync PR" "the proof's own stderr reason is kept"
new_fx; printf 'RESYNC_WAIVER=NOT_ELIGIBLE\n' >"$FX/stdout"; printf '.github/labels.yml is outside the Loom install set\n' >"$FX/stderr"; echo 1 >"$FX/rc"
assert_contains "$(run_eval)" ".github/labels.yml is outside the Loom install set" "an off-install-set file is named in the reason"
new_fx; echo 2 >"$FX/rc"; printf "error: unrecognized subcommand 'resync-waiver'\n\nUsage: loom-daemon forge <COMMAND> [OPTIONS]\n" >"$FX/stderr"
out="$(run_eval)"
assert_contains "$out" "unrecognized subcommand" "an older daemon's clap error is surfaced"
assert_not_contains "$out" "Usage: loom-daemon" "only the first line of stderr is kept, not the usage text"
new_fx; printf 'RESYNC_WAIVER=NOT_ELIGIBLE\n' >"$FX/stdout"; echo 1 >"$FX/rc"
assert_eq "waiver proof did not hold (exit 1)" "$(reason_of "$(run_eval)")" "an empty stderr keeps the bare-exit reason"
new_fx; printf 'RESYNC_WAIVER=NOT_ELIGIBLE\n' >"$FX/stdout"; printf '\n\nfirst non-empty line\n' >"$FX/stderr"; echo 1 >"$FX/rc"
assert_contains "$(run_eval)" "first non-empty line" "leading blank stderr lines are skipped"
assert_not_contains "$(cat "$SRC")" "2>/dev/null) || rc" "the proof's stderr is no longer discarded"

# The #13486 (tests/ exemption) and #13435 (Repo Skills) cases now run against the native proof:
# see fleet_sync/tests/workspace_resync_waiver.rs.

echo "--- the waiver survives into a fresh Step 3 shell ---"
# Both shells run in the scratch Git repository. Step 3 receives only the pass
# token and PR number. Any attempted queue grant or direct write is observable.
awk '/^```bash$/{b=""; on=1; next} /^```$/{if(on && b~/Attempting to merge PR/){printf "%s",b;exit} on=0} on{b=b $0 "\n"}' "$CHAMPION_MD" > "$WORK/step3.sh"
mkdir -p .loom/scripts
cat > .loom/scripts/merge-pr.sh <<'MERGE'
#!/usr/bin/env bash
echo "merge $*" >> "$TEST_WRITES"
MERGE
chmod +x .loom/scripts/merge-pr.sh
export TEST_WRITES="$WORK/writes"
consume() {
    : > "$TEST_WRITES"
    PATH="$WORK:$PATH" bash "$WORK/step3.sh" "${2:-7}" "${1:-}" 2>&1
}
new_fx
echo 3 >"$FX/rc"
printf 'RESYNC_WAIVER=CONTENT_VERIFIED\nRESYNC_WAIVER_TAG=v1.2.3\nRESYNC_WAIVER_RECORD=a: b\nRESYNC_WAIVER_HEAD=%s\nRESYNC_WAIVER_BASE=%s\n' "$PROOF_HEAD" "$PROOF_BASE" >"$FX/stdout"
waived=$(new_pass)
ordinary=$(new_pass)
EVAL_PASS="$waived" run_eval >/dev/null
pass_dir="$CHAMPION_STATE_DIR/pass-pr-7.$waived"
assert_eq "base-required $PROOF_HEAD $PROOF_BASE" "$(cat "$pass_dir/decision")" "the waiver decision binds both revisions"
record_ordinary() {
    PR_NUMBER=7 CHAMPION_PASS="$1" bash -c 'source "$1"; champion_record_merge_decision ordinary "$2"' _ "$SRC" "$PROOF_HEAD"
}
record_ordinary "$ordinary" || fail "ordinary decision producer failed"
if record_ordinary "$waived" 2>/dev/null; then fail "waiver was overwritten"; else pass "a retry cannot replace a waiver with an ordinary decision"; fi
out=$(consume "$waived")
assert_contains "$out" "Kept-set hold applies" "a fresh shell retains the protected hold"
assert_eq "" "$(cat "$TEST_WRITES")" "waiver reaches neither head-only merge operation"
out=$(consume "$ordinary")
assert_contains "$out" "rc=0" "an independent ordinary evaluation can merge"
assert_eq "$(printf 'forge merge-queue step 7 --approved-sha %s\nmerge 7 --auto --expected-head %s' "$PROOF_HEAD" "$PROOF_HEAD")" "$(cat "$TEST_WRITES")" "both ordinary writes use the evaluated head"

# The standing release waiver and its evidence survive into the fresh shell.
new_fx
printf 'RESYNC_WAIVER=ELIGIBLE\nRESYNC_WAIVER_TAG=v1.2.3\nRESYNC_WAIVER_RECORD=a: b\nRESYNC_WAIVER_HEAD=%s\nRESYNC_WAIVER_BASE=%s\n' "$PROOF_HEAD" "$PROOF_BASE" >"$FX/stdout"
assert_eq "NOT ELIGIBLE" "$(result_of "$(run_eval)")" "an old producer with ambiguous ELIGIBLE and both revisions holds"
sed -i.bak '1a\
RESYNC_WAIVER_PIN=head
' "$FX/stdout"
release_pass=$(new_pass)
assert_eq "ELIGIBLE" "$(result_of "$(EVAL_PASS=$release_pass run_eval)")" "a standing head waiver clears the kept-set entry"
out=$(consume "$release_pass")
assert_contains "$out" "rc=0" "Step 3 accepts the recorded release waiver"
assert_contains "$(cat "$TEST_WRITES")" "merge 7 --auto --expected-head $PROOF_HEAD" "the release merge is pinned to the evaluated head"

# Read the actual Step 2 decision in another shell before posting its comment.
awk '/^PASS_HEAD=\$\(cat "\$PASS_DIR\/head"/{on=1} /^PR_DATA=/{on=0} on{print}' "$CHAMPION_MD" > "$WORK/comment-decision.sh"
comment_bullet() {
    PASS_DIR="$CHAMPION_STATE_DIR/pass-pr-7.$1" bash -c '
        source "$1" && printf "%s\n" "$RESYNC_BULLET"
    ' _ "$WORK/comment-decision.sh"
}
bullet=$(comment_bullet "$release_pass")
assert_contains "$bullet" 'champion:resync-waiver tag=v1.2.3' "Step 2 reads the release tag from this pass"
assert_contains "$bullet" '  - a: b' "Step 2 reads the verified blob record in a fresh shell"
assert_eq "" "$(comment_bullet "$ordinary")" "an ordinary decision makes no waiver claim"
if comment_bullet "$waived" >/dev/null; then fail "content-only proof reached the merge comment"; else pass "Step 2 holds on a content-only proof"; fi

assert_blocked() {
    local result
    result=$(consume "$@")
    assert_contains "$result" "CHAMPION-WAIVER-PROOF-MISSING" "missing or invalid pass record holds (PR ${2:-7}, pass ${1:-absent})"
    assert_eq "" "$(cat "$TEST_WRITES")" "invalid decision reaches neither merge path"
}
assert_blocked
assert_blocked "$ordinary" 8
new_fx; echo 1 > "$FX/rc"
refused=$(new_pass)
EVAL_PASS="$refused" run_eval >/dev/null
assert_blocked "$refused"
assert_eq "base-required $PROOF_HEAD $PROOF_BASE" "$(cat "$pass_dir/decision")" "another pass's refusal leaves the first proof intact"
printf 'base-required %s\n' "$PROOF_HEAD" > "$pass_dir/decision"
assert_blocked "$waived"
rm "$pass_dir/decision"
RESYNC_WAIVER_RESULT=ELIGIBLE assert_blocked "$waived"
touch -t 202001010000 "$CHAMPION_STATE_DIR/pass-pr-7.$ordinary/head"
assert_blocked "$ordinary"

echo "--- docs ---"
assert_doc() { assert_contains "$(cat "$1")" "$2" "$3"; }
assert_doc "$CHAMPION_MD" "Resync waiver for the kept-set hold (#13096)" "champion-pr-merge.md documents the waiver"
assert_doc "$CHAMPION_MD" "KEPT_SET_PATTERNS\` stays hardcoded" "doc states the floor stays hardcoded"
assert_doc "$CHAMPION_MD" "compared byte-for-byte like any kept-set file (#13486)" "champion-pr-merge.md documents the tests/ exemption"
assert_doc "$CHAMPION_REF_MD" "Bump Repo Skills <from> -> <X.Y.Z>" "champion-reference.md documents the Repo Skills variant"
assert_doc "$CHAMPION_REF_MD" "Resync waiver (#13096)" "champion-reference.md documents the waiver"
assert_doc "$CHAMPION_MD" "Step 3b: Close Superseded Resync PRs" "champion-pr-merge.md closes superseded resyncs"
assert_doc "$CHAMPION_MD" 'hold under the kept set and cite' "the hold bullet is told to cite the waiver reason"
assert_doc "$CHAMPION_MD" '$RESYNC_WAIVER_REASON` verbatim in the hold bullet' "the reason is cited verbatim, not restated as a bare exit (#15867)"
assert_doc "$CHAMPION_MD" "not a resync PR" "the doc names the reason an ineligible title gets (#15867)"

assert_doc "$CHAMPION_MD" "CHAMPION-WAIVER-PROOF-MISSING" "Step 3 holds a granted waiver whose proof is unreadable"

echo
echo "Results: $TESTS_PASSED/$TESTS_RUN passed, $TESTS_FAILED failed"
[[ $TESTS_FAILED -eq 0 ]] || exit 1
