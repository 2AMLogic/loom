#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — the working
# directory an INTERPRETER-fed heredoc body leaves behind in the write-target
# scan, under worktree-write-confinement (#16850).
#
# Sibling of test-guard-destructive-write-confinement.sh (#4178/#5351) and of
# the #8035 live-span suite. Shared fixtures, assertions and the GUARD path
# live in tests/hooks/lib/guard-destructive-harness.sh exactly as they do there.
#
# Usage: ./tests/hooks/test-guard-destructive-heredoc-cwd-drift.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- Interpreter-fed heredoc: a cd in the body moves the cwd of the write AFTER the heredoc (#16850) ---${NC}"
# =========================================================================
# #16850 — `bash <<'EOF' … EOF` leaves its body VISIBLE to the write-target
# scan (the #5351 carve-out: the body is live code for the INNER shell). The
# scan then runs its per-segment cwd tracker over those lines as if they were
# outer-command segments, so a `cd` INSIDE the body sets `curcwd`, and every
# relative target in the text AFTER the heredoc — which the outer shell runs
# in the directory it never left — is resolved against a directory the outer
# shell never entered.
#
# Measured on real bash 5.2.21, cwd = the worktree: the inner `cd` stays in
# the child, the write after the heredoc lands two levels up, in the main
# checkout, and the guard ALLOWed it while the bare write denied.
# =========================================================================
WT50_REPO=$(make_wt_repo_linked)
WT50_DIR="$WT50_REPO/.loom/worktrees/issue-1"
P50="$WT50_REPO"

# hd50 <line>... — join the arguments with newlines into ONE command string.
hd50() { local IFS=$'\n'; printf '%s' "$*"; }

# assert50_deny_reason <description> <command> <ERE> — deny with BOTH cwd and
# LOOM_WORKTREE_PATH at the linked worktree (the issue's fixture) and a reason
# matching the extended regex. Same shape as the harness's own
# assert_deny_reason_matches, which does not set LOOM_WORKTREE_PATH.
assert50_deny_reason() {
    local _desc="$1" _cmd="$2" _pat="$3" _out _reason
    TOTAL=$((TOTAL + 1))
    _out=$(run_guard_in_worktree "$_cmd" "$WT50_DIR") || true
    _reason=$(echo "$_out" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null)
    if echo "$_out" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 && \
       echo "$_reason" | grep -qE "$_pat"; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $_desc"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $_desc"
        echo -e "       Command: $_cmd"
        echo -e "       Expected: deny with reason matching /$_pat/"
        echo -e "       Got: $_out"
    fi
    return 0
}

# --- AC1: the reported fail-open denies, with the target named -------------
assert50_deny_reason "write-confinement (#16850): a cd inside a bash <<'EOF' body no longer moves the cwd of the write AFTER the heredoc — denies, naming the target" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#16850): the unquoted-delimiter spelling (bash <<EOF) denies the same way" \
    "$(hd50 "bash <<EOF" "cd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#16850): a tab-stripping <<-EOF opener with a tab-indented body denies the same way" \
    "$(hd50 "bash <<-EOF" "$(printf '\tcd /tmp')" "$(printf '\tEOF')" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#16850): sh <<'EOF' is the same interpreter-fed opener" \
    "$(hd50 "sh <<'EOF'" "cd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#16850): bash -s <<'EOF' (flags before the operator) denies the same way" \
    "$(hd50 "bash -s <<'EOF'" "cd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#16850): an interpreter on the other end of a pipe (cat <<'EOF' | bash) denies the same way" \
    "$(hd50 "cat <<'EOF' | bash" "cd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
# An unresolvable opener is the fail-closed tail: the outer view cannot say
# what `$SHELL` is, so its command word leaves the cwd UNKNOWN there (repo#600)
# and the relative write fails closed with that reason instead -- a deny
# either way, and the target is still named.
assert50_deny_reason "write-confinement (#16850): an unresolvable opener (\$SHELL <<'EOF'), whose body stays visible fail-closed, denies the same way (unknown cwd, repo#600)" \
    "$(hd50 "\$SHELL <<'EOF'" "cd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*could change the working directory'
assert50_deny_reason "write-confinement (#16850): an unresolvable interpreter at the far end of a pipe (cat <<'EOF' | \$SHELL) denies the same way (unknown cwd, repo#600)" \
    "$(hd50 "cat <<'EOF' | \$SHELL" "cd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*could change the working directory'
