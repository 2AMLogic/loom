#!/usr/bin/env bash
# test-champion-merge-risk-self-release.sh - tests for Champion's merge-risk
# self-release (#12950): the `champion.mergeRisk.selfReleaseConfidence` key,
# the deterministic kept-set check that runs before any confidence, and the
# doc surfaces that must mention them.
#
# champion-pr-merge.md is prose an LLM executes, so this extracts the shipped
# `self_release_threshold`, `self_release_clears`, `kept_set_hit` and
# `KEPT_SET_PATTERNS` from it and drives them against stub `loom-daemon` / `gh`.
#
# Usage:
#   ./defaults/scripts/tests/test-champion-merge-risk-self-release.sh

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
SHADOW_MD="$PROMPT_DIR/champion-merge-risk-shadow.md"

# shellcheck source=lib/assert.sh
source "$TEST_DIR/lib/assert.sh"

SRC="$(mktemp)"
STUB_DIR="$(mktemp -d)"
trap 'rm -f "$SRC"; rm -rf "$STUB_DIR"' EXIT

# One definition of each, extracted verbatim from the prompt.
awk '/^KEPT_SET_PATTERNS=\(/{f=1} f{print} f&&/^\)/{exit}' "$CHAMPION_MD" >"$SRC"
for fn in self_release_threshold self_release_clears kept_set_hit self_release_record_valid self_release_premerge_gate; do
    awk -v fn="$fn" '$0 ~ "^"fn"\\(\\) \\{"{f=1} f{print} f&&/^}/{exit}' "$CHAMPION_MD" >>"$SRC"
done
for sym in 'KEPT_SET_PATTERNS=(' 'self_release_threshold() {' 'self_release_clears() {' 'kept_set_hit() {' 'self_release_record_valid() {' 'self_release_premerge_gate() {'; do
    grep -qF "$sym" "$SRC" && pass "$sym is shipped in champion-pr-merge.md" \
        || fail "$sym is shipped in champion-pr-merge.md"
done

# $1 = loom-daemon stub stdout, $2 = its exit code; $3 = confidence; prints
# "clear" or "hold".
clears() {
    printf '#!/usr/bin/env bash\nprintf "%%s" %q\nexit %s\n' "$1" "$2" >"$STUB_DIR/loom-daemon"
    chmod +x "$STUB_DIR/loom-daemon"
    PATH="$STUB_DIR:$PATH" bash -c "$(cat "$SRC")"'
if self_release_clears '"'$3'"'; then echo clear; else echo hold; fi'
}
thr() {
    printf '#!/usr/bin/env bash\nprintf "%%s" %q\nexit %s\n' "$1" "$2" >"$STUB_DIR/loom-daemon"
    chmod +x "$STUB_DIR/loom-daemon"
    PATH="$STUB_DIR:$PATH" bash -c "$(cat "$SRC")"'
self_release_threshold'
}

K='"key":"champion.mergeRisk.selfReleaseConfidence"'
assert_eq 0.9 "$(thr "{$K,\"found\":false,\"value\":null}" 1)" "key unset -> 0.9"
assert_eq 0.8 "$(thr "{$K,\"found\":true,\"value\":0.8}" 0)" "0.8 -> 0.8"
assert_eq 0.9 "$(thr "{$K,\"found\":true,\"value\":\"0.5\"}" 0)" "string -> 0.9"
assert_eq 0.9 "$(thr "{$K,\"found\":true,\"value\":0}" 0)" "0 (outside (0,1]) -> 0.9"
assert_eq 0.9 "$(thr "{$K,\"found\":true,\"value\":1.5}" 0)" "1.5 (outside (0,1]) -> 0.9"
assert_eq 0.9 "$(thr 'not json' 0)" "garbage -> 0.9"
assert_eq 0.9 "$(thr '' 2)" "verb failure -> 0.9"

UNSET="{$K,\"found\":false,\"value\":null}"
assert_eq clear "$(clears "$UNSET" 1 0.93)" "0.93 >= default 0.9 -> self-release"
assert_eq clear "$(clears "$UNSET" 1 0.9)" "0.9 == default 0.9 -> self-release"
assert_eq hold  "$(clears "$UNSET" 1 0.89)" "0.89 < default 0.9 -> hold"
assert_eq hold  "$(clears "$UNSET" 1 abc)" "non-numeric confidence -> hold"
assert_eq hold  "$(clears "$UNSET" 1 1.5)" "confidence above 1 -> hold"
assert_eq hold  "$(clears "$UNSET" 1 '')" "empty confidence -> hold"
assert_eq hold  "$(clears "{$K,\"found\":true,\"value\":1.0}" 0 1.0)" "threshold 1.0 disables self-release even at 1.0"
assert_eq clear "$(clears "{$K,\"found\":true,\"value\":0.7}" 0 0.75)" "lowered threshold 0.7 admits 0.75"

