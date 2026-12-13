#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — a write idiom
# inside a DOUBLE-QUOTED command substitution under worktree-write-confinement
# (#16823).
#
# Sibling of test-guard-destructive-heredoc-subst.sh, which owns the
# unquoted-heredoc-body half of the same mechanism (#8035). Shared fixtures,
# assertions and the GUARD path live in
# tests/hooks/lib/guard-destructive-harness.sh exactly as they do there.
#
# Usage: ./tests/hooks/test-guard-destructive-dq-subst.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo ""
echo -e "${YELLOW}--- Double-quoted command substitution vs. write confinement (#16823) ---${NC}"
# =========================================================================
# BACKGROUND
#
# `"$( cmd )"` runs `cmd` exactly as `$( cmd )` does — the double quotes only
# join the captured output into one word — yet in
# extract_write_targets() every write idiom inside them was invisible:
#
#   * mask_gt() masks every `>` inside a double-quoted span (it is quoted DATA
#     for the outer shell), so `echo "$(cat > <main>/evil.sh)"` produced no
#     redirection target at all;
#   * the tee / sed -i / cp / mv / mkdir idioms are keyed on the COMMAND WORD
#     of a `;`/`&`/`|`-delimited segment, and `$(`/`)` is not a segment
#     boundary, so the segment's command word was `echo`, never `cp`.
#
# The same bytes unquoted were denied, so the double quotes alone turned the
# deny into an allow. extract_write_targets() now runs a second, independent
# pass over the inner text of each live `$( … )`/backtick span that sits
# inside a double-quoted span (dq_subst_spans()), the way #8035 already does
# for an unquoted heredoc body: the inner command becomes the command word of
# its own segment and is judged exactly as the bare form is.
#
# FIXTURE: a throwaway main checkout with a real linked worktree at
# <repo>/.loom/worktrees/issue-1 carrying the `.loom-managed` sentinel. DQ_WT
# is the acting cwd for every deny assertion; DQ_MAIN (the main checkout's own
# cwd, with a sibling managed worktree) is the acting cwd for the
# no-false-deny floor, because a phantom RELATIVE target would be cwd-joined
# into the checkout and denied there.
#
# NOTHING IN THIS SUITE EXECUTES. Every command is a string handed to the
# guard as JSON. Each assertion below takes a TEMPLATE: an unquoted bash word
# built from single-quoted segments (literal test data, `$(`, `"` and
# newlines included), with @MAIN@ and @WT@ standing in for the fixture paths.

DQ_MAIN=$(make_wt_repo_linked)
DQ_WT="$DQ_MAIN/.loom/worktrees/issue-1"

# dq <template> — command text with @MAIN@ and @WT@ replaced by the fixture paths.
dq() {
    local t="$1"
    t="${t//@WT@/$DQ_WT}"
    t="${t//@MAIN@/$DQ_MAIN}"
    printf '%s' "$t"
}

# One template-taking wrapper per harness assertion. The command text is
# expanded in an assignment (no word splitting), so a template may span lines.
dq_deny_wt()     { local c; c=$(dq "$2"); assert_deny_in_worktree "$1" "$c" "$DQ_WT"; }
dq_allow_wt()    { local c; c=$(dq "$2"); assert_allow_in_worktree "$1" "$c" "$DQ_WT"; }
dq_deny_main()   { local c; c=$(dq "$2"); assert_deny "$1" "$c" "$DQ_MAIN"; }
dq_allow_main()  { local c; c=$(dq "$2"); assert_allow "$1" "$c" "$DQ_MAIN"; }

# dq_deny_names <description> <template> <target-ERE> — from the worktree cwd
# the command is DENIED, and the deny names the write target: the reason
# matches  write to '<target-ERE>' resolves to the main repository checkout
dq_deny_names() {
    local c output reason
    c=$(dq "$2")
    TOTAL=$((TOTAL + 1))
    output=$(run_guard_in_worktree "$c" "$DQ_WT") || true
    reason=$(printf '%s' "$output" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null) || reason=""
    if printf '%s' "$output" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 && \
       printf '%s' "$reason" | grep -qE -- "write to '$3' resolves to the main repository checkout"; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $1"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $1"
        echo -e "       Command: $c"
        echo -e "       Expected: deny naming '$3'"
        echo -e "       Got: $output"
    fi
}