assert50_deny_reason "write-confinement (#16850): sudo bash <<'EOF' denies the same way" \
    "$(hd50 "sudo bash <<'EOF'" "cd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#16850): timeout 60 bash <<'EOF' denies the same way" \
    "$(hd50 "timeout 60 bash <<'EOF'" "cd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
# eval reads no stdin: the body does not even run, yet its `cd` moved the
# scan's cwd. The outer shell never left the worktree.
assert50_deny_reason "write-confinement (#16850): eval <<'EOF' (the body is never run) no longer moves the cwd of the write after it — denies" \
    "$(hd50 "eval <<'EOF'" "cd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'

# --- AC1: however the cwd was moved ----------------------------------------
# Two levels down: the drifted scan resolves the target back inside the
# worktree (<worktree>/a/b/../../evil.sh), the outer shell writes two levels
# above the worktree, into the main checkout.
assert50_deny_reason "write-confinement (#16850): a RELATIVE cd in the body (cd a/b) hides the same escape — denies, naming the target" \
    "$(hd50 "bash <<'EOF'" "cd a/b" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#16850): a pushd in the body moves the cwd the same way — denies" \
    "$(hd50 "bash <<'EOF'" "pushd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#16850): an outer cd on the opener line is honoured — the write after the heredoc is judged in THAT directory" \
    "$(hd50 "cd \"$P50\" && bash <<'EOF'" "cd /tmp" "EOF" "cat > evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#16850): a compound command after the heredoc (cd src && …) denies, naming the target" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "cd src && cat > ../../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
# The outer cd on the opener line is where the later write really runs.
assert50_deny_reason "write-confinement (#16850): an outer cd on the opener line plus the inner cd — the later write is judged in the OUTER directory and denies" \
    "$(hd50 "cd src && bash <<'EOF'" "cd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'

# --- AC1: other spellings of the same heredoc ------------------------------
assert50_deny_reason "write-confinement (#16850): a double-quoted tab-stripping opener (<<\"EOF\") with a tab-indented body denies the same way" \
    "$(hd50 "bash <<\"EOF\"" "$(printf '\tcd /tmp')" "$(printf '\tEOF')" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#16850): an unquoted body whose cd uses a tilde (cd ~) denies the same way" \
    "$(hd50 "bash <<EOF" "cd ~" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#16850): a shell-fed heredoc that is not the last stage of its line (bash <<'EOF' | cat) denies the same way" \
    "$(hd50 "bash <<'EOF' | cat" "cd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#16850): /bin/sh <<'EOF' (path-qualified interpreter) denies the same way" \
    "$(hd50 "/bin/sh <<'EOF'" "cd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
# The nested heredoc is the INNER program's own: its cd runs in a grandchild
# and still cannot reach the text after the outer delimiter.
assert50_deny_reason "write-confinement (#16850): a heredoc nested inside the body, whose own cd moved the scan's cwd, denies the same way" \
    "$(hd50 "bash <<'EOF'" "bash <<'INNER'" "cd /tmp" "INNER" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'

# --- AC1: every write idiom in the text after the heredoc ------------------
assert50_deny_reason "write-confinement (#16850): the cp idiom after the heredoc denies too (not only a bare > redirect)" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "cp /etc/hosts ../../evil.sh")" \
    'evil\.sh'
assert50_deny_reason "write-confinement (#16850): the tee idiom after the heredoc denies" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "echo x | tee ../../evil.sh")" \
    'evil\.sh'
assert50_deny_reason "write-confinement (#16850): sed -i after the heredoc denies" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "sed -i 's/a/b/' ../../evil.sh")" \
    'evil\.sh'
assert50_deny_reason "write-confinement (#16850): mkdir after the heredoc denies, naming the directory" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "mkdir -p ../../evil-dir")" \
    'evil-dir'
assert50_deny_reason "write-confinement (#16850): mv after the heredoc denies, naming the destination" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "mv notes.txt ../../evil.sh")" \
    'evil\.sh'
assert50_deny_reason "write-confinement (#16850): a harmless write before the real one does not hide it — denies, naming the main-checkout target" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "cat > notes.txt" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'

# --- AC2: the controls keep their verdicts ----------------------------------
assert50_deny_reason "write-confinement (#16850 control): the bare relative write with no heredoc denies as an unplaceable-popd cwd" \
    "cat > ../../evil.sh" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#16850 control): the same write after a heredoc whose body does NOT cd still denies" \
    "$(hd50 "bash <<'EOF'" "echo done" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#16850 control): the write after an INERT cat <<'EOF' body that only mentions a cd still denies (that body was never scanned)" \
    "$(hd50 "cat <<'EOF'" "cd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#16850 control): an absolute main-checkout target after the heredoc still denies" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "cat > \"$P50/evil.sh\"")" \
    'evil\.sh.*worktree-isolation bypass'

