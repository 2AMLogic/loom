#!/usr/bin/env bash
# test-commit-attribution.sh - Check and prompt-lint for issue #15113.
#
# A delegated commit credits the model that produced it (operator ruling
# 2026-12-02): exactly one `Co-authored-by` trailer naming the worker model,
# never the dispatching session's model when the two differ. Two surfaces:
#
#   1. defaults/docs/commit-attribution.md "Check before pushing" — the fenced
#      pre-push check, extracted and executed against fixture commits: the
#      credits that pass it, the ones it must list (none, two, another model),
#      a merge commit brought in from the base (skipped), an empty revision
#      set (never OK) and an unreadable one (non-zero, no verdict).
#   2. The brief contract, by its stable tokens on every shipped copy: the
#      sweep dispatch sites (Builder step 4, Doctor step 6, Mode C C1b) carry
#      the `Commit attribution (#15113):` sentence, and builder.md / doctor.md
#      read that sentence and point at the doc.
#
# Hermetic: reads files and a scratch git repo - no forge, network, or
# loom-daemon binary.

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
CMDS="$REPO_ROOT/defaults/.claude/commands/loom"
DOC="$REPO_ROOT/defaults/docs/commit-attribution.md"

source "$SCRIPT_DIR/lib/assert.sh"

for f in "$DOC" "$CMDS/sweep-wave-lifecycle.md" "$CMDS/sweep-mode-c-lifecycle.md" \
    "$CMDS/builder.md" "$CMDS/doctor.md" "$REPO_ROOT/defaults/docs/model-selection.md" \
    "$REPO_ROOT/defaults/.agents/skills/loom-builder/SKILL.md" \
    "$REPO_ROOT/defaults/.agents/skills/loom-doctor/SKILL.md"; do
    if [[ ! -f "$f" ]]; then
        echo -e "${RED}FAIL${NC}: missing $f" >&2
        exit 1
    fi
done

# section <file> <heading regex> <next-heading regex> - one heading's body.
section() {
    awk -v h="$2" -v n="$3" '
        $0 ~ h { f = 1; next }
        f && $0 ~ n { exit }
        f { print }
    ' "$1"
}

# has_regex <haystack> <ERE> <msg>
has_regex() {
    if grep -qE -- "$2" <<< "$1"; then pass "$3"; else fail "$3 (missing pattern: $2)"; fi
}

# ---------------------------------------------------------------- Group 1
echo "Test group 1: the pre-push check in defaults/docs/commit-attribution.md"

recipe="$(awk '
    /^## Check before pushing/ { s = 1 }
    s && /^```bash[[:space:]]*$/ { f = 1; next }
    f && /^```[[:space:]]*$/ { exit }
    f { print }
' "$DOC")"
if [[ -n "$recipe" ]]; then pass "doc: the check is a bash fence under 'Check before pushing'"; else fail "doc: no bash fence under 'Check before pushing'"; fi
has_regex "$recipe" '^REVS=\(' "doc: the check takes its revisions as the REVS array"
has_regex "$recipe" '^MODEL=' "doc: the check takes the worker model as MODEL"
has_regex "$recipe" '^lines=.*--no-merges .*trailers:key=Co-authored-by,valueonly,separator=%x7C' \
    "doc: the check reads Co-authored-by trailers and skips merge commits"

TMPROOT="$(mktemp -d)"
trap 'rm -rf "$TMPROOT"' EXIT
REPO="$TMPROOT/repo"
git init -q -b main "$REPO"
git -C "$REPO" config user.email t@example.invalid
git -C "$REPO" config user.name T
SONNET='Co-authored-by: Claude Sonnet 5.5 <noreply@anthropic.com>'
OPUS='Co-authored-by: Claude Opus 5.5 <noreply@anthropic.com>'
commit() { git -C "$REPO" commit -q --allow-empty -F -; }

# base <- the branch point; what a Builder's origin/main..HEAD excludes.
printf 'base\n' | commit
BASE="$(git -C "$REPO" rev-parse HEAD)"

