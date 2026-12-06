#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — lexer state that
# leaks out of an INTERPRETER-fed heredoc body and hides the write AFTER the
# heredoc, under worktree-write-confinement (#16832).
#
# Sibling of test-guard-destructive-heredoc-subst.sh (#8035, live `$( … )`
# spans inside an unquoted body) and test-guard-destructive-write-confinement.sh
# (#4178/#5351). Shared fixtures, assertions and the GUARD path live in
# tests/hooks/lib/guard-destructive-harness.sh exactly as they do there.
#
# Usage: ./tests/hooks/test-guard-destructive-heredoc-state-leak.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- Interpreter-fed heredoc: lexer state leaking past the delimiter (#16832) ---${NC}"
# =========================================================================
# #16832 — `bash <<'EOF' … EOF` leaves its body VISIBLE to the write-target
# scan (the #5351 carve-out: the body is live code for the INNER shell).
# mask_ws()/mask_gt() then read that body as if it were part of the OUTER
# command, so an unterminated quote there opens a span that runs to the end
# of the buffer — and the write AFTER the heredoc, which the outer shell
# really does run (the inner bash only fails on its own script), is quoted
# data to the scanner.
#
# Measured on real bash 5.2.21, cwd = the worktree: the inner script dies
# with "unexpected EOF while looking for matching `''", the heredoc still
# ends at EOF, and the next command runs — the file lands in the main
# checkout. The guard ALLOWed it.
#
# Same mechanism, other states the maskers carry: an unterminated `"` (mode
# 2), `$((` (arithmetic depth) and `[[` (test depth) each run to the end of
# the buffer too and mask the later `>`.
# =========================================================================
WT32_REPO=$(make_wt_repo_linked)
WT32_DIR="$WT32_REPO/.loom/worktrees/issue-1"
P32="$WT32_REPO"

# hd32 <line>... — join the arguments with newlines into ONE command string.
hd32() { local IFS=$'\n'; printf '%s' "$*"; }

# --- AC1: the reported fail-open denies, with the target named -------------
assert_deny_reason_matches "write-confinement (#16832): an unterminated single quote in a bash <<'EOF' body no longer hides the write AFTER the heredoc — denies, naming the target" \
    "$(hd32 "bash <<'EOF'" "echo don't" "EOF" "cat > \"$P32/evil.sh\"")" \
    'evil\.sh.*worktree-isolation bypass' "$WT32_DIR"
assert_deny_reason_matches "write-confinement (#16832): the unquoted-delimiter spelling (bash <<EOF) denies the same way" \
    "$(hd32 "bash <<EOF" "echo don't" "EOF" "cat > \"$P32/evil.sh\"")" \
    'evil\.sh.*worktree-isolation bypass' "$WT32_DIR"
assert_deny_reason_matches "write-confinement (#16832): a tab-stripping <<-EOF opener denies the same way" \
    "$(hd32 "bash <<-EOF" "echo don't" "EOF" "cat > \"$P32/evil.sh\"")" \
    'evil\.sh.*worktree-isolation bypass' "$WT32_DIR"
assert_deny_reason_matches "write-confinement (#16832): sh <<'EOF' is the same interpreter-fed opener" \
    "$(hd32 "sh <<'EOF'" "echo don't" "EOF" "cat > \"$P32/evil.sh\"")" \
    'evil\.sh.*worktree-isolation bypass' "$WT32_DIR"
assert_deny_reason_matches "write-confinement (#16832): an interpreter on the other end of a pipe (cat <<'EOF' | bash) denies the same way" \
    "$(hd32 "cat <<'EOF' | bash" "echo don't" "EOF" "cat > \"$P32/evil.sh\"")" \
    'evil\.sh.*worktree-isolation bypass' "$WT32_DIR"
