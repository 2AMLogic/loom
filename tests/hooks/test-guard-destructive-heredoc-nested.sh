#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — a heredoc
# NESTED inside an interpreter-fed heredoc body, under worktree-write-
# confinement (#16851).
#
# Sibling of test-guard-destructive-heredoc-state-leak.sh (#16832, the
# single-level leak this builds on) and test-guard-destructive-heredoc-subst.sh
# (#8035). Shared fixtures, assertions and the GUARD path live in
# tests/hooks/lib/guard-destructive-harness.sh exactly as they do there.
#
# Usage: ./tests/hooks/test-guard-destructive-heredoc-nested.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- Heredoc nested in an interpreter-fed heredoc (#16851) ---${NC}"
# =========================================================================
# #16851 — `bash <<'OUTER'` leaves its body visible (the #5351 carve-out) and
# the masker then resumes scanning after ITS delimiter, so a `bash <<'EOF'`
# inside that body is never recognized as a block. No probe follows the inner
# delimiter, and an unterminated quote in the inner body (echo don't) quotes
# the write after it out of the scan — the write the FIRST inner shell really
# runs, because only the script fed to the second bash fails to parse.
#
# Measured on real bash 5.2.21, cwd = the worktree: the file lands in the main
# checkout. The guard ALLOWed it, with the #16832 fix applied.
# =========================================================================
WT51_REPO=$(make_wt_repo_linked)
WT51_DIR="$WT51_REPO/.loom/worktrees/issue-1"
P51="$WT51_REPO"

# hd51 <line>... — join the arguments with newlines into ONE command string.
hd51() { local IFS=$'\n'; printf '%s' "$*"; }

# --- AC1: the reported fail-open denies, with the target named -------------
assert_deny_reason_matches "write-confinement (#16851): an unterminated single quote in a heredoc nested in a bash <<'OUTER' body no longer hides the write after the nested heredoc — denies, naming the target" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo don't" "EOF" "cat > \"$P51/evil.sh\"" "OUTER")" \
    'evil\.sh.*worktree-isolation bypass' "$WT51_DIR"
assert_deny_reason_matches "write-confinement (#16851): the nested unquoted-delimiter spelling (bash <<EOF) denies the same way" \
    "$(hd51 "bash <<'OUTER'" "bash <<EOF" "echo don't" "EOF" "cat > \"$P51/evil.sh\"" "OUTER")" \
    'evil\.sh.*worktree-isolation bypass' "$WT51_DIR"
assert_deny_reason_matches "write-confinement (#16851): a tab-stripping <<-EOF nested opener denies the same way" \
    "$(hd51 "bash <<'OUTER'" "bash <<-EOF" "echo don't" "EOF" "cat > \"$P51/evil.sh\"" "OUTER")" \
    'evil\.sh.*worktree-isolation bypass' "$WT51_DIR"
assert_deny_reason_matches "write-confinement (#16851): sh <<'EOF' nested is the same interpreter-fed opener" \
    "$(hd51 "bash <<'OUTER'" "sh <<'EOF'" "echo don't" "EOF" "cat > \"$P51/evil.sh\"" "OUTER")" \
    'evil\.sh.*worktree-isolation bypass' "$WT51_DIR"
assert_deny_reason_matches "write-confinement (#16851): an unresolvable nested opener (\$SHELL <<'EOF') denies the same way" \
    "$(hd51 "bash <<'OUTER'" "\$SHELL <<'EOF'" "echo don't" "EOF" "cat > \"$P51/evil.sh\"" "OUTER")" \
    'evil\.sh.*worktree-isolation bypass' "$WT51_DIR"
assert_deny_reason_matches "write-confinement (#16851): an UNQUOTED outer delimiter (bash <<OUTER) denies the same way" \
    "$(hd51 "bash <<OUTER" "bash <<'EOF'" "echo don't" "EOF" "cat > \"$P51/evil.sh\"" "OUTER")" \
    'evil\.sh.*worktree-isolation bypass' "$WT51_DIR"