# --- (a) the issue's five reproduction lines, each denied with the target
# named ------------------------------------------------------------------------
dq_deny_names 'dq-subst (a1): echo "$(cat > <main>/evil.sh)" (the issue repro) -> deny, target named' \
    'echo "$(cat > @MAIN@/evil.sh)"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (a2): X="$(echo hi > <main>/evil.sh)" -> deny, target named' \
    'X="$(echo hi > @MAIN@/evil.sh)"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (a3): echo "$(cat > <main>/evil.sh | tr a b)" -> deny, target named' \
    'echo "$(cat > @MAIN@/evil.sh | tr a b)"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (a4): echo "$(echo hi | tee <main>/evil.sh)" -> deny, target named' \
    'echo "$(echo hi | tee @MAIN@/evil.sh)"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (a5): echo "$(cp /tmp/src.txt <main>/evil.sh)" -> deny, target named' \
    'echo "$(cp /tmp/src.txt @MAIN@/evil.sh)"' "$DQ_MAIN/evil.sh"

# --- (b) controls, unchanged -------------------------------------------------
dq_deny_wt 'dq-subst (b) control: the same redirection body UNQUOTED still denies' \
    'echo $(cat > @MAIN@/evil.sh)'
dq_deny_wt 'dq-subst (b) control: the same tee body UNQUOTED still denies' \
    'echo $(echo hi | tee @MAIN@/evil.sh)'
dq_deny_wt 'dq-subst (b) control: the bare redirect still denies' \
    'cat > @MAIN@/evil.sh'
dq_deny_wt 'dq-subst (b) control: the bare cp still denies' \
    'cp /tmp/src.txt @MAIN@/evil.sh'
dq_allow_wt 'dq-subst (b) control: echo "cat > <main>/evil.sh" is quoted data (no substitution) -> allow' \
    'echo "cat > @MAIN@/evil.sh"'
dq_allow_wt 'dq-subst (b) control: echo "cp /tmp/src.txt <main>/evil.sh" is quoted data -> allow' \
    'echo "cp /tmp/src.txt @MAIN@/evil.sh"'

# --- (c) the everyday spellings: the target quoted INSIDE the substitution.
# These were allowed before the fix too (qsplit closes the outer quote at the
# first inner one), and they are how the idiom is actually written.
dq_deny_names 'dq-subst (c): a double-quoted target inside the substitution -> deny, target named' \
    'echo "$(cat > "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (c): a single-quoted target inside the substitution -> deny, target named' \
    'echo "$(cat > '"'"'@MAIN@/evil.sh'"'"')"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (c): cp with a quoted destination inside an assignment capture -> deny, target named' \
    'X="$(cp /tmp/src.txt "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (c): mv inside the substitution -> deny, target named' \
    'echo "$(mv /tmp/src.txt "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (c): mkdir -p inside the substitution -> deny, target named' \
    'echo "$(mkdir -p "@MAIN@/evil-dir")"' "$DQ_MAIN/evil-dir"
dq_deny_names 'dq-subst (c): sed -i inside the substitution -> deny, target named' \
    'echo "$(sed -i s/a/b/ "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (c): a backtick substitution inside double quotes -> deny, target named' \
    'echo "`cat > "@MAIN@/evil.sh"`"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (c): append ">>" inside the substitution -> deny, target named' \
    'echo "$(echo hi >> "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (d): tee with a quoted target inside the substitution -> deny, target named' \
    'echo "$(echo hi | tee "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"
# Non-ASCII text before the write: the walk's line/byte bookkeeping must hold
# on every awk the fleet has, in characters or in bytes.
dq_deny_names 'dq-subst (c): a write after non-ASCII text inside the substitution -> deny, target named' \
    'echo "$(echo héllo wörld; cat > "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (c): a write after a non-ASCII leading character inside the substitution -> deny, target named' \
    'echo "$(echo é; cat > "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (c): a write after a non-ASCII top-level word -> deny, target named' \
    'héllo "$(cat > "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"