# --- AC3: a relative write INSIDE the worktree after such a heredoc allows --
assert_allow_in_worktree "write-confinement (#16850, AC3): cd src && cat > x.txt after a body that cd'd elsewhere — allows (the example from the issue)" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "cd src && cat > x.txt")" "$WT50_DIR"
assert_allow_in_worktree "write-confinement (#16850, AC3): a relative write inside the worktree after the heredoc — allows" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "cat > notes.txt")" "$WT50_DIR"
assert_allow_in_worktree "write-confinement (#16850, AC3): a quoted target with a space inside the worktree after the heredoc — allows" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "cat > \"my notes.txt\"")" "$WT50_DIR"
assert_allow_in_worktree "write-confinement (#16850, AC3): an absolute write inside the worktree after the heredoc — allows" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "cat > \"$WT50_DIR/out.txt\"")" "$WT50_DIR"
assert_allow_in_worktree "write-confinement (#16850, AC3): a write to /tmp after the heredoc — allows" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "cat > /tmp/loom-16850-$$.txt")" "$WT50_DIR"
assert_allow_in_worktree "write-confinement (#16850, AC3): an outer cd on the opener line still holds for the later write — cd src && … allows" \
    "$(hd50 "cd src && bash <<'EOF'" "cd /tmp" "EOF" "cat > x.txt")" "$WT50_DIR"
assert_allow_in_worktree "write-confinement (#16850, AC3): the cd'ing body with NOTHING after the heredoc — allows" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF")" "$WT50_DIR"
assert_allow_in_worktree "write-confinement (#16850, AC3): a redirection on the opener line, inside the worktree — allows" \
    "$(hd50 "bash <<'EOF' > out.txt" "cd /tmp" "EOF" "echo done")" "$WT50_DIR"

# --- Narrows, never widens: the first scan still judges the body itself -----
# A write INSIDE the body keeps its own verdict: the body is the inner
# shell's program and its own `cd` is real THERE. This one lands at /evil.sh,
# outside both the worktree and the main checkout, so it allows before and
# after — the outer-view pass must not turn it into a deny.
assert_allow_in_worktree "write-confinement (#16850 x narrows): a write INSIDE the body, after the body's own cd /tmp, keeps allowing (it lands at /evil.sh)" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "cat > ../../evil.sh" "EOF" "echo done")" "$WT50_DIR"
assert_allow_in_worktree "write-confinement (#16850 x narrows): a subshell cd inside the body (( cd /tmp )) leaves nothing to judge — the later worktree write allows" \
    "$(hd50 "bash <<'EOF'" "( cd /tmp )" "EOF" "cat > notes.txt")" "$WT50_DIR"
# The only text after the delimiter is the closing of a quoted capture: the
# outer-view pass must not read it as a write.
assert_allow_in_worktree "write-confinement (#16850 x narrows): an interpreter-fed heredoc inside a quoted capture, closed right after the delimiter — allows" \
    "$(hd50 "echo \"\$(bash <<'EOF'" "cd /tmp" "echo hi" "EOF" ")\"")" "$WT50_DIR"
# Bodies that are not the interpreter-fed kind never moved anything.
assert_allow_in_worktree "write-confinement (#16850 x narrows): an inert cat <<'EOF' body that mentions a cd, then a worktree write — allows (unchanged)" \
    "$(hd50 "cat <<'EOF'" "cd /tmp" "EOF" "cat > more.txt")" "$WT50_DIR"
assert_allow_in_worktree "write-confinement (#16850 x narrows): a python heredoc that chdir's, then a worktree write — allows (unchanged)" \
    "$(hd50 "python3 - <<'EOF'" "import os" "os.chdir(\"/tmp\")" "EOF" "cat > notes.txt")" "$WT50_DIR"

# --- A write INSIDE an interpreter-fed body keeps denying (#5351 unchanged) --
assert50_deny_reason "write-confinement (#16850, in-body): a write INSIDE an unquoted bash <<EOF body into the main checkout still denies, naming it" \
    "$(hd50 "bash <<EOF" "cat > ../../evil.sh" "EOF" "echo done")" \
    'evil\.sh'