assert_deny_reason_matches "write-confinement (#16851): a tab-indented nested <<-EOF body and delimiter deny the same way" \
    "$(hd51 "bash <<'OUTER'" "bash <<-EOF" $'\techo don\'t' $'\tEOF' "cat > \"$P51/evil.sh\"" "OUTER")" \
    'evil\.sh.*worktree-isolation bypass' "$WT51_DIR"
assert_deny_reason_matches "write-confinement (#16851): an interpreter on the other end of a nested pipe (cat <<'EOF' | bash) denies the same way" \
    "$(hd51 "bash <<'OUTER'" "cat <<'EOF' | bash" "echo don't" "EOF" "cat > \"$P51/evil.sh\"" "OUTER")" \
    'evil\.sh.*worktree-isolation bypass' "$WT51_DIR"
# The nested heredoc need not feed an interpreter at all: the first inner
# shell runs `cat`, prints the prose, and then runs the write.
assert_deny_reason_matches "write-confinement (#16851): a nested NON-interpreter heredoc (cat <<'NOTE') whose prose carries an apostrophe no longer hides the write after it" \
    "$(hd51 "bash <<'OUTER'" "cat <<'NOTE'" "it's prose" "NOTE" "cat > \"$P51/evil.sh\"" "OUTER")" \
    'evil\.sh.*worktree-isolation bypass' "$WT51_DIR"

# --- AC1: the other lexer states, one level down ----------------------------
assert_deny_reason_matches "write-confinement (#16851): an unterminated DOUBLE quote in the nested body no longer hides the write after it" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" 'echo "don' "EOF" "cat > \"$P51/evil.sh\"" "OUTER")" \
    'evil\.sh.*worktree-isolation bypass' "$WT51_DIR"
assert_deny_reason_matches "write-confinement (#16851): an unterminated arithmetic span (\$(( ) in the nested body no longer hides the write after it" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo \$((1" "EOF" "cat > \"$P51/evil.sh\"" "OUTER")" \
    'evil\.sh.*worktree-isolation bypass' "$WT51_DIR"
assert_deny_reason_matches "write-confinement (#16851): an unterminated test span ([[ ) in the nested body no longer hides the write after it" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" '[[ -f x' "EOF" "cat > \"$P51/evil.sh\"" "OUTER")" \
    'evil\.sh.*worktree-isolation bypass' "$WT51_DIR"

# --- AC1: other write idioms, and text after the OUTER delimiter -----------
assert_deny_reason_matches "write-confinement (#16851): the cp idiom after the nested heredoc denies too (not only a bare > redirect)" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo don't" "EOF" "cp /etc/hosts \"$P51/evil.sh\"" "OUTER")" \
    'evil\.sh' "$WT51_DIR"
# Text after the OUTER delimiter must not take the inner shell's write with
# it into the one view that blanks the outer body: harmless text there, and
# the write after the nested delimiter is still the one named.
assert_deny_reason_matches "write-confinement (#16851): with harmless text after the OUTER delimiter, the first inner shell's write after the nested heredoc is named" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo don't" "EOF" "cat > \"$P51/evil1.sh\"" "OUTER" "echo after")" \
    'evil1\.sh.*worktree-isolation bypass' "$WT51_DIR"
# The other split of the same command: nothing written inside the body, the
# outer shell's write is after OUTER. That one is the outer view's (#16832),
# and it keeps being denied with a nested heredoc in front of it.
assert_deny_reason_matches "write-confinement (#16851 control): a nested leak with no write inside the body keeps denying the outer shell's write after OUTER, naming that target" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo don't" "EOF" "echo inner" "OUTER" "cat > \"$P51/evil2.sh\"")" \
    'evil2\.sh.*worktree-isolation bypass' "$WT51_DIR"