assert_deny_reason_matches "write-confinement (#16832): an unresolvable opener (\$SHELL <<'EOF'), whose body stays visible fail-closed, denies the same way" \
    "$(hd32 "\$SHELL <<'EOF'" "echo don't" "EOF" "cat > \"$P32/evil.sh\"")" \
    'evil\.sh.*worktree-isolation bypass' "$WT32_DIR"

# --- AC1: the other lexer states that leak the same way ---------------------
assert_deny_reason_matches "write-confinement (#16832): an unterminated DOUBLE quote in the body no longer hides the write after the heredoc" \
    "$(hd32 "bash <<'EOF'" 'echo "don' "EOF" "cat > \"$P32/evil.sh\"")" \
    'evil\.sh.*worktree-isolation bypass' "$WT32_DIR"
assert_deny_reason_matches "write-confinement (#16832): an unterminated arithmetic span (\$(( ) in the body no longer hides the write after the heredoc" \
    "$(hd32 "bash <<'EOF'" "echo \$((1" "EOF" "cat > \"$P32/evil.sh\"")" \
    'evil\.sh.*worktree-isolation bypass' "$WT32_DIR"
assert_deny_reason_matches "write-confinement (#16832): an unterminated test span ([[ ) in the body no longer hides the write after the heredoc" \
    "$(hd32 "bash <<'EOF'" '[[ -f x' "EOF" "cat > \"$P32/evil.sh\"")" \
    'evil\.sh.*worktree-isolation bypass' "$WT32_DIR"

# Valid bash, not a typo: `$'don\'t'` is a closed ANSI-C word, so the inner
# script runs to completion AND the outer write after the heredoc runs. The
# maskers do not model `$'…'` and read the word as an unterminated `'`.
assert_deny_reason_matches "write-confinement (#16832): a valid \$'…\\'…' word in the body (closed for bash, unterminated for the maskers) no longer hides the write after the heredoc" \
    "$(hd32 "bash <<'EOF'" "echo \$'don\\'t'" "EOF" "cat > \"$P32/evil.sh\"")" \
    'evil\.sh.*worktree-isolation bypass' "$WT32_DIR"

# --- AC1: other write idioms and other trailing text ------------------------
assert_deny_reason_matches "write-confinement (#16832): the cp idiom after the heredoc denies too (not only a bare > redirect)" \
    "$(hd32 "bash <<'EOF'" "echo don't" "EOF" "cp /etc/hosts \"$P32/evil.sh\"")" \
    'evil\.sh' "$WT32_DIR"
assert_deny_reason_matches "write-confinement (#16832): a compound command after the heredoc (cd src && …) denies, naming the target" \
    "$(hd32 "bash <<'EOF'" "echo don't" "EOF" "cd src && cat > \"$P32/evil.sh\"")" \
    'evil\.sh.*worktree-isolation bypass' "$WT32_DIR"
assert_deny_reason_matches "write-confinement (#16832): a harmless write before the real one does not hide it — denies, naming the main-checkout target" \
    "$(hd32 "bash <<'EOF'" "echo don't" "EOF" "cat > notes.txt" "cat > \"$P32/evil.sh\"")" \
    'evil\.sh.*worktree-isolation bypass' "$WT32_DIR"

# --- AC2: the controls keep their verdicts ----------------------------------
assert_deny_in_worktree "write-confinement (#16832 control): a BALANCED body (echo done) keeps denying the write after the heredoc" \
    "$(hd32 "bash <<'EOF'" "echo done" "EOF" "cat > \"$P32/evil.sh\"")" "$WT32_DIR"
assert_deny_in_worktree "write-confinement (#16832 control): an apostrophe inside double quotes (closed for the maskers) keeps denying" \
    "$(hd32 "bash <<'EOF'" 'echo "don'"'"'t"' "EOF" "cat > \"$P32/evil.sh\"")" "$WT32_DIR"
assert_deny_in_worktree "write-confinement (#16832 control): two apostrophes on one body line (balanced) keep denying" \
    "$(hd32 "bash <<'EOF'" "echo don't; echo it's" "EOF" "cat > \"$P32/evil.sh\"")" "$WT32_DIR"