assert50_deny_reason "write-confinement (#16850, in-body): a write INSIDE a quoted bash <<'EOF' body into the main checkout still denies, naming it" \
    "$(hd50 "bash <<'EOF'" "cat > ../../evil.sh" "EOF" "echo done")" \
    'evil\.sh'
assert50_deny_reason "write-confinement (#16850, in-body): a write inside the body, after the body's OWN relative cd, still denies, naming it" \
    "$(hd50 "bash <<'EOF'" "cd sub" "cat > ../../evil.sh" "EOF" "echo done")" \
    'evil\.sh'

# --- The two mechanical halves, each pinned on its own ----------------------
# The outer-view scan is an awk `-f` load like every other scan: when it fails
# the hook must BLOCK [masker-failed] naming extract_write_targets, never fall
# back to the drifted first scan alone. And it must run ONLY when the command
# has an interpreter-fed heredoc with text after it. Both are observed by
# shadowing `awk` through BASH_ENV, the way the #16766 ratchet does.
C50_DIR=$(mktemp -d 2>/dev/null || mktemp -d -t loom-16850)
check50() {  # <description> <expected> <actual>
    local _desc="$1" _expected="$2" _actual="$3"
    TOTAL=$((TOTAL + 1))
    if [[ "$_expected" == "$_actual" ]]; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $_desc"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $_desc (expected '$_expected', got '$_actual')"
    fi
    return 0
}

cat > "$C50_DIR/fail-outer-awk.bash" <<'EOF'
awk() {
    local _a
    for _a in "$@"; do
        [[ "$_a" == "wt_outer_view=1" ]] && return 2
    done
    command awk "$@"
}
EOF
# The reproduction itself (a RELATIVE target): the first scan finds nothing to
# deny, so the verdict is the outer-view scan's to give.
C50_OUT=$(make_input "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "cat > ../../evil.sh")" "$WT50_DIR" \
    | env "BASH_ENV=$C50_DIR/fail-outer-awk.bash" "LOOM_WORKTREE_PATH=$WT50_DIR" "$GUARD" 2>&1) || true
C50_REASON=$(echo "$C50_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null)
if echo "$C50_OUT" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 && \
   echo "$C50_REASON" | grep -qE 'BLOCKED \[masker-failed\].*extract_write_targets'; then
    C50_FAIL_CLOSED="masker-failed"
else
    C50_FAIL_CLOSED="other: $C50_OUT"
fi
check50 "write-confinement (#16850 fail-closed): a failing outer-view scan BLOCKs [masker-failed] naming extract_write_targets" \
    "masker-failed" "$C50_FAIL_CLOSED"

cat > "$C50_DIR/count-outer-awk.bash" <<'EOF'
awk() {
    local _a
    for _a in "$@"; do
        [[ "$_a" == "wt_outer_view=1" ]] && printf 'outer\n' >> "$LOOM_16850_OUTER_LOG"
    done
    command awk "$@"
}
EOF
count50_outer() {  # <command> -> how many outer-view scans the guard ran
    local _log="$C50_DIR/outer.log" _n
    : > "$_log"
    make_input "$1" "$WT50_DIR" \
        | env "BASH_ENV=$C50_DIR/count-outer-awk.bash" "LOOM_16850_OUTER_LOG=$_log" "LOOM_WORKTREE_PATH=$WT50_DIR" \
              "$GUARD" >/dev/null 2>&1 || true
    _n=$(grep -c '' "$_log" || true)
    printf '%s' "${_n:-0}"
}
check50 "write-confinement (#16850 cost): a command with no heredoc runs NO outer-view scan" \
    "0" "$(count50_outer "git status && cat > notes.txt")"
check50 "write-confinement (#16850 cost): an interpreter-fed body with NOTHING after the heredoc runs NO outer-view scan" \
    "0" "$(count50_outer "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF")")"
check50 "write-confinement (#16850 cost): an inert cat <<'EOF' body with text after it runs NO outer-view scan" \
    "0" "$(count50_outer "$(hd50 "cat <<'EOF'" "cd /tmp" "EOF" "cat > notes.txt")")"
check50 "write-confinement (#16850 cost): the reproduction runs exactly ONE outer-view scan" \
    "1" "$(count50_outer "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "cat > \"$P50/evil.sh\"")")"
check50 "write-confinement (#16850 cost): a cd'ing body with a harmless write after it runs exactly ONE outer-view scan" \
    "1" "$(count50_outer "$(hd50 "bash <<'EOF'" "cd /tmp" "EOF" "cat > notes.txt")")"