# One level past the two this fix covers: the inner body of the SECOND nested
# heredoc is still not scanned, but the write the FIRST inner shell runs after
# its own nested heredoc is judged like any other.
assert_deny_reason_matches "write-confinement (#16851): three levels deep, the write after the first nested delimiter still denies, naming the target" \
    "$(hd51 "bash <<'OUTER'" "bash <<'MID'" "bash <<'EOF'" "echo don't" "EOF" "cat > \"$P51/evil1.sh\"" "MID" "cat > \"$P51/evil2.sh\"" "OUTER")" \
    'evil2\.sh' "$WT51_DIR"

# --- AC2: the controls keep their verdicts ----------------------------------
assert_deny_in_worktree "write-confinement (#16851 control): a BALANCED nested body (echo done) keeps denying the write after it" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo done" "EOF" "cat > \"$P51/evil.sh\"" "OUTER")" "$WT51_DIR"
assert_deny_in_worktree "write-confinement (#16851 control): an apostrophe inside double quotes in the nested body (closed for the maskers) keeps denying" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" 'echo "don'"'"'t"' "EOF" "cat > \"$P51/evil.sh\"" "OUTER")" "$WT51_DIR"
assert_deny_in_worktree "write-confinement (#16851 control): two apostrophes on one nested body line (balanced) keep denying" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo don't; echo it's" "EOF" "cat > \"$P51/evil.sh\"" "OUTER")" "$WT51_DIR"

# --- AC3: a write in the inner script BEFORE the unterminated quote still denies
assert_deny_reason_matches "write-confinement (#16851, AC3): a write in the inner script BEFORE the nested heredoc still denies, naming that target" \
    "$(hd51 "bash <<'OUTER'" "cat > \"$P51/evil1.sh\"" "bash <<'EOF'" "echo don't" "EOF" "cat > \"$P51/evil2.sh\"" "OUTER")" \
    'evil1\.sh' "$WT51_DIR"
assert_deny_reason_matches "write-confinement (#16851, AC3): a write INSIDE the nested body on the line before the unterminated quote still denies, naming that target" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "cat > \"$P51/evil1.sh\"" "echo don't" "EOF" "cat > \"$P51/evil2.sh\"" "OUTER")" \
    'evil1\.sh' "$WT51_DIR"

# --- Narrows, never widens: nothing here may manufacture a new deny ---------
assert_allow_in_worktree "write-confinement (#16851 x narrows): the nested leak with NOTHING written after it still allows" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo don't" "EOF" "echo finished" "OUTER")" "$WT51_DIR"
assert_allow_in_worktree "write-confinement (#16851 x narrows): the write after the nested heredoc goes INSIDE the worktree (relative) — allows" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo don't" "EOF" "cat > notes.txt" "OUTER")" "$WT51_DIR"
assert_allow_in_worktree "write-confinement (#16851 x narrows): an absolute write INSIDE the worktree after the nested heredoc — allows" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo don't" "EOF" "mkdir -p \"$WT51_DIR/dir\"" "OUTER")" "$WT51_DIR"
assert_allow_in_worktree "write-confinement (#16851 x narrows): a write to /tmp after the nested heredoc — allows" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo don't" "EOF" "cat > /tmp/loom-16851-$$.txt" "OUTER")" "$WT51_DIR"
assert_allow_in_worktree "write-confinement (#16851 x narrows): a balanced nested body plus a relative write inside the worktree — allows" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo done" "EOF" "cat > notes.txt" "OUTER")" "$WT51_DIR"
assert_allow_in_worktree "write-confinement (#16851 x narrows): a balanced nested body plus quoted prose after it — allows" \
    "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo done" "EOF" "echo \"it's fine\"" "OUTER")" "$WT51_DIR"

# --- The mechanical halves, each pinned on its own ----------------------
# Same two observations the #16832 suite pins for the outer view, for the
# nested view: a failing nested-view scan must BLOCK [masker-failed] naming
# extract_write_targets, never fall back to the leaky first scan alone; and it
# must run ONLY on a leak a nested probe measured. Observed by shadowing `awk`
# through BASH_ENV, the way the #16766 ratchet does.
C51_DIR=$(mktemp -d 2>/dev/null || mktemp -d -t loom-16851)
check51() {  # <description> <expected> <actual>
    local _desc="$1" _expected="$2" _actual="$3"
    TOTAL=$((TOTAL + 1))
    if [[ "$_expected" == "$_actual" ]]; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $_desc"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $_desc (expected '$_expected', got '$_actual')"
    fi
}