# --- (d) containers ----------------------------------------------------------
dq_deny_names 'dq-subst (d): a MULTI-LINE double-quoted substitution -> deny, target named' \
    'X="$(
echo hi > "@MAIN@/evil.sh"
)"' "$DQ_MAIN/evil.sh"
# Already denied before the fix, by the primary scan mis-parsing the nested
# quotes into a live `>`: pinned for the verdict, not for the target's spelling.
dq_deny_names 'dq-subst (d): a substitution nested in a substitution -> deny, target named' \
    'echo "$(echo "$(cat > "@MAIN@/evil.sh")")"' "$DQ_MAIN/evil\.sh\)\)"
dq_deny_names 'dq-subst (d): after a cd into the worktree, an absolute target still denies' \
    'cd "@WT@" && echo "$(cat > "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"
# A live unquoted heredoc body earlier in the same command. Its prose carries an
# apostrophe, so a walker that read the body as shell code would lose the
# quote state and never reach the real write on the last line.
dq_deny_names 'dq-subst (d): after a live unquoted heredoc body with an apostrophe -> deny, target named' \
    'cat > /tmp/loom-16823-a.md <<EOF
it'"'"'s $(date)
EOF
echo done && echo "$(cat > "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"
# Same shape inside the capture: the heredoc OPENER sits inside the double-
# quoted substitution, and the write follows it after the closing quote. The
# body's apostrophe must not travel into the second pass, where it would open
# a quote the scanner never sees closed and hide the write that follows.
dq_deny_names 'dq-subst (d): an unquoted commit-message capture, then a double-quoted write after it -> deny, target named' \
    'git commit -m "$(cat <<EOF
it'"'"'s $(date)
EOF
)"; echo "$(cat > "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (d): a quoted commit-message capture, then a double-quoted write after it -> deny, target named' \
    'git commit -m "$(cat <<'"'"'EOF'"'"'
it'"'"'s $(date)
EOF
)"; echo "$(cat > "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"
# The write and the heredoc inside ONE substitution.
dq_deny_names 'dq-subst (d): a heredoc with an apostrophe, then a redirect, inside one substitution -> deny, target named' \
    'X="$(cat <<EOF
it'"'"'s $(date)
EOF
cat > "@MAIN@/evil.sh"
)"' "$DQ_MAIN/evil.sh"
# The opener's position is handed to heredoc_delim_at() as an index into the
# line, after non-ASCII text on that line.
dq_deny_names 'dq-subst (d): a heredoc opener after non-ASCII text, then a write after the capture -> deny, target named' \
    'X="$(echo héllo <<EOF
body
EOF
)"; echo "$(cat > "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"
LOOM_WORKTREE_PATH="$DQ_WT" assert_allow_silent \
    'dq-subst (d) control: a word with an ASCII digit and UTF-8 before a heredoc -> allow the in-worktree write' \
    'printf %s 1é <<EOF > src/notes.txt
body
EOF' "$DQ_WT"
# A heredoc body fed to a real shell is live code (#5351); the unquoted
# redirect there was already denied, the double-quoted substitution was not.
dq_deny_names 'dq-subst (d): bash <<EOF body (quoted delimiter), double-quoted redirect -> deny, target named' \
    'bash <<'"'"'EOF'"'"'
echo "$(cat > "@MAIN@/evil.sh")"
EOF' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (d): bash <<EOF body (quoted delimiter), cp in a double-quoted substitution -> deny, target named' \
    'bash <<'"'"'EOF'"'"'
echo "$(cp /tmp/src.txt "@MAIN@/evil.sh")"
EOF' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (d) control: bash <<EOF body (quoted delimiter), plain redirect (already denied) -> deny, target named' \
    'bash <<'"'"'EOF'"'"'
cat > "@MAIN@/evil.sh"
EOF' "$DQ_MAIN/evil.sh"
# Exercise the eval classifier on the macOS leg. The later target comes from
# the captured body, so the assertion also checks that its binding survives.
dq_deny_names 'dq-subst (d): eval of a double-quoted heredoc capture resolves the later target' \
    'eval "$(cat <<EOF
REPORT=@MAIN@/report.txt
EOF
)"
echo done > "$REPORT"' "$DQ_MAIN/report.txt"
# A relative target from the MAIN checkout cwd (no worktree pin): the write
# lands in the checkout exactly as the unquoted form does.
dq_deny_main 'dq-subst (d): a RELATIVE double-quoted write from the main checkout cwd -> deny' \
    'echo "$(cat > evil.txt)"'