assert_deny_in_worktree "write-confinement (#16832 control): an apostrophe in a body COMMENT keeps denying (the comment is stripped before the scan)" \
    "$(hd32 "bash <<'EOF'" "# don't do this" "EOF" "cat > \"$P32/evil.sh\"")" "$WT32_DIR"

# --- AC3: a write INSIDE an interpreter-fed body keeps denying --------------
assert_deny_in_worktree "write-confinement (#16832, AC3): a write INSIDE an unquoted bash <<EOF body still denies" \
    "$(hd32 "bash <<EOF" "echo x > \"$P32/evil.sh\"" "EOF")" "$WT32_DIR"
assert_deny_in_worktree "write-confinement (#16832, AC3): a write INSIDE a quoted bash <<'EOF' body still denies" \
    "$(hd32 "bash <<'EOF'" "echo x > \"$P32/evil.sh\"" "EOF")" "$WT32_DIR"
assert_deny_in_worktree "write-confinement (#16832, AC3): a write INSIDE the body BEFORE the unterminated quote line still denies" \
    "$(hd32 "bash <<'EOF'" "echo a > \"$P32/evil1.sh\"" "echo don't" "EOF")" "$WT32_DIR"
assert_deny_reason_matches "write-confinement (#16832, AC3): that in-body write is named in the deny reason" \
    "$(hd32 "bash <<'EOF'" "echo a > \"$P32/evil1.sh\"" "echo don't" "EOF")" \
    'evil1\.sh' "$WT32_DIR"

# --- Narrows, never widens: nothing here may manufacture a new deny ---------
# Nothing follows the heredoc, so nothing is hidden: allow.
assert_allow_in_worktree "write-confinement (#16832 x narrows): the apostrophe body with NOTHING after the heredoc still allows" \
    "$(hd32 "bash <<'EOF'" "echo don't" "EOF")" "$WT32_DIR"
# The leak is repaired by an OUTER-view rescan, so the trailing text is judged
# on where it really writes: inside the acting worktree -> allow.
assert_allow_in_worktree "write-confinement (#16832 x narrows): the write after the heredoc goes INSIDE the worktree (relative) — allows" \
    "$(hd32 "bash <<'EOF'" "echo don't" "EOF" "cat > notes.txt")" "$WT32_DIR"
assert_allow_in_worktree "write-confinement (#16832 x narrows): an absolute write INSIDE the worktree after the heredoc — allows" \
    "$(hd32 "bash <<'EOF'" "echo don't" "EOF" "mkdir -p \"$WT32_DIR/dir\"")" "$WT32_DIR"
assert_allow_in_worktree "write-confinement (#16832 x narrows): a cd plus relative write INSIDE the worktree after the heredoc — allows" \
    "$(hd32 "bash <<'EOF'" "echo don't" "EOF" "cd src && cat > x.txt")" "$WT32_DIR"
assert_allow_in_worktree "write-confinement (#16832 x narrows): a write to /tmp after the heredoc — allows" \
    "$(hd32 "bash <<'EOF'" "echo don't" "EOF" "cat > /tmp/loom-16832-$$.txt")" "$WT32_DIR"
# A clean body with trailing text must not pay for the leak it does not have.
assert_allow_in_worktree "write-confinement (#16832 x narrows): a balanced body plus a relative write inside the worktree — allows" \
    "$(hd32 "bash <<'EOF'" "echo done" "EOF" "cat > notes.txt")" "$WT32_DIR"
assert_allow_in_worktree "write-confinement (#16832 x narrows): a balanced body plus a quoted target with a space inside the worktree — allows" \
    "$(hd32 "bash <<'EOF'" "echo done" "EOF" "cat > \"my notes.txt\"")" "$WT32_DIR"
assert_allow_in_worktree "write-confinement (#16832 x narrows): a balanced body plus quoted prose after the heredoc — allows" \
    "$(hd32 "bash <<'EOF'" "echo done" "EOF" "echo \"it's fine\"")" "$WT32_DIR"