# Kept set: a stubbed `gh` prints the changed-file list.
hit() {
    printf '#!/usr/bin/env bash\nprintf "%%s" %q\nexit %s\n' "$1" "${2:-0}" >"$STUB_DIR/gh"
    chmod +x "$STUB_DIR/gh"
    PATH="$STUB_DIR:$PATH" bash -c "$(cat "$SRC")"'
if kept_set_hit 7; then echo hold; else echo free; fi'
}
assert_eq free "$(hit $'docs/guide.md\nREADME.md')" "docs-only PR touches no kept-set path"
assert_eq hold "$(hit $'docs/guide.md\ndefaults/scripts/merge-pr.sh')" "merge gate path -> kept set"
assert_eq hold "$(hit 'loom-daemon/src/tokens.rs')" "tokens -> kept set"
assert_eq hold "$(hit 'defaults/hooks/guard-destructive.sh')" "guard engine -> kept set"
assert_eq hold "$(hit 'scripts/install-loom.sh')" "installer -> kept set"
assert_eq hold "$(hit 'loom-daemon/src/auto_update.rs')" "roll/updater -> kept set"
assert_eq hold "$(hit 'loom-daemon/src/deep_clean.rs')" "destructive cleanup -> kept set"
assert_eq hold "$(hit 'loom-daemon/src/credential_preflight.rs')" "credential binding -> kept set"
assert_eq hold "$(hit 'db/migrations/0001.sql')" "migrations -> kept set"
assert_eq hold "$(hit '' 0)" "empty file list fails closed"
assert_eq hold "$(hit 'docs/a.md' 1)" "unreadable file list fails closed"

echo "--- Self-release record completeness (#16697) ---"
record_valid() {
    local body="$1"
    # shellcheck disable=SC2016
    BODY="$body" bash -c '
        source "$1"
        declare -F self_release_record_valid >/dev/null || { echo missing_fn; exit 0; }
        self_release_record_valid "$BODY"
        rc=$?
        if [ "$rc" -eq 0 ]; then echo valid
        elif [ "$rc" -eq 1 ]; then echo hold
        else echo "error($rc)"; fi
    ' _ "$SRC" 2>/dev/null
}
premerge_gate() {
    local flag="$1" body="$2"
    # shellcheck disable=SC2016
    FLAG="$flag" BODY="$body" bash -c '
        source "$1"
        declare -F self_release_premerge_gate >/dev/null || { echo missing_fn; exit 0; }
        self_release_premerge_gate "$FLAG" "$BODY"
        rc=$?
        if [ "$rc" -eq 0 ]; then echo allow
        elif [ "$rc" -eq 1 ]; then echo hold
        else echo "error($rc)"; fi
    ' _ "$SRC" 2>/dev/null
}

# Linked kicad-tools#9988 incident shape: standalone marker + prose with
# physical measurements, no numeric Confidence/threshold line.
# shellcheck disable=SC2016
KICAD_9988_BODY='**Champion merge review for Board 05 at `8274b2e74`.** The independent Judge approved this head after checking both front-copper rectangles and the regression control. Narrowing PWM_B in that control reopened 67 of the 161 sections.

<!-- champion:merge-risk-self-release -->
**Champion self-release.** I independently reran the native checks deferred in the review. KiCad reported zero violations and zero opens, and copper LVS bound 149 pads with zero mismatches. The plotted front and back masks each had a 0.0 mm² difference from the original control.

The manufacturer check returned 14 errors, 27 warnings and zero waivers.'

VALID_SELF_RELEASE_BLOCK='<!-- champion:merge-risk-self-release -->
**Champion self-release** (head 7743de6f):

- **Axis**: Judge review depth
- **Confidence**: 0.93 (threshold 0.9)
- **Evidence**: revertability: git revert -m 1 fully undoes it'

VALID_PREMERGE_BODY="**Champion Auto-Merge**

This PR meets all safety criteria for automatic merging:

- Judge approved (\`loom:pr\` label)
- All CI checks passing

$VALID_SELF_RELEASE_BLOCK

**Proceeding with merge...**"

# shellcheck disable=SC2016
NORMAL_PREMERGE_BODY='**Champion Auto-Merge**

This PR meets all safety criteria for automatic merging:

- Judge approved (`loom:pr` label)
- All CI checks passing

**Proceeding with merge...**'

assert_eq hold  "$(record_valid "$KICAD_9988_BODY")" "kicad-tools#9988 shape (marker + prose, no Confidence line) -> hold"
assert_eq valid "$(record_valid "$VALID_SELF_RELEASE_BLOCK")" "block with standalone marker, score and threshold -> valid"
assert_eq valid "$(record_valid "$VALID_PREMERGE_BODY")" "full pre-merge comment with embedded self-release block -> valid"
assert_eq valid "$(record_valid $'<!-- champion:merge-risk-self-release -->\n- **Confidence**: 0.9 (threshold 0.9)')" "score == threshold -> valid"
assert_eq valid "$(record_valid $'<!-- champion:merge-risk-self-release -->\n- **Confidence**: 1.0 (threshold 0.9)')" "score 1.0 with threshold 0.9 -> valid"
assert_eq valid "$(record_valid $'<!-- champion:merge-risk-self-release -->\n- **Confidence**: 0.75 (threshold 0.7)')" "lowered threshold 0.7 with score 0.75 -> valid"
assert_eq hold  "$(record_valid $'<!-- champion:merge-risk-self-release -->\n- **Confidence**: 0.93')" "score without threshold -> hold"
assert_eq hold  "$(record_valid $'<!-- champion:merge-risk-self-release -->\n- **Confidence**: 0.93 (threshold high)')" "non-numeric threshold -> hold"
assert_eq hold  "$(record_valid $'<!-- champion:merge-risk-self-release -->\n- **Confidence**: 1.0 (threshold 1.0)')" "threshold 1.0 (disabled) -> hold"
assert_eq hold  "$(record_valid $'<!-- champion:merge-risk-self-release -->\n- **Confidence**: 0.93 (threshold 0)')" "threshold 0 (outside (0,1)) -> hold"
assert_eq hold  "$(record_valid $'<!-- champion:merge-risk-self-release -->\n- **Confidence**: 0.93 (threshold 1.5)')" "threshold 1.5 (outside (0,1)) -> hold"
assert_eq hold  "$(record_valid $'<!-- champion:merge-risk-self-release -->\n- **Confidence**: 0.85 (threshold 0.9)')" "score below recorded threshold -> hold"
assert_eq hold  "$(record_valid $'<!-- champion:merge-risk-self-release -->\n- **Confidence**: high (threshold 0.9)')" "non-numeric confidence -> hold"
assert_eq hold  "$(record_valid $'<!-- champion:merge-risk-self-release -->\n- **Confidence**: 1.5 (threshold 0.9)')" "confidence above 1 -> hold"
assert_eq hold  "$(record_valid $'<!-- champion:merge-risk-self-release -->\n- **Confidence**: -0.1 (threshold 0.9)')" "negative confidence -> hold"
assert_eq hold  "$(record_valid $'- **Confidence**: 0.93 (threshold 0.9)')" "missing standalone marker -> hold"
assert_eq hold  "$(record_valid $'As noted, <!-- champion:merge-risk-self-release --> applies.\n- **Confidence**: 0.93 (threshold 0.9)')" "inline-quoted marker is not standalone -> hold"
assert_eq hold  "$(record_valid $'<!-- champion:merge-risk-self-release -->\n- **Confidence**: high\n- **Confidence**: 0.93 (threshold 0.9)')" "first Confidence line malformed (matches parse_confidence find_map) -> hold"

assert_eq allow "$(premerge_gate true "$VALID_PREMERGE_BODY")" "gate: SELF_RELEASE=true + valid complete record -> allow"
assert_eq hold  "$(premerge_gate true "$KICAD_9988_BODY")" "gate: SELF_RELEASE=true + kicad-tools#9988 missing score -> hold"
assert_eq hold  "$(premerge_gate true $'<!-- champion:merge-risk-self-release -->\n- **Confidence**: 0.93')" "gate: SELF_RELEASE=true + missing threshold -> hold"
assert_eq hold  "$(premerge_gate true "$NORMAL_PREMERGE_BODY")" "gate: SELF_RELEASE=true + body missing marker/confidence -> hold"
assert_eq allow "$(premerge_gate false "$NORMAL_PREMERGE_BODY")" "gate: SELF_RELEASE=false + normal pre-merge body -> allow"
assert_eq allow "$(premerge_gate false $'**Champion Auto-Merge**\n- Validates <!-- champion:merge-risk-self-release --> records')" "gate: SELF_RELEASE=false + inline prose mention of marker -> allow"
assert_eq hold  "$(premerge_gate false "$VALID_PREMERGE_BODY")" "gate: SELF_RELEASE=false + standalone marker -> hold (no other path posts marker)"
assert_eq hold  "$(premerge_gate false "$KICAD_9988_BODY")" "gate: SELF_RELEASE=false + kicad-tools#9988 standalone marker -> hold"

# Extract and execute Step 2's pre-merge body construction + gate + post-comment
# call directly from champion-pr-merge.md so wiring drift fails here.
STEP2_SNIP="$(mktemp)"
STEP2_RUN_DIR="$(mktemp -d)"
trap 'rm -f "$SRC" "$STEP2_SNIP"; rm -rf "$STUB_DIR" "$STEP2_RUN_DIR"' EXIT
awk '/^PRE_MERGE_BODY=\$\(cat <<EOF/{f=1} f{print} f&&/^}$/{exit}' "$CHAMPION_MD" >"$STEP2_SNIP"
if grep -qF 'self_release_premerge_gate' "$STEP2_SNIP" && grep -qF 'post-comment.sh' "$STEP2_SNIP"; then
    pass "Step 2 extracts PRE_MERGE_BODY + self_release_premerge_gate before post-comment.sh"
else
    fail "Step 2 extracts PRE_MERGE_BODY + self_release_premerge_gate before post-comment.sh"
fi

mkdir -p "$STEP2_RUN_DIR/.loom/scripts"
cat >"$STEP2_RUN_DIR/.loom/scripts/post-comment.sh" <<'EOF'
#!/usr/bin/env bash
printf '%s' "$*" > "$POST_LOG"
EOF
chmod +x "$STEP2_RUN_DIR/.loom/scripts/post-comment.sh"

run_step2() {
    local sr="$1" block="$2"
    local log="$STEP2_RUN_DIR/posted.log"
    rm -f "$log"
    # shellcheck disable=SC2016
    local rc=0
    (
        cd "$STEP2_RUN_DIR" || exit 2
        POST_LOG="$log" \
        PR_NUMBER=9988 TOTAL_LINES=10 ADDITIONS=6 DELETIONS=4 \
        CRITICAL_BULLET="No critical files modified" RESYNC_BULLET="" \
        HOURS_AGO=0 CI_STATUS="All CI checks passing" \
        HOLD_REVERSAL_BLOCK="" SELF_RELEASE="$sr" SELF_RELEASE_BLOCK="$block" \
        bash -c 'source "$1"; source "$2"' _ "$SRC" "$STEP2_SNIP" >/dev/null 2>&1
    ) || rc=$?
    local posted="no"
    [[ -f "$log" ]] && posted="yes"
    echo "rc=${rc},posted=${posted}"
}

assert_eq "rc=1,posted=no"  "$(run_step2 true "$KICAD_9988_BODY")" "Step 2: kicad-tools#9988 missing score neither posts marker nor proceeds to merge"
assert_eq "rc=1,posted=no"  "$(run_step2 true $'<!-- champion:merge-risk-self-release -->\n- **Confidence**: 0.93')" "Step 2: missing threshold neither posts marker nor proceeds to merge"
assert_eq "rc=0,posted=yes" "$(run_step2 true "$VALID_SELF_RELEASE_BLOCK")" "Step 2: valid score + threshold posts comment and allows merge"
assert_eq "rc=0,posted=yes" "$(run_step2 false "")" "Step 2: normal merge (SELF_RELEASE=false) posts comment as usual"
assert_eq "rc=1,posted=no"  "$(run_step2 false "$VALID_SELF_RELEASE_BLOCK")" "Step 2: SELF_RELEASE=false refuses to post standalone marker"

echo "--- Doc pins ---"
for f in "$CHAMPION_MD" "$CHAMPION_REF_MD"; do
    if grep -q 'champion.mergeRisk.selfReleaseConfidence' "$f" && grep -q 'champion:merge-risk-self-release' "$f"; then
        pass "$(basename "$f") documents the key and the marker"
    else
        fail "$(basename "$f") documents the key and the marker"
    fi
done
grep -q 'park-record decision' "$CHAMPION_MD" && pass "prompt exports confidence and outcome" \
    || fail "prompt exports confidence and outcome"
grep -q 'not the confidence\|not the shadow score\|Not the shadow score\|also \*\*not\*\* the confidence' "$SHADOW_MD" \
    && pass "shadow doc says the score is not the confidence" \
    || fail "shadow doc says the score is not the confidence"

echo
echo "Results: $TESTS_PASSED/$TESTS_RUN passed, $TESTS_FAILED failed"
[[ $TESTS_FAILED -eq 0 ]] || exit 1