# The credits that pass: one trailer naming the worker model, alone or in a
# trailer block with Loom-Issue:, and under either key spelling.
printf 'feat: one\n\nLoom-Issue: owner/repo#123\n%s\n' "$SONNET" | commit
ONE="$(git -C "$REPO" rev-parse HEAD)"
printf 'feat: cased key\n\nCo-Authored-By: Claude Sonnet 5.5 <noreply@anthropic.com>\n' | commit

# A side branch merged in: its commit is authored work and carries a credit;
# the merge commit itself is brought in from the base and carries none.
git -C "$REPO" checkout -q -b side "$BASE"
printf 'feat: side\n\n%s\n' "$SONNET" | commit
git -C "$REPO" checkout -q main
git -C "$REPO" merge -q --no-edit side
GOOD="$(git -C "$REPO" rev-parse HEAD)"
if grep -q ' ' <<< "$(git -C "$REPO" log -1 --format='%P' "$GOOD")"; then
    pass "fixture: the good range ends in a merge commit"
else
    fail "fixture: the good range was meant to end in a merge commit"
fi

# The credits the check must list.
printf 'feat: none\n' | commit
NONE="$(git -C "$REPO" rev-parse HEAD)"
printf 'feat: two\n\n%s\n%s\n' "$OPUS" "$SONNET" | commit
TWO="$(git -C "$REPO" rev-parse HEAD)"
printf 'feat: session model\n\n%s\n' "$OPUS" | commit
OTHER="$(git -C "$REPO" rev-parse HEAD)"

RC=0 OUT=""
# run_recipe <REVS array literal> <MODEL> - the doc's fence, verbatim but for
# its two inputs, run in the fixture repo. Sets OUT and RC.
run_recipe() {
    local body
    body="$(printf '%s\n' "$recipe" | sed -e "s|^REVS=.*|REVS=$1|" -e "s|^MODEL=.*|MODEL=$2|")"
    OUT="$(cd "$REPO" && bash -c "$body" 2>&1)"
    RC=$?
}

run_recipe "($BASE..$GOOD)" sonnet
assert_eq "0" "$RC" "builder range, every commit credits sonnet: exit 0"
assert_contains "$OUT" "OK: each of 3 commit(s)" "builder range: counts the three authored commits, not the merge"

run_recipe "($BASE..$GOOD)" "GLM 5.4"
assert_eq "2" "$RC" "an unset MODEL refuses instead of matching every commit"
assert_contains "$OUT" "MODEL is empty" "an unset MODEL says so"
run_recipe "($BASE..$GOOD)" "\"GLM 5.4\""
assert_eq "1" "$RC" "builder range checked against a model nobody ran on: exit 1"

run_recipe "($BASE..HEAD)" sonnet
assert_eq "1" "$RC" "range with none, two and another model: exit 1"
assert_contains "$OUT" "MISATTRIBUTED: 3 of 6 commit(s)" "range with bad credits: reports 3 of 6"
# The check prints abbreviated SHAs.
bad_re="^(${NONE:0:7}|${TWO:0:7}|${OTHER:0:7}) "
assert_eq "3" "$(grep -c -E "$bad_re" <<< "$OUT")" "range with bad credits: lists exactly the three bad commits"
assert_contains "$OUT" "${TWO:0:7} Claude Opus 5.5 <noreply@anthropic.com>|Claude Sonnet 5.5" "two trailers print joined by a separator"

# The Doctor's form: the claimed PR head..HEAD, run before the base update.
run_recipe "($GOOD..HEAD)" sonnet
assert_eq "1" "$RC" "doctor form, fixups with bad credits: exit 1"
assert_eq "3" "$(grep -c -E "$bad_re" <<< "$OUT")" "doctor form: lists the fixups only, not the commits below the claimed head"
run_recipe "($BASE..$ONE)" sonnet
assert_eq "0" "$RC" "doctor form, fixups that all credit the worker model: exit 0"