dq_deny_main 'dq-subst (d) control: a relative UNQUOTED write from the main checkout cwd -> deny' \
    'echo $(cat > evil.txt)'

# --- a variable the OUTER command assigns is resolved inside the span, as it
# is in the unquoted form. Without the assignment prelude these failed closed
# as unresolved variables -- a false positive on a legitimate write.
dq_deny_names 'dq-subst (d): a same-command assignment INTO the main checkout, written through the span -> deny, target named' \
    'D="@MAIN@"; X="$(cat > "$D/f.txt")"' "$DQ_MAIN/f\.txt"
dq_deny_names 'dq-subst (d): a same-command assignment into main, tee through the span -> deny, target named' \
    'D="@MAIN@"; echo "$(make 2>&1 | tee "$D/log.txt")"' "$DQ_MAIN/log\.txt"
dq_allow_wt 'dq-subst (d): a same-command assignment to /tmp, written through the span -> allow' \
    'D=/tmp/loom-16823-out; X="$(cat > "$D/f.txt")"'
dq_allow_main 'dq-subst (d): a same-command /tmp assignment and a tee through the span, from the main cwd -> allow' \
    'LOG=/tmp/loom-16823-x.log; echo "$(make 2>&1 | tee "$LOG")"'
dq_allow_wt 'dq-subst (d): an exported assignment is resolved too -> allow' \
    'export D=/tmp/loom-16823-out; X="$(cat > "$D/f.txt")"'
dq_allow_wt 'dq-subst (d): a declare with a flag in front of the assignment is resolved too -> allow' \
    'declare -r D=/tmp/loom-16823-out; X="$(cat > "$D/f.txt")"'
dq_allow_wt 'dq-subst (d): assignments in front of a command are resolved too -> allow' \
    'A=1 B=/tmp/loom-16823-out env true; X="$(cat > "$B/f.txt")"'
dq_allow_wt 'dq-subst (d) control: the unquoted form resolves the same assignment -> allow' \
    'D=/tmp/loom-16823-out; X=$(cat > "$D/f.txt")'
# No assignment anywhere: the span fails closed exactly as the bare form does.
assert_deny_in_worktree 'dq-subst (d): a variable with NO same-command assignment still fails closed' \
    'X="$(cat > "$LOOM_16823_UNSET/f.txt")"' "$DQ_WT"
assert_deny_in_worktree 'dq-subst (d) control: the unquoted form fails closed on it too' \
    'X=$(cat > "$LOOM_16823_UNSET/f.txt")' "$DQ_WT"

# --- Judge findings on PR #16828 (fail-open edge cases of the walker).
# 1a: a TRAILING assignment must not resolve an earlier span's variable.
assert_deny_in_worktree 'dq-subst (e): trailing assignment, double-quoted span -> deny' \
    'echo "$(cat > "$LOOM_16823_UNSET/evil.sh")"; LOOM_16823_UNSET=/tmp/safe' "$DQ_WT"
assert_deny_in_worktree 'dq-subst (e): trailing assignment, cp idiom -> deny' \
    'echo "$(cp /tmp/src.txt "$LOOM_16823_UNSET/evil.sh")"; LOOM_16823_UNSET=/tmp/safe' "$DQ_WT"
# 1b: a leading assignment with a heredoc / nested-quote RHS must not corrupt quote parity.
dq_deny_names 'dq-subst (e): assignment with an apostrophe heredoc RHS, then a double-quoted write -> deny' \
    'X=$(cat <<EOF