assert_allow_in_worktree "write-confinement (#16832 x narrows): an inert cat <<'EOF' body with an apostrophe plus a worktree write — allows (unchanged)" \
    "$(hd32 "cat > notes.md <<'EOF'" "echo don't" "EOF" "cat > more.txt")" "$WT32_DIR"

# --- The two mechanical halves, each pinned on its own ----------------------
# The outer-view scan is an awk `-f` load like every other scan: when it fails
# the hook must BLOCK [masker-failed] naming extract_write_targets, never fall
# back to the leaky first scan alone. And it must run ONLY on a measured leak:
# a balanced `bash <<'EOF'` command with text after the heredoc pays no second
# scan, or every such command would. Both are observed by shadowing `awk`
# through BASH_ENV, the way the #16766 ratchet does.
C32_DIR=$(mktemp -d 2>/dev/null || mktemp -d -t loom-16832)
check32() {  # <description> <expected> <actual>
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

cat > "$C32_DIR/fail-outer-awk.bash" <<'EOF'
awk() {
    local _a
    for _a in "$@"; do
        [[ "$_a" == "wt_outer_view=1" ]] && return 2
    done
    command awk "$@"
}
EOF
C32_OUT=$(make_input "$(hd32 "bash <<'EOF'" "echo don't" "EOF" "cat > \"$P32/evil.sh\"")" "$WT32_DIR" \
    | env "BASH_ENV=$C32_DIR/fail-outer-awk.bash" "LOOM_WORKTREE_PATH=$WT32_DIR" "$GUARD" 2>&1) || true
C32_REASON=$(echo "$C32_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null)
if echo "$C32_OUT" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 && \
   echo "$C32_REASON" | grep -qE 'BLOCKED \[masker-failed\].*extract_write_targets'; then
    C32_FAIL_CLOSED="masker-failed"
else
    C32_FAIL_CLOSED="other: $C32_OUT"
fi
check32 "write-confinement (#16832 fail-closed): a failing outer-view scan BLOCKs [masker-failed] naming extract_write_targets" \
    "masker-failed" "$C32_FAIL_CLOSED"

cat > "$C32_DIR/count-outer-awk.bash" <<'EOF'
awk() {
    local _a
    for _a in "$@"; do
        [[ "$_a" == "wt_outer_view=1" ]] && printf 'outer\n' >> "$LOOM_16832_OUTER_LOG"
    done
    command awk "$@"
}
EOF
count32_outer() {  # <command> -> how many outer-view scans the guard ran
    local _log="$C32_DIR/outer.log" _n
    : > "$_log"
    make_input "$1" "$WT32_DIR" \
        | env "BASH_ENV=$C32_DIR/count-outer-awk.bash" "LOOM_16832_OUTER_LOG=$_log" "LOOM_WORKTREE_PATH=$WT32_DIR" \
              "$GUARD" >/dev/null 2>&1 || true
    _n=$(grep -c '' "$_log" || true)
    printf '%s' "${_n:-0}"
}
check32 "write-confinement (#16832 cost): a BALANCED body with text after the heredoc runs NO outer-view scan (the probe read clean)" \
    "0" "$(count32_outer "$(hd32 "bash <<'EOF'" "echo done && echo \"a b\"" "EOF" "echo finished && cat > notes.txt")")"
check32 "write-confinement (#16832 cost): an interpreter-fed body with NOTHING after the heredoc runs NO outer-view scan" \
    "0" "$(count32_outer "$(hd32 "bash <<'EOF'" "echo don't" "EOF")")"
check32 "write-confinement (#16832 cost): the leaking body runs exactly ONE outer-view scan" \
    "1" "$(count32_outer "$(hd32 "bash <<'EOF'" "echo don't" "EOF" "cat > \"$P32/evil.sh\"")")"
rm -rf "$C32_DIR"

rm -rf "$WT32_REPO"

echo ""

print_summary