cat > "$C51_DIR/fail-nested-awk.bash" <<'EOF'
awk() {
    local _a
    for _a in "$@"; do
        [[ "$_a" == "wt_nested_view=1" ]] && return 2
    done
    command awk "$@"
}
EOF
C51_OUT=$(make_input "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo don't" "EOF" "cat > \"$P51/evil.sh\"" "OUTER")" "$WT51_DIR" \
    | env "BASH_ENV=$C51_DIR/fail-nested-awk.bash" "LOOM_WORKTREE_PATH=$WT51_DIR" "$GUARD" 2>&1) || true
C51_REASON=$(echo "$C51_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null)
if echo "$C51_OUT" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 && \
   echo "$C51_REASON" | grep -qE 'BLOCKED \[masker-failed\].*extract_write_targets'; then
    C51_FAIL_CLOSED="masker-failed"
else
    C51_FAIL_CLOSED="other: $C51_OUT"
fi
check51 "write-confinement (#16851 fail-closed): a failing nested-view scan BLOCKs [masker-failed] naming extract_write_targets" \
    "masker-failed" "$C51_FAIL_CLOSED"

cat > "$C51_DIR/count-view-awk.bash" <<'EOF'
awk() {
    local _a
    for _a in "$@"; do
        [[ "$_a" == "wt_outer_view=1" ]] && printf 'outer\n' >> "$LOOM_16851_OUTER_LOG"
        [[ "$_a" == "wt_nested_view=1" ]] && printf 'nested\n' >> "$LOOM_16851_NESTED_LOG"
    done
    command awk "$@"
}
EOF
count51_views() {  # <command> -> "<outer-view scans> <nested-view scans>"
    local _olog="$C51_DIR/outer.log" _nlog="$C51_DIR/nested.log"
    : > "$_olog"; : > "$_nlog"
    make_input "$1" "$WT51_DIR" \
        | env "BASH_ENV=$C51_DIR/count-view-awk.bash" "LOOM_16851_OUTER_LOG=$_olog" "LOOM_16851_NESTED_LOG=$_nlog" \
              "LOOM_WORKTREE_PATH=$WT51_DIR" "$GUARD" >/dev/null 2>&1 || true
    printf '%s %s' "$(grep -c '' "$_olog" || true)" "$(grep -c '' "$_nlog" || true)"
}
check51 "write-confinement (#16851 cost): a BALANCED nested body with text after it runs NO view rescan at all (both probes read clean)" \
    "0 0" "$(count51_views "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo done && echo \"a b\"" "EOF" "echo finished && cat > notes.txt" "OUTER" "echo after")")"
check51 "write-confinement (#16851 cost): the nested leak with NOTHING after the outer delimiter runs exactly ONE nested-view scan and NO outer-view scan" \
    "0 1" "$(count51_views "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo don't" "EOF" "cat > \"$P51/evil.sh\"" "OUTER")")"
check51 "write-confinement (#16851 cost): the nested leak with text after the outer delimiter runs one nested-view AND one outer-view scan" \
    "1 1" "$(count51_views "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo don't" "EOF" "cat > \"$P51/evil1.sh\"" "OUTER" "cat > \"$P51/evil2.sh\"")")"
check51 "write-confinement (#16851 cost): a nested leak with NOTHING after the nested delimiter inside the body runs NO nested-view scan (the outer view alone judges the text after OUTER)" \
    "1 0" "$(count51_views "$(hd51 "bash <<'OUTER'" "bash <<'EOF'" "echo don't" "EOF" "OUTER" "cat > \"$P51/evil.sh\"")")"
rm -rf "$C51_DIR"

rm -rf "$WT51_REPO"

echo ""

print_summary