it'"'"'s $(date)
EOF
); echo "$(cat > "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (e): assignment with a nested-quote RHS, then a double-quoted write -> deny' \
    'X="$(echo '"'"'"'"'"')"; echo "$(cat > "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"
# 2: backslash-newline before a heredoc must not desynchronize line lookup.
dq_deny_names 'dq-subst (e): a line continuation before an apostrophe heredoc, then a double-quoted write -> deny' \
    'git commit \
  -m "$(cat <<EOF
it'"'"'s $(date)
EOF
)"; echo "$(cat > "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"
# 3: double-quoted backtick spans.
dq_deny_names 'dq-subst (e): backtick span with escaped inner quotes inside double quotes -> deny' \
    'echo "`cat > \"@MAIN@/evil.sh\"`"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (e): backtick cp with escaped inner quotes inside double quotes -> deny' \
    'echo "`cp /tmp/src.txt \"@MAIN@/evil.sh\"`"' "$DQ_MAIN/evil.sh"
dq_deny_names 'dq-subst (e): apostrophe heredoc inside a backtick span, then a double-quoted write -> deny' \
    'echo "`cat <<EOF
it'"'"'s $(date)
EOF
`"; echo "$(cat > "@MAIN@/evil.sh")"' "$DQ_MAIN/evil.sh"

echo ""
echo -e "${YELLOW}--- Double-quoted substitution: no-false-deny floor (#16823) ---${NC}"

# --- inert text: no live substitution, an escaped one, a single-quoted one.
# Asserted from the main checkout cwd, where a phantom relative target would
# be denied.
dq_allow_main 'dq-subst floor: echo "cat > <main>/evil.sh" is quoted data -> allow' \
    'echo "cat > @MAIN@/evil.sh"'
dq_allow_main 'dq-subst floor: an escaped "$( )" is literal text -> allow' \
    'echo "\$(cat > @MAIN@/evil.sh)"'
dq_allow_main 'dq-subst floor: a backslash-escaped backtick is literal text -> allow' \
    'echo "\`cat > @MAIN@/evil.sh\`"'
dq_allow_main 'dq-subst floor: a single-quoted $( ) is literal text -> allow' \
    'echo '"'"'$(cat > @MAIN@/evil.sh)'"'"''
dq_allow_main 'dq-subst floor: a single-quoted, escaped "$( )" inside a live substitution is inert -> allow' \
    'echo "$(echo '"'"'\$(cat > "@MAIN@/evil.sh")'"'"')"'

# --- arithmetic: `$(( x > y ))` is a comparison, never a redirection. The
# primary scan masks it through its own (( )) tracking; the span pass sees
# only the inner text, so it must not emit arithmetic spans at all.
dq_allow_main 'dq-subst floor: echo "$(( x > 0 ))" -> allow' \
    'echo "$(( x > 0 ))"'
dq_allow_main 'dq-subst floor: echo "cost: $(( 3 > 2 ))" -> allow' \
    'echo "cost: $(( 3 > 2 ))"'
dq_allow_main 'dq-subst floor: an array-length comparison "$(( ${#arr[@]} > 0 ))" -> allow' \
    'arr=(a b); echo "$(( ${#arr[@]} > 0 ))"'
dq_allow_main 'dq-subst floor: a nested command substitution inside arithmetic -> allow' \
    'echo "$(( $(echo 3) > 2 ))"'
dq_allow_main 'dq-subst floor: a quoted ternary inside arithmetic -> allow' \
    'printf "%s\n" "$(( 1 > 0 ? "y" : "n" ))"'
dq_allow_main 'dq-subst floor: arithmetic nested in a command substitution -> allow' \
    'echo "$(echo $(( 1 > 0 )))"'
dq_allow_main 'dq-subst floor: a [[ ]] comparison inside the substitution -> allow' \
    'echo "$( [[ 1 > 0 ]] && echo y )"'
dq_allow_main 'dq-subst floor: a shift inside arithmetic is not a heredoc opener -> allow' \
    'echo "$(( 1 << 3 ))"'

# --- comparisons that are data in other syntaxes
dq_allow_main 'dq-subst floor: a Python comparison inside the substitution -> allow' \
    'echo "$(python3 -c "print(1>2)")"'
dq_allow_main 'dq-subst floor: an awk comparison in a single-quoted program -> allow' \
    'echo "$(awk '"'"'$1 > 5'"'"' /dev/null)"'
dq_allow_main 'dq-subst floor: a quoted sed script carrying ">" -> allow' \
    'echo "$(sed "s/>/gt/g" /dev/null)"'
dq_allow_main 'dq-subst floor: a single-quoted jq filter comparison -> allow' \
    'echo "$(jq -r '"'"'.a > 1'"'"' /dev/null 2>/dev/null)"'

# --- benign substitutions
dq_allow_main 'dq-subst floor: a git query in a double-quoted substitution -> allow' \
    'echo "$(git -C "@MAIN@" rev-parse HEAD)"'
dq_allow_main 'dq-subst floor: a dirname capture and its use -> allow' \
    'D="$(dirname "$0")"; echo "$D"'
dq_allow_main 'dq-subst floor: jq --arg fed by a substitution -> allow' \
    'jq -n --arg x "$(echo hi)" "{x: \$x}"'
dq_allow_main 'dq-subst floor: two date substitutions in one argument -> allow' \
    'echo "$(date +%Y) $(date +%m)"'
dq_allow_main 'dq-subst floor: stderr folded into stdout (2>&1) -> allow' \
    'echo "$(cargo build 2>&1)"'
dq_allow_main 'dq-subst floor: stderr to /dev/null inside the substitution -> allow' \
    'echo "$(cat /dev/null 2>/dev/null)"'
dq_allow_main 'dq-subst floor: non-ASCII text around a benign substitution -> allow' \
    'echo "résumé: $(cat /dev/null 2>/dev/null)"'
# An ANSI-C quoted word: the escaped apostrophe does NOT end the word, so the
# text after it stays inert data.
dq_allow_main 'dq-subst floor: an ANSI-C quoted word with an escaped apostrophe stays inert -> allow' \
    "echo \$'it\\'s \"\$(cat > \"@MAIN@/evil.sh\")\"'"
# A comment inside a multi-line substitution runs to the end of its line; the
# apostrophes in it must not flip the quote state, or the single-quoted prose
# on the next line would be read as live code.
dq_allow_main 'dq-subst floor: apostrophes in a comment inside the substitution do not leak into later single-quoted text -> allow' \
    "X=\"\$(echo hi # it's 'quoted'
)\"; echo 'doc: \"\$(cat > \"@MAIN@/evil.sh\")\"'"
dq_allow_main 'dq-subst floor: an unterminated double quote yields no write target -> allow' \
    'echo "prose with an unmatched quote and $(date)'

# --- targets that are fine: inside the acting worktree, or out of tree
dq_allow_wt 'dq-subst floor: a double-quoted write INSIDE the acting worktree -> allow' \
    'X="$(cat > "@WT@/notes.txt")"'
dq_allow_wt 'dq-subst floor: an unquoted UTF-8 word before a worktree write -> allow' \
    'X="$(echo résumé; echo ready > "@WT@/notes.txt")"'
dq_allow_wt 'dq-subst floor: a double-quoted write to /tmp -> allow' \
    'X="$(cat > /tmp/loom-16823-notes.txt)"'
dq_allow_wt 'dq-subst floor: a double-quoted write to /dev/null -> allow' \
    'X="$(cat > /dev/null)"'

# --- inert heredoc bodies that merely QUOTE the idiom (this repo's own
# recommended --body idiom): the pass must not read them as live code
dq_allow_wt 'dq-subst floor: a QUOTED heredoc body quoting the idiom inside --body "$(cat …)" -> allow' \
    'gh issue comment 1 --body "$(cat <<'"'"'EOF'"'"'
doc: echo "$(cat > "@MAIN@/evil.sh")"
EOF
)"'
dq_allow_wt 'dq-subst floor: a quoted heredoc body quoting the idiom, plain file sink -> allow' \
    'cat > /tmp/loom-16823-doc.md <<'"'"'EOF'"'"'
example: echo "$(cat > "@MAIN@/evil.sh")"
EOF'
dq_allow_wt 'dq-subst floor: a live unquoted body with an apostrophe and no write -> allow' \
    'git commit -m "$(cat <<EOF
it'"'"'s $(date)
EOF
)"'
dq_allow_wt 'dq-subst floor: a python heredoc comparison inside a double-quoted substitution -> allow' \
    'echo "$(python3 - <<'"'"'EOF'"'"'
print(len("a") > 0)
EOF
)"'
# A heredoc body inside the substitution is text for its sink, not a command:
# `cat <<EOF` prints these lines, it does not run them.
dq_allow_wt 'dq-subst floor: a heredoc body inside the substitution that merely TEXTS a redirect -> allow' \
    'echo "$(cat <<EOF
cat > "@MAIN@/evil.sh"
EOF
)"'

rm -rf "$DQ_MAIN"

echo ""
echo -e "${YELLOW}--- Span pre-filter vs. the scanner's idioms (drift pin, #16823) ---${NC}"

# The second scan runs only for a span that dq_span_scanworthy() says could
# hold a target. That filter is a pure optimization only while it names every
# command-word idiom the scanner keys on: a new write idiom in emit_write_verb()
# added to the scanner without a matching entry there would be skipped
# silently for every double-quoted substitution. Pinned on the SOURCE, the
# way test-guard-awk-portability.sh pins its lexer shapes.
DQ_SCAN_REGION="$(awk '/^function emit_write_verb\(/{f=1} f&&/^}/{exit} f' "$GUARD")"
DQ_SCAN_WORDS="$(printf '%s\n' "$DQ_SCAN_REGION" | grep -o -E 'verb == "[A-Za-z_]+"' |
    sed -E 's/.*"([A-Za-z_]+)"/\1/' | sort -u)"
DQ_FILTER_LINE="$(grep -E '^    return t ~ /\(\^\|\[\^A-Za-z0-9_\]\)' "$GUARD" | head -1 || true)"
DQ_FILTER_GROUP="$(printf '%s' "$DQ_FILTER_LINE" | sed -E 's/.*\(([a-z|]+)\).*/\1/')"

TOTAL=$((TOTAL + 1))
if [[ -z "$DQ_FILTER_GROUP" || "$DQ_FILTER_GROUP" == "$DQ_FILTER_LINE" ]]; then
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: dq_span_scanworthy() command-word group found in the guard source"
    echo "       Got: ${DQ_FILTER_LINE:-<no match>}"
else
    DQ_MISSING=""
    for DQ_WORD in $DQ_SCAN_WORDS; do
        [[ "|$DQ_FILTER_GROUP|" == *"|$DQ_WORD|"* ]] && continue
        DQ_MISSING="$DQ_MISSING $DQ_WORD"
    done
    if [[ -z "$DQ_MISSING" ]]; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: the span pre-filter names every command-word write idiom of the scanner ($DQ_FILTER_GROUP)"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: the span pre-filter is missing scanner idiom(s):$DQ_MISSING"
        echo "       Add each to dq_span_scanworthy() in $GUARD, or a double-quoted substitution carrying it is never scanned."
    fi
fi

TOTAL=$((TOTAL + 1))
_dq_nonjson_rc=0
_dq_nonjson_out=$(
    export -f dq dq_deny_names
    # The parent catches the status. A fresh Bash keeps errexit active in
    # dq_deny_names even though the parent captures the probe with || below.
    bash -euo pipefail -c '
        DQ_MAIN=main DQ_WT=worktree
        GREEN= RED= NC=
        TOTAL=0 PASS=0 FAIL=0
        run_guard_in_worktree() { printf "%s\n" "not valid json"; }
        dq_deny_names "probe non-JSON" "fixture command" "fixture target"
        [[ $TOTAL -eq 1 && $PASS -eq 0 && $FAIL -eq 1 ]]
    '
) || _dq_nonjson_rc=$?
if [[ "$_dq_nonjson_rc" -eq 0 ]] && \
   grep -Fxq '  FAIL: probe non-JSON' <<< "$_dq_nonjson_out" && \
   grep -Fxq '       Got: not valid json' <<< "$_dq_nonjson_out"; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: dq_deny_names reports normal FAIL with Got: on non-JSON output"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: dq_deny_names reports normal FAIL with Got: on non-JSON output"
    echo "       rc=$_dq_nonjson_rc out=$_dq_nonjson_out"
fi

echo ""

# =========================================================================

print_summary