run_recipe "($GOOD..$GOOD)" sonnet
assert_eq "1" "$RC" "an empty revision set is never OK"
assert_contains "$OUT" "MISATTRIBUTED: 0 of 0" "an empty revision set reports 0 of 0"

run_recipe "($GOOD..no-such-ref)" sonnet
assert_eq "1" "$RC" "an unreadable revision set exits non-zero"
assert_not_contains "$OUT" "OK:" "an unreadable revision set prints no verdict"

# ---------------------------------------------------------------- Group 2
echo ""
echo "Test group 2: the brief contract on every shipped copy"
TOKEN='Commit attribution (#15113):'
SENTENCE='Commit attribution (#15113): the worker model for this dispatch is <worker model>; every commit you make carries exactly one Co-authored-by trailer crediting that model'
DOCTOR_BRIEF='the Doctor brief carries the same `Commit attribution (#15113):` sentence as a Builder brief'
DOCPATH='defaults/docs/commit-attribution.md'

BUILDER_STEP="$(section "$CMDS/sweep-wave-lifecycle.md" '^### 4[.] Builder phase' '^### 5[.] ')"
assert_contains "$BUILDER_STEP" "$SENTENCE" "sweep step 4: the Builder brief carries the attribution sentence"
assert_contains "$BUILDER_STEP" 'or `this session'"'"'s model (inherited)` when you pass none' \
    "sweep step 4: an inherited worker is named as this session's model"
assert_contains "$BUILDER_STEP" "never offer this session's line as the credit for a Builder on another model" \
    "sweep step 4: the session's line is never the credit for a Builder on another model"
DOCTOR_STEP="$(section "$CMDS/sweep-wave-lifecycle.md" '^### 6[.] Doctor phase' '^### 7[.] ')"
assert_contains "$DOCTOR_STEP" "$DOCTOR_BRIEF" "sweep step 6: the Doctor brief carries the attribution sentence"
assert_contains "$DOCTOR_STEP" 'the escalation rung or pin resolved above' \
    "sweep step 6: the Doctor's credit is the model it runs on, not its role default"
MODE_C="$(section "$CMDS/sweep-mode-c-lifecycle.md" '^#### C1b[.]' '^#### C1c[.]')"
assert_contains "$MODE_C" "$DOCTOR_BRIEF" "mode C C1b: the Doctor brief carries the attribution sentence"

assert_doc_contains "$DOC" "The trailer credits the worker model that produced the commit." \
    "doc: states the ruling - the worker model is the credit"
for f in "$CMDS/builder.md" "$REPO_ROOT/defaults/.agents/skills/loom-builder/SKILL.md"; do
    where="builder ($(basename "$(dirname "$f")"))"
    assert_doc_contains "$f" "\`$TOKEN\` sentence names" "$where: reads the worker model from the brief"
    assert_doc_contains "$f" "$DOCPATH" "$where: points at the attribution doc"
done
for f in "$CMDS/doctor.md" "$REPO_ROOT/defaults/.agents/skills/loom-doctor/SKILL.md"; do
    where="doctor ($(basename "$(dirname "$f")"))"
    assert_doc_contains "$f" "\`$TOKEN\` sentence names" "$where: reads the worker model from the brief"
    assert_doc_contains "$f" "$DOCPATH" "$where: points at the attribution doc"
    assert_doc_contains "$f" "credit the Builder's model and are not yours to change" \
        "$where: leaves the Builder's commits alone"
done
assert_doc_contains "$REPO_ROOT/defaults/docs/model-selection.md" "commit-attribution.md" \
    "model-selection.md: the resolved model is also the commit credit"

echo ""
echo "================================"
echo "Tests run:    $TESTS_RUN"
echo -e "Tests passed: ${GREEN}${TESTS_PASSED}${NC}"
if [[ $TESTS_FAILED -gt 0 ]]; then
    echo -e "Tests failed: ${RED}${TESTS_FAILED}${NC}"
    exit 1
fi
echo "All tests passed"
exit 0