check50 "write-confinement (#17042 cost): a nested heredoc with nothing after inner or outer delimiter runs NO outer-view scan" \
    "0" "$(count50_outer "$(hd50 "bash <<'OUTER'" "bash <<'INNER'" "cd /tmp" "INNER" "OUTER")")"
check50 "write-confinement (#17042 cost): a nested heredoc with text between inner and outer delimiters runs ONE outer-view scan" \
    "1" "$(count50_outer "$(hd50 "bash <<'OUTER'" "bash <<'INNER'" "cd src" "INNER" "cat > note.txt" "OUTER")")"
rm -rf "$C50_DIR"

# --- #17042: a later heredoc body is judged in the OUTER cwd ----------------
# The outer view records parser metadata on closed heredoc bodies (recursively
# for nested bodies) so a `cd` inside one body never moves the cwd of a later
# body, an enclosing body interval, or an opaque write.
assert50_deny_reason "write-confinement (#17042): a second shell-fed heredoc after a cd'ing one is judged in the outer cwd — denies" \
    "$(hd50 "bash <<'A'" "cd /tmp" "A" "bash <<'B'" "cat > ../../evil.sh" "B")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#17042): sh <<'B' after a cd'ing heredoc denies the same way" \
    "$(hd50 "bash <<'A'" "cd /tmp" "A" "sh <<'B'" "cat > ../../evil.sh" "B")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#17042): unquoted bash <<B after a cd'ing heredoc denies the same way" \
    "$(hd50 "bash <<'A'" "cd /tmp" "A" "bash <<B" "cat > ../../evil.sh" "B")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#17042): a python3 opaque-write heredoc in the main checkout after a cd'ing heredoc denies" \
    "$(hd50 "cd \"$P50\" && bash <<'A'" "cd /tmp" "A" "python3 - <<'P'" "open(\"evil.sh\", \"w\").write(\"x\")" "P")" \
    'interpreter heredoc.*performs a file write'
# shellcheck disable=SC2016  # the $(...) is literal heredoc body text
assert50_deny_reason "write-confinement (#17042): a cd inside an unquoted cat <<EOF live line no longer moves the cwd of the text after it" \
    "$(hd50 "cat <<EOF" 'cd /tmp && echo $(echo hi)' "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert_allow_in_worktree "write-confinement (#17042): an in-worktree write in a later heredoc stays allowed" \
    "$(hd50 "bash <<'A'" "cd /tmp" "A" "bash <<'B'" "cat > notes.txt" "B")" "$WT50_DIR"

# --- #17042 finding 1: every extracted write target reaches the decision loop ---
# An outer-view rescan (or >20 writes in one command) must never push an
# existing substitution-scan target or a final trailing target past a cap.
# shellcheck disable=SC2016  # $(...) is literal target command text
assert50_deny_reason "write-confinement (#17042): final dq-subst target after a cd'ing heredoc and 12 writes still reaches the decision loop — denies" \
    "$(hd50 "bash <<'A'" "cd /tmp" "A" \
        "cat > f1.txt; cat > f2.txt; cat > f3.txt; cat > f4.txt; cat > f5.txt; cat > f6.txt" \
        "cat > f7.txt; cat > f8.txt; cat > f9.txt; cat > f10.txt; cat > f11.txt; cat > f12.txt" \
        'echo "$(cat > ../../evil.sh)"')" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#17042): final write after >20 harmless writes following a cd'ing heredoc still denies" \
    "$(hd50 "bash <<'A'" "cd /tmp" "A" \
        "cat > f1.txt; cat > f2.txt; cat > f3.txt; cat > f4.txt; cat > f5.txt; cat > f6.txt; cat > f7.txt" \
        "cat > f8.txt; cat > f9.txt; cat > f10.txt; cat > f11.txt; cat > f12.txt; cat > f13.txt; cat > f14.txt" \
        "cat > f15.txt; cat > f16.txt; cat > f17.txt; cat > f18.txt; cat > f19.txt; cat > f20.txt; cat > f21.txt" \
        "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
# shellcheck disable=SC2016  # $(...) is literal target command text
assert_allow_in_worktree "write-confinement (#17042): 12 in-worktree writes + cd'ing heredoc + in-worktree dq-subst final target allows" \
    "$(hd50 "bash <<'A'" "cd /tmp" "A" \
        "cat > f1.txt; cat > f2.txt; cat > f3.txt; cat > f4.txt; cat > f5.txt; cat > f6.txt" \
        "cat > f7.txt; cat > f8.txt; cat > f9.txt; cat > f10.txt; cat > f11.txt; cat > f12.txt" \
        'echo "$(cat > summary.txt)"')" "$WT50_DIR"

# --- #17042 finding 2: nested heredoc scope boundaries (interval between delimiters) ---
assert50_deny_reason "write-confinement (#17042): write between nested INNER and OUTER delimiters is judged in enclosing cwd — denies" \
    "$(hd50 "bash <<'OUTER'" "bash <<'INNER'" "cd /tmp" "INNER" "cat > ../../evil.sh" "OUTER")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#17042): relative cd src/sub inside nested INNER does not hide ../../evil.sh before OUTER — denies" \
    "$(hd50 "bash <<'OUTER'" "bash <<'INNER'" "cd src/sub" "INNER" "cat > ../../evil.sh" "OUTER")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#17042): outer body cd to main checkout is restored after nested INNER cd /tmp — denies" \
    "$(hd50 "bash <<'OUTER'" "cd \"$P50\"" "bash <<'INNER'" "cd /tmp" "INNER" "cat > evil.sh" "OUTER")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#17042): triple-nested heredoc restores enclosing cwd between L3 and L2 — denies" \
    "$(hd50 "bash <<'L1'" "bash <<'L2'" "bash <<'L3'" "cd /tmp" "L3" "cat > ../../evil.sh" "L2" "L1")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#17042): nested python3 opaque-write heredoc after nested cd'ing heredoc inside main-cwd outer body denies" \
    "$(hd50 "cd \"$P50\" && bash <<'OUTER'" "bash <<'INNER'" "cd /tmp" "INNER" "python3 - <<'P'" "open(\"evil.sh\", \"w\").write(\"x\")" "P" "OUTER")" \
    'interpreter heredoc.*performs a file write'
assert_allow_in_worktree "write-confinement (#17042): harmless nested heredoc (cd src inside INNER, cat > note.txt before OUTER) allows" \
    "$(hd50 "bash <<'OUTER'" "bash <<'INNER'" "cd src" "INNER" "cat > note.txt" "OUTER")" "$WT50_DIR"
assert_allow_in_worktree "write-confinement (#17042): nested heredoc restores enclosing body's /tmp cwd (not worktree root) — allows" \
    "$(hd50 "bash <<'OUTER'" "cd /tmp" "bash <<'INNER'" "cd /var" "INNER" "cat > ../../evil.sh" "OUTER")" "$WT50_DIR"

# --- #17042 finding 3: parser metadata only — user-supplied text cannot mutate scope stack ---
assert50_deny_reason "write-confinement (#17042): literal __loom_heredoc_leave__ inside heredoc body cannot prematurely pop scope stack — denies" \
    "$(hd50 "bash <<'EOF'" "cd /tmp" "__loom_heredoc_leave__" "cd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#17042): literal __loom_heredoc_enter__ inside heredoc body cannot push an extra scope frame — denies" \
    "$(hd50 "bash <<'EOF'" "__loom_heredoc_enter__" "cd /tmp" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#17042): literal __loom_heredoc_enter__/__loom_heredoc_leave__ in plain command text (first pass) cannot mutate cwd — denies" \
    "$(hd50 "__loom_heredoc_enter__" "cd \"$P50\"" "__loom_heredoc_leave__" "cat > evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#17042): heredoc delimiter literally named cd is skipped as delimiter metadata, not run as cd HOME — denies" \
    "$(hd50 "bash <<'cd'" "echo hi" "cd" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'
assert50_deny_reason "write-confinement (#17042): line continuation immediately before heredoc delimiter still restores outer cwd — denies" \
    "$(hd50 "bash <<'EOF'" "cd /tmp \\" "EOF" "cat > ../../evil.sh")" \
    'evil\.sh.*worktree-isolation bypass'

# --- #17042 / #16955: popd-poisoning state is scoped to the body, restored with the stack ---
# A counted popd inside a body sets pd_poisoned/pd_form in the outer-view pass; the scope
# restore carries both across the boundary. Behavioural pin only (denies either way, since
# the first pass also sees the body live); the state carry is covered by the suite below.
assert50_deny_reason "write-confinement (#17042): counted popd inside a heredoc body, then a relative write after it — denies as an unplaceable-popd cwd" \
    "$(hd50 "pushd \"$P50\" >/dev/null" "bash <<'EOF'" "popd +1" "EOF" "popd" "cat > evil.sh")" \
    "evil\\.sh.*(popd with an argument this guard cannot place)"

rm -rf "$WT50_REPO"

echo ""

print_summary
