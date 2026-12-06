#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — a write idiom
# inside a command substitution under worktree-write-confinement: the
# DOUBLE-QUOTED form (#16823) and, further down, the UNQUOTED `$( … )` /
# backtick form and the `<( … )` / `>( … )` process-substitution form (#16827).
# All three are one walker (dq_subst_spans(), named for the form it was
# born with), so they share this suite, its wrappers and its drift pin.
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
    reason=$(printf '%s' "$output" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null)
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

# =========================================================================
echo ""
echo -e "${YELLOW}--- Unquoted command substitution vs. write confinement (#16827) ---${NC}"
# =========================================================================
# BACKGROUND
#
# `$( cmd )` with NO quote around it is the third quoting form with the same
# toks[1] gap: the tee / sed -i / cp / mv / mkdir idioms key on the command
# word of a `;`/`&`/`|`-delimited segment, and `$(`/`)` is not a segment
# boundary, so `echo $(cp /tmp/src.txt <main>/evil.sh)` is ONE segment whose
# command word is `echo`. Measured on the pre-fix guard from a worktree cwd:
# all six reproduction rows below ALLOWED while the `echo $(cat > …)` control
# denied.
#
# Unlike the double-quoted form, the span's own `>` was never the problem: it
# is unquoted for the outer shell too, so the primary scan reads it -- and
# threads an outer `cd` into it. Only the COMMAND-WORD idioms were invisible,
# and only as the span's FIRST command: every later command of the span
# stands behind a `;` / `&` / `|` / newline the primary scan splits on. So
# the walker hands the second pass the first command of an unquoted
# `$( … )`/backtick span, and only when it holds one of the five words. A
# span holding just a `>`/`<<`, or a command after a separator, stays with
# the primary scan (pinned under "floor" below).
#
# A PROCESS SUBSTITUTION (`<( … )` / `>( … )`) is the same opener family --
# its inner command runs exactly like a substitution's -- and gets the same
# treatment further down (the Builder note recorded on #16827).

# --- (f) the issue's reproduction lines, each denied with the target named --
dq_deny_names 'uq-subst (f1): echo $(cp /tmp/src.txt <main>/evil.sh) (the issue repro) -> deny, target named' \
    'echo $(cp /tmp/src.txt "@MAIN@/evil.sh")' "$DQ_MAIN/evil.sh"
dq_deny_names 'uq-subst (f2): echo $(mv /tmp/src.txt <main>/evil.sh) -> deny, target named' \
    'echo $(mv /tmp/src.txt "@MAIN@/evil.sh")' "$DQ_MAIN/evil.sh"
dq_deny_names 'uq-subst (f3): echo $(mkdir -p <main>/evil-dir) -> deny, target named' \
    'echo $(mkdir -p "@MAIN@/evil-dir")' "$DQ_MAIN/evil-dir"
dq_deny_names 'uq-subst (f4): echo $(sed -i s/a/b/ <main>/evil.sh) -> deny, target named' \
    'echo $(sed -i s/a/b/ "@MAIN@/evil.sh")' "$DQ_MAIN/evil.sh"
dq_deny_names 'uq-subst (f5): X=$(cp /tmp/src.txt <main>/evil.sh), the assignment capture -> deny, target named' \
    'X=$(cp /tmp/src.txt "@MAIN@/evil.sh")' "$DQ_MAIN/evil.sh"
dq_deny_names 'uq-subst (f6): echo `cp /tmp/src.txt <main>/evil.sh`, backticks -> deny, target named' \
    'echo `cp /tmp/src.txt "@MAIN@/evil.sh"`' "$DQ_MAIN/evil.sh"

# --- (f) the same gap in the shapes around the repro ------------------------
dq_deny_names 'uq-subst (f7): echo $(mkdir <main>/evil-dir), no -p -> deny, target named' \
    'echo $(mkdir "@MAIN@/evil-dir")' "$DQ_MAIN/evil-dir"
dq_deny_names 'uq-subst (f8): echo `mkdir -p <main>/evil-dir`, backticks -> deny, target named' \
    'echo `mkdir -p "@MAIN@/evil-dir"`' "$DQ_MAIN/evil-dir"
dq_deny_names 'uq-subst (f9): nested, echo $(echo $(cp ... <main>/evil.sh)) -> deny, target named' \
    'echo $(echo $(cp /tmp/src.txt "@MAIN@/evil.sh"))' "$DQ_MAIN/evil.sh"
dq_deny_names 'uq-subst (f10): an argument position, --body $(cp ... <main>/evil.sh) -> deny, target named' \
    'gh issue comment 1 --body $(cp /tmp/src.txt "@MAIN@/evil.sh")' "$DQ_MAIN/evil.sh"
dq_deny_wt 'uq-subst (f11): a directory destination, echo $(cp /tmp/src.txt <main>/defaults/) -> deny' \
    'echo $(cp /tmp/src.txt "@MAIN@/defaults/")'
# NOT COVERED, by design: the pass hands over only the span'"'"'s FIRST command.
# A command after a `;` / `&` / `|` / newline inside the span was already a
# segment of its own for the primary scan, judged from the cwd THAT scan
# tracked -- so `echo $(cd <main> && cp ... evil.sh)` keeps today'"'"'s verdict
# (the `cp` is seen, from the hook cwd): the relative-target-behind-a-cd limit
# #8035 and #16823 state, unchanged here. Re-scanning such a command from the
# hook cwd would instead DENY `cd <worktree> && echo $(make | tee build.log)`
# run from the main checkout; the two "floor" rows at the end of this file pin
# that it does not.
dq_deny_names 'uq-subst (f13): an unquoted target, echo $(cp /tmp/src.txt <main>/evil.sh) -> deny, target named' \
    'echo $(cp /tmp/src.txt @MAIN@/evil.sh)' "$DQ_MAIN/evil.sh"
dq_deny_names 'uq-subst (f14): a redirect AFTER the substitution, echo $(cp ...) > /dev/null -> deny, target named' \
    'echo $(cp /tmp/src.txt "@MAIN@/evil.sh") > /dev/null' "$DQ_MAIN/evil.sh"
dq_deny_names 'uq-subst (f15): inside a parameter expansion, echo ${X:-$(cp ... <main>/evil.sh)} -> deny, target named' \
    'echo ${X:-$(cp /tmp/src.txt "@MAIN@/evil.sh")}' "$DQ_MAIN/evil.sh"
dq_deny_names 'uq-subst (f16): between two double-quoted substitutions -> deny, target named' \
    'echo "$(echo hi)" $(cp /tmp/src.txt "@MAIN@/evil.sh") "$(echo ho)"' "$DQ_MAIN/evil.sh"
# A substitution is live wherever it sits: the walker reads the command, not
# its control flow.
dq_deny_names 'uq-subst (f17): inside a for-loop body -> deny, target named' \
    'for f in a b; do echo $(cp /tmp/src.txt "@MAIN@/x"); done' "$DQ_MAIN/x"
dq_deny_names 'uq-subst (f18): inside an if branch -> deny, target named' \
    'if true; then echo $(cp /tmp/src.txt "@MAIN@/evil.sh"); fi' "$DQ_MAIN/evil.sh"
dq_deny_names 'uq-subst (f19): inside a subshell -> deny, target named' \
    '(echo $(cp /tmp/src.txt "@MAIN@/evil.sh"))' "$DQ_MAIN/evil.sh"
dq_deny_names 'uq-subst (f20): inside a brace group -> deny, target named' \
    '{ echo $(cp /tmp/src.txt "@MAIN@/evil.sh"); }' "$DQ_MAIN/evil.sh"
# A newline is a segment boundary for the primary scan, so these two already
# denied; pinned so the walker's own line bookkeeping is held to the same.
dq_deny_names 'uq-subst (f21): a MULTI-LINE unquoted substitution -> deny, target named' \
    'X=$(
cp /tmp/src.txt "@MAIN@/evil.sh"
)' "$DQ_MAIN/evil.sh"
dq_deny_names 'uq-subst (f22): a comment line inside the substitution, then the write -> deny, target named' \
    'X=$(# stage the file
cp /tmp/src.txt "@MAIN@/evil.sh")' "$DQ_MAIN/evil.sh"
# Non-ASCII text before the substitution: the walk's byte/line bookkeeping
# must hold on every awk the fleet has.
dq_deny_names 'uq-subst (f23): non-ASCII text before the substitution -> deny, target named' \
    'echo héllo $(cp /tmp/src.txt "@MAIN@/evil.sh")' "$DQ_MAIN/evil.sh"
# An unquoted heredoc body is jumped by the walker with the walker's own quote
# state, so the apostrophe on its live line cannot hide the write after it.
dq_deny_names 'uq-subst (f24): after an unquoted heredoc body with an apostrophe and a live span -> deny, target named' \
    'cat > /tmp/loom-16827-a.md <<EOF
it'"'"'s $(date)
EOF
echo $(cp /tmp/src.txt "@MAIN@/evil.sh")' "$DQ_MAIN/evil.sh"
# A quoted-delimiter body fed to a shell is walked as its own program; an
# unquoted substitution inside it is live code of that program. (#8035 covers
# only the UNQUOTED-delimiter body, so this ALLOWED before.)
dq_deny_names 'uq-subst (f25): inside a bash <<'"'"'EOF'"'"' body walked as its own program -> deny, target named' \
    'bash <<'"'"'EOF'"'"'
echo $(cp /tmp/src.txt "@MAIN@/evil.sh")
EOF' "$DQ_MAIN/evil.sh"

# --- a variable the OUTER command assigns is resolved inside the span, as it
# is for a double-quoted span and as the bare form resolves it.
dq_deny_names 'uq-subst (f26): a same-command assignment INTO the main checkout, mkdir through the span -> deny, target named' \
    'D="@MAIN@"; X=$(mkdir -p "$D/sub")' "$DQ_MAIN/sub"
dq_allow_wt 'uq-subst (f27): a same-command assignment to /tmp, cp through the span -> allow' \
    'D=/tmp/loom-16827-out; echo $(cp /tmp/src.txt "$D/f.txt")'
dq_allow_wt 'uq-subst (f28): a same-command assignment to /tmp, mkdir through the span -> allow' \
    'D=/tmp/loom-16827-out; echo $(mkdir -p "$D/sub")'
dq_allow_wt 'uq-subst (f29): an exported assignment is resolved too -> allow' \
    'export D=/tmp/loom-16827-out; X=$(mkdir -p "$D/sub")'
# The routine scratch idiom. The same-command mktemp proof reads the whole
# command, so a target reached through the span is proven exactly as the bare
# `T=$(mktemp -d); cp /tmp/src.txt "$T/f"` form's is.
dq_allow_wt 'uq-subst (f30): T=$(mktemp -d); echo $(cp ... "$T/f") -> allow (the same-command mktemp proof)' \
    'T=$(mktemp -d); echo $(cp /tmp/src.txt "$T/f")'
# No assignment anywhere, or only a TRAILING one: the span fails closed on the
# unresolved variable, exactly as the bare form does.
assert_deny_in_worktree 'uq-subst (f31): a variable with NO same-command assignment fails closed through the span' \
    'echo $(cp /tmp/src.txt "$LOOM_16827_UNSET/evil.sh")' "$DQ_WT"
assert_deny_in_worktree 'uq-subst (f32): a TRAILING assignment must not resolve an earlier span'"'"'s variable' \
    'echo $(cp /tmp/src.txt "$LOOM_16827_UNSET/evil.sh"); LOOM_16827_UNSET=/tmp/safe' "$DQ_WT"

# --- (f) controls, unchanged -------------------------------------------------
dq_deny_wt 'uq-subst (f) control: the bare cp still denies' \
    'cp /tmp/src.txt "@MAIN@/evil.sh"'
dq_deny_wt 'uq-subst (f) control: the unquoted redirect inside the substitution still denies' \
    'echo $(cat > "@MAIN@/evil.sh")'
dq_deny_wt 'uq-subst (f) control: the idiom behind a `;` inside the substitution already denied' \
    'X=$(cat /dev/null; cp /tmp/src.txt "@MAIN@/evil.sh")'

echo ""
echo -e "${YELLOW}--- Unquoted substitution: no-false-deny floor (#16827) ---${NC}"

# --- the issue's controls ----------------------------------------------------
dq_allow_main 'uq-subst floor: echo $(git rev-parse HEAD) -> allow (the issue control)' \
    'echo $(git rev-parse HEAD)'
dq_allow_main 'uq-subst floor: echo "$(git rev-parse HEAD)" -> allow (the issue control)' \
    'echo "$(git rev-parse HEAD)"'

# --- inert text and arithmetic; asserted from the MAIN checkout cwd, where a
# phantom relative target would be denied.
dq_allow_main 'uq-subst floor: echo $(( x > 0 )) -> allow' \
    'echo $(( x > 0 ))'
dq_allow_main 'uq-subst floor: X=$(( 3 > 2 )) -> allow' \
    'X=$(( 3 > 2 ))'
dq_allow_main 'uq-subst floor: a shift inside arithmetic is not a heredoc opener -> allow' \
    'echo $(( 1 << 3 ))'
dq_allow_main 'uq-subst floor: parenthesised arithmetic -> allow' \
    'echo $(( (1<<3) ))'
dq_allow_main 'uq-subst floor: sed without -i -> allow' \
    'echo $(sed -n 1p file)'
dq_allow_main 'uq-subst floor: sed with a quoted script carrying ">", no -i -> allow' \
    'echo $(sed "s/>/gt/g" /dev/null)'
dq_allow_main 'uq-subst floor: an awk comparison in a single-quoted program -> allow' \
    'echo $(awk '"'"'$1 > 5'"'"' /dev/null)'
dq_allow_main 'uq-subst floor: a Python comparison -> allow' \
    'echo $(python3 -c "print(1>2)")'
dq_allow_main 'uq-subst floor: a Python heredoc comparison -> allow' \
    'echo $(python3 - <<'"'"'EOF'"'"'
print(len("a") > 0)
EOF
)'

# --- the idiom word as data, or an idiom with nothing to write
dq_allow_main 'uq-subst floor: echo $(which tee) -> allow' \
    'echo $(which tee)'
dq_allow_main 'uq-subst floor: echo $(command -v mkdir) -> allow' \
    'echo $(command -v mkdir)'
dq_allow_main 'uq-subst floor: the word in a grep pattern -> allow' \
    'echo $(ls | grep mkdir)'
dq_allow_main 'uq-subst floor: the word in a quoted sed script -> allow' \
    'echo $(sed '"'"'s/cp/mv/'"'"' /dev/null)'
dq_allow_main 'uq-subst floor: the word in a quoted argument -> allow' \
    'echo $(gh issue list --search "cp a b")'
dq_allow_main 'uq-subst floor: cp with no destination operand -> allow' \
    'echo $(cp --version)'
dq_allow_main 'uq-subst floor: stderr folded into stdout (2>&1) -> allow' \
    'echo $(cargo build 2>&1)'
dq_allow_main 'uq-subst floor: stderr to /dev/null inside the substitution -> allow' \
    'echo $(cat /dev/null 2>/dev/null)'
dq_allow_main 'uq-subst floor: a jq filter fed by a substitution -> allow' \
    'jq -n --arg x $(echo hi) "{x: \$x}"'

# --- not live at all
dq_allow_main 'uq-subst floor: a single-quoted $( ) is literal text -> allow' \
    'echo '"'"'$(cp a b)'"'"''
dq_allow_main 'uq-subst floor: a backslash-escaped $( ) is literal text -> allow' \
    'echo \$(cp a b)'
dq_allow_main 'uq-subst floor: a backslash-escaped backtick is literal text -> allow' \
    'echo \`cp a b\`'
dq_allow_main 'uq-subst floor: a comment line -> allow' \
    '# echo $(cp a b)'
dq_allow_main 'uq-subst floor: a trailing comment -> allow' \
    'echo hi #$(cp a b)'

# --- inert heredoc bodies that merely TEXT the idiom: the walker jumps the
# body, so nothing in it reaches the second pass.
dq_allow_main 'uq-subst floor: a QUOTED heredoc body that merely texts the idiom -> allow' \
    'cat <<'"'"'EOF'"'"'
cp a b
EOF'
dq_allow_main 'uq-subst floor: a quoted heredoc body inside the unquoted substitution -> allow' \
    'X=$(cat <<'"'"'EOF'"'"'
cp a b
EOF
)'
dq_allow_main 'uq-subst floor: an unquoted-delimiter, expansion-free body inside the substitution -> allow' \
    'X=$(cat <<EOF
cp a b
EOF
)'
dq_allow_main 'uq-subst floor: the --body capture quoting the idiom as prose -> allow' \
    'gh issue comment 1 --body $(cat <<'"'"'EOF'"'"'
doc: echo $(cat > "@MAIN@/evil.sh")
EOF
)'

# --- targets that are fine: inside the acting worktree, or out of tree
dq_allow_wt 'uq-subst floor: an unquoted write INSIDE the acting worktree -> allow' \
    'echo $(cp /tmp/src.txt "@WT@/notes.txt")'
dq_allow_wt 'uq-subst floor: an unquoted write to /tmp -> allow' \
    'echo $(mkdir -p /tmp/loom-16827-dir)'
dq_allow_wt 'uq-subst floor: sed -i inside the acting worktree -> allow' \
    'echo $(sed -i s/a/b/ "@WT@/f")'
dq_allow_wt 'uq-subst floor: an INNER cd to /tmp, then a relative cp -> allow (the later command is the primary scan'"'"'s)' \
    'echo $(cd /tmp/loom-16827-x && cp /tmp/src.txt f)'

# --- a span holding ONLY a `>` is not re-scanned from the hook cwd. The
# primary scan already reads that operator and threads the OUTER cd into it;
# scanning the span on its own would judge the relative target against the
# main checkout and deny a write that lands in /tmp.
dq_allow_main 'uq-subst floor: cd /tmp/x && echo $(cat > notes.txt) -> allow (the outer cd stays threaded)' \
    'cd /tmp/loom-16827-x && echo $(cat > notes.txt)'
dq_deny_main 'uq-subst floor control: echo $(cat > notes.txt) from the main checkout cwd -> deny' \
    'echo $(cat > notes.txt)'
# The same for a command AFTER a separator inside the span: the primary scan
# already tokenized it as a segment of its own and threaded the outer cd into
# it, so the pass must not re-judge it from the hook cwd.
dq_allow_main 'uq-subst floor: cd <worktree> && echo $(echo hi | tee notes.txt), main checkout cwd -> allow (the primary scan threaded the cd)' \
    'cd "@WT@" && echo $(echo hi | tee notes.txt)'
dq_allow_main 'uq-subst floor: cd /tmp/x && echo $(echo hi && cp /tmp/src.txt notes.txt), main checkout cwd -> allow' \
    'cd /tmp/loom-16827-x && echo $(echo hi && cp /tmp/src.txt notes.txt)'
dq_deny_wt 'uq-subst floor control: cd <main> && echo $(echo hi | tee notes.txt) -> deny (the primary scan threaded the cd into main)' \
    'cd "@MAIN@" && echo $(echo hi | tee notes.txt)'
dq_deny_wt 'uq-subst floor control: a command after && inside the span is the primary scan'"'"'s -> deny' \
    'echo $(echo hi && cp /tmp/src.txt "@MAIN@/evil.sh")'

# =========================================================================
echo ""
echo -e "${YELLOW}--- Process substitution vs. write confinement (#16827) ---${NC}"
# =========================================================================
# `<( … )` / `>( … )` runs its inner command exactly as `$( … )` does, and the
# inner command is as little a `;`/`&`/`|`-delimited segment of its own: the
# walker now descends through the opener. Pre-fix, from a worktree cwd,
# `cat <(cp /tmp/src.txt <main>/evil.sh)` and `cat >(cp /tmp/src.txt
# <main>/evil.sh)` ALLOWED while `cat >(tee <main>/evil.sh)` denied (#13814).
dq_deny_names 'ps-subst (h1): cat <(cp /tmp/src.txt <main>/evil.sh) -> deny, target named' \
    'cat <(cp /tmp/src.txt "@MAIN@/evil.sh")' "$DQ_MAIN/evil.sh"
dq_deny_names 'ps-subst (h2): echo $(cat <(cp ... <main>/evil.sh)) -> deny, target named' \
    'echo $(cat <(cp /tmp/src.txt "@MAIN@/evil.sh"))' "$DQ_MAIN/evil.sh"
dq_deny_names 'ps-subst (h3): cat >(cp /tmp/src.txt <main>/evil.sh) -> deny, target named' \
    'cat >(cp /tmp/src.txt "@MAIN@/evil.sh")' "$DQ_MAIN/evil.sh"
dq_deny_names 'ps-subst (h4): cat <(mkdir -p <main>/evil-dir) -> deny, target named' \
    'cat <(mkdir -p "@MAIN@/evil-dir")' "$DQ_MAIN/evil-dir"
dq_deny_names 'ps-subst (h5): cat <(sed -i s/a/b/ <main>/evil.sh) -> deny, target named' \
    'cat <(sed -i s/a/b/ "@MAIN@/evil.sh")' "$DQ_MAIN/evil.sh"
dq_deny_names 'ps-subst (h6): inside a double-quoted substitution -> deny, target named' \
    'echo "$(cat <(cp /tmp/src.txt "@MAIN@/evil.sh"))"' "$DQ_MAIN/evil.sh"
dq_deny_names 'ps-subst (h7): beside an inert one, x <(echo hi) >(cp ... <main>/evil.sh) -> deny, target named' \
    'x <(echo hi) >(cp /tmp/src.txt "@MAIN@/evil.sh")' "$DQ_MAIN/evil.sh"
dq_deny_wt 'ps-subst (h) control: cat >(tee <main>/evil.sh) still denies (#13814)' \
    'cat >(tee "@MAIN@/evil.sh")'
dq_deny_wt 'ps-subst (h) control: cat > >(tee <main>/evil.sh) still denies' \
    'cat > >(tee "@MAIN@/evil.sh")'
dq_allow_wt 'ps-subst (h): a write INSIDE the acting worktree -> allow' \
    'cat <(cp /tmp/src.txt "@WT@/notes.txt")'
dq_allow_main 'ps-subst floor: diff <(sort a) <(sort b) -> allow' \
    'diff <(sort a) <(sort b)'
dq_allow_main 'ps-subst floor: comm <(sed s/a/b/ x) y -> allow' \
    'comm <(sed s/a/b/ x) y'

# --- backtick spans: quote-aware, closing backtick found first (Judge #16932) --
dq_deny_wt 'bt-subst (i1): a quoted <( inside backticks does not hide a later "$(cat > <main>)" -> deny' \
    'echo `echo '"'"'<('"'"'`; echo "$(cat > "@MAIN@/evil.sh")"'
dq_deny_wt 'bt-subst (i2): a quoted >( inside backticks does not hide a later "$(cat > <main>)" -> deny' \
    'echo `echo '"'"'>('"'"'`; echo "$(cat > "@MAIN@/evil.sh")"'
dq_deny_wt 'bt-subst (i3): sed -i with | delimiters inside backticks -> deny' \
    'echo `sed -i '"'"'s|a|b|'"'"' "@MAIN@/a.txt"`'
dq_deny_wt 'bt-subst (i4): sed -i with an & backreference inside backticks -> deny' \
    'echo `sed -i '"'"'s/a/&_b/'"'"' "@MAIN@/a.txt"`'
dq_deny_wt 'bt-subst (i5): sed -i with a ;-separated script inside backticks -> deny' \
    'echo `sed -i '"'"'s/a/b/;s/c/d/'"'"' "@MAIN@/a.txt"`'
dq_deny_wt 'bt-subst (i6): cp with a ; inside a double-quoted source inside backticks -> deny' \
    'echo `cp "/tmp/a;b" "@MAIN@/evil.sh"`'
dq_deny_wt 'bt-subst (i7): cp &> /dev/null ... inside backticks (&> is a redirection) -> deny' \
    'echo `cp &> /dev/null /tmp/src.txt "@MAIN@/evil.sh"`'

# --- backtick unescaping, arithmetic and multiline quotes (Judge #16932) -------
dq_allow_main 'bt-subst (j1): escaped inner double quotes in double-quoted backticks keep "<(mkdir sample)" literal -> allow' \
    'echo "`printf \"%s\" \"<(mkdir sample)\"`"'
dq_deny_names 'bt-subst (j1 control): unquoted backticks leave \" literal so <(mkdir <main>/evil-dir) stays live -> deny' \
    'echo `printf %s \"<(mkdir @MAIN@/evil-dir)\"`' "$DQ_MAIN/evil-dir"
dq_allow_main 'bt-subst (j2): arithmetic $((cp > 0)) inside unquoted backticks is not a redirection -> allow' \
    'echo `echo $((cp > 0))`'
dq_allow_main 'bt-subst (j2b): arithmetic $((cp > 0)) inside double-quoted backticks -> allow' \
    'echo "`echo $((cp > 0))`"'
dq_deny_names 'bt-subst (j2 control): command substitution nested in backtick arithmetic still denies -> deny' \
    'echo `echo $(( $(cp /tmp/src.txt "@MAIN@/evil.sh") + 1 ))`' "$DQ_MAIN/evil.sh"
dq_allow_main 'bt-subst (j3 control): cd <wt> && echo `cat <<EOF ... EOF then tee notes.txt`, main cwd -> allow' \
    'cd "@WT@" && echo `cat <<'"'"'EOF'"'"'
hi
EOF
tee notes.txt`'
dq_deny_wt 'bt-subst (j3 control): echo `tee <main>/evil.sh <<EOF ... EOF` -> deny (opener line kept)' \
    'echo `tee "@MAIN@/evil.sh" <<'"'"'EOF'"'"'
hi
EOF
`'

# Finding 3: a newline inside a double-quoted argument of a backtick span must
# not cut the first command; test the production dq_subst_spans() directly so
# truncation is caught even when the command itself is read-only.
BT_J3_PROG=$(mktemp 2>/dev/null || mktemp -t loom-16827-j3)
{
    awk "/^_MASKHEREDOC_AWK='$/{f=1;next} f&&/^'$/{f=0;next} f" "$GUARD"
    awk "/^_DQSUBST_AWK='$/{f=1;next} f&&/^'$/{f=0;next} f" "$GUARD"
    printf '%s\n' '{ buf = buf (NR > 1 ? "\n" : "") $0 } END { _DQHAS = 0; _DQSPANS = ""; _dq_t = dq_subst_spans(buf, 0); if (_DQHAS) printf "%s", _dq_t }'
} > "$BT_J3_PROG"
BT_J3_DQ=$(awk -f "$BT_J3_PROG" <<'EOF'
echo `printf %s "sed
example" tail`
EOF
)
BT_J3_SQ=$(awk -f "$BT_J3_PROG" <<'EOF'
echo `printf %s 'sed
example' tail`
EOF
)
rm -f "$BT_J3_PROG"
BT_J3_DQ_EXP=$'\nprintf %s "sed\nexample" tail'
BT_J3_SQ_EXP=$'\nprintf %s \'sed\nexample\' tail'
TOTAL=$((TOTAL + 1))
if [[ "$BT_J3_DQ" == "$BT_J3_DQ_EXP" ]]; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: bt-subst (j3): newline inside a double-quoted backtick arg preserves the rest of the command"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: bt-subst (j3): newline inside a double-quoted backtick arg truncated the span"
    echo "       Expected: $(printf '%q' "$BT_J3_DQ_EXP")"
    echo "       Got:      $(printf '%q' "$BT_J3_DQ")"
fi
TOTAL=$((TOTAL + 1))
if [[ "$BT_J3_SQ" == "$BT_J3_SQ_EXP" ]]; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: bt-subst (j3 control): single-quoted multiline backtick arg preserves the rest of the command"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: bt-subst (j3 control): single-quoted multiline backtick arg truncated the span"
    echo "       Expected: $(printf '%q' "$BT_J3_SQ_EXP")"
    echo "       Got:      $(printf '%q' "$BT_J3_SQ")"
fi

# --- a command after a heredoc body is its own command (Judge #16932) ----------
dq_allow_main 'uq-subst floor: cd <wt> && echo $(cat <<EOF ... EOF then tee notes.txt), main cwd -> allow' \
    'cd "@WT@" && echo $(cat <<'"'"'EOF'"'"'
hi
EOF
tee notes.txt)'
dq_allow_main 'uq-subst floor: cd /tmp/x && echo $(cat <<EOF ... EOF then cp ... notes.txt), main cwd -> allow' \
    'cd /tmp/loom-16827-x && echo $(cat <<'"'"'EOF'"'"'
hi
EOF
cp /tmp/src.txt notes.txt)'
dq_deny_wt 'uq-subst (i8): echo $(tee <main>/evil.sh <<EOF ... EOF) -> deny (opener line kept)' \
    'echo $(tee "@MAIN@/evil.sh" <<'"'"'EOF'"'"'
hi
EOF
)'
dq_allow_main 'ps-subst floor: echo $(cat <(echo a) <(echo b)) -> allow' \
    'echo $(cat <(echo a) <(echo b))'
dq_allow_main 'ps-subst floor: a loop fed by a process substitution -> allow' \
    'while read -r l; do echo "$l"; done < <(cat "@MAIN@/f")'
dq_allow_main 'ps-subst floor: an arithmetic comparison, echo $(( 1 < (2) )) -> allow' \
    'echo $(( 1 < (2) ))'
dq_allow_main 'ps-subst floor: an arithmetic shift, echo $(( (1<<3) )) -> allow' \
    'echo $(( (1<<3) ))'
dq_allow_main 'ps-subst floor: a double-quoted "<(" is data -> allow' \
    'echo "<(cp a b)"'
dq_allow_main 'ps-subst floor: a single-quoted "<(" is data -> allow' \
    'echo '"'"'<(cp a b)'"'"''
dq_allow_main 'ps-subst floor: a comment -> allow' \
    '# cat <(cp a b)'

# --- hot path: a routine substitution starts no walker ----------------------
# The walker's bash gate admits a command with no double quote only when it
# names one of the five command words somewhere, so `echo $(git rev-parse
# HEAD)` never forks it. Measured through a BASH_ENV awk() wrapper that reads
# the program file _run_awk_prog hands to `awk -f` (#16766), the same
# technique test-guard-destructive-write-confinement.sh uses for its ratchet.
UQ_AWK_DIR=$(mktemp -d 2>/dev/null || mktemp -d -t loom-16827)
UQ_AWK_ROUTINE_LOG="$UQ_AWK_DIR/routine.log"
UQ_AWK_IDIOM_LOG="$UQ_AWK_DIR/idiom.log"
UQ_AWK_ENV="$UQ_AWK_DIR/measure.bash"
cat >"$UQ_AWK_ENV" <<'EOF'
awk() {
    local _a _f=0
    for _a in "$@"; do
        if [[ "$_f" -eq 1 ]]; then
            grep -q 'dq_subst_spans' "$_a" 2>/dev/null && printf 'walker\n' >> "$LOOM_16827_LOG"
            _f=0
        fi
        [[ "$_a" == "-f" ]] && _f=1
    done
    command awk "$@"
}
EOF
: > "$UQ_AWK_ROUTINE_LOG"
make_input 'echo $(git rev-parse HEAD)' "$DQ_MAIN" \
    | env "BASH_ENV=$UQ_AWK_ENV" "LOOM_16827_LOG=$UQ_AWK_ROUTINE_LOG" "$GUARD" >/dev/null 2>&1 || true
: > "$UQ_AWK_IDIOM_LOG"
make_input "echo \$(cp /tmp/src.txt $DQ_MAIN/evil.sh)" "$DQ_MAIN" \
    | env "BASH_ENV=$UQ_AWK_ENV" "LOOM_16827_LOG=$UQ_AWK_IDIOM_LOG" "$GUARD" >/dev/null 2>&1 || true

TOTAL=$((TOTAL + 1))
if ! grep -q 'walker' "$UQ_AWK_ROUTINE_LOG" >/dev/null 2>&1; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: uq-subst hot path: echo \$(git rev-parse HEAD) starts no substitution walker"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: uq-subst hot path: echo \$(git rev-parse HEAD) started the substitution walker"
    echo "       The bash gate in dq_subst_span_text() must return before the awk fork for a command"
    echo "       with a substitution but no double quote and none of the five command words."
fi
TOTAL=$((TOTAL + 1))
if grep -q 'walker' "$UQ_AWK_IDIOM_LOG" >/dev/null 2>&1; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: uq-subst hot path control: the measurement does see the walker for a command naming a command word"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: uq-subst hot path control: the walker was not observed for echo \$(cp ...)"
    echo "       Without this the row above passes vacuously."
fi
rm -rf "$UQ_AWK_DIR"

rm -rf "$DQ_MAIN"

echo ""
echo -e "${YELLOW}--- Span pre-filter vs. the scanner's idioms (drift pin, #16823) ---${NC}"

# The second scan runs only for a span that dq_span_scanworthy() (or, for a
# span with no double-quoted ancestor, dq_span_cmdword()) says could hold a
# target, and the walker itself starts only when the bash gate in
# dq_subst_span_text() admits the command. Both are pure optimizations only
# while they name every command-word idiom the scanner keys on: a new
# `toks[1] == "…"` write idiom added to the scanner without a matching entry
# in each would be skipped silently for a substitution carrying it. Pinned on
# the SOURCE, the way test-guard-awk-portability.sh pins its lexer shapes.
DQ_SCAN_REGION="$(awk '/^function emit_redirs\(cwd/{f=1} f&&/^    \}'"'"'$/{exit} f' "$GUARD")"
DQ_SCAN_WORDS="$(printf '%s\n' "$DQ_SCAN_REGION" | grep -o -E 'toks\[1\] == "[A-Za-z_]+"' |
    sed -E 's/.*"([A-Za-z_]+)"/\1/' | sort -u)"
# The words the scanner matches on toks[1] that are NOT write idioms: the
# cd/pushd/popd cwd tracker.
DQ_NON_IDIOM=' cd popd pushd '
DQ_FILTER_LINE="$(grep -E '^    return t ~ /\(\^\|\[\^A-Za-z0-9_\]\)' "$GUARD" | head -1 || true)"
DQ_FILTER_GROUP="$(printf '%s' "$DQ_FILTER_LINE" | sed -E 's/.*\(([a-z|]+)\).*/\1/')"
# The same five words as the bash substring gate spells them (`*tee*|*sed*|…`).
DQ_GATE_REGION="$(awk '/^dq_subst_span_text\(\) \{/{f=1} f&&/^\}/{exit} f' "$GUARD")"
DQ_GATE_WORDS="$(printf '%s\n' "$DQ_GATE_REGION" | { grep -o -E '\*[a-z]+\*' || true; } | tr -d '*' | sort -u | tr '\n' ' ')"

TOTAL=$((TOTAL + 1))
if [[ -z "$DQ_FILTER_GROUP" || "$DQ_FILTER_GROUP" == "$DQ_FILTER_LINE" ]]; then
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: dq_span_cmdword() command-word group found in the guard source"
    echo "       Got: ${DQ_FILTER_LINE:-<no match>}"
else
    DQ_MISSING=""
    for DQ_WORD in $DQ_SCAN_WORDS; do
        [[ "$DQ_NON_IDIOM" == *" $DQ_WORD "* ]] && continue
        [[ "|$DQ_FILTER_GROUP|" == *"|$DQ_WORD|"* ]] || DQ_MISSING="$DQ_MISSING $DQ_WORD(awk)"
        [[ " $DQ_GATE_WORDS " == *" $DQ_WORD "* ]] || DQ_MISSING="$DQ_MISSING $DQ_WORD(bash-gate)"
    done
    if [[ -z "$DQ_MISSING" ]]; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: the span pre-filters name every command-word write idiom of the scanner ($DQ_FILTER_GROUP)"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: the span pre-filters are missing scanner idiom(s):$DQ_MISSING"
        echo "       Add each to dq_span_cmdword() and to the case gate in dq_subst_span_text() in $GUARD,"
        echo "       or a substitution carrying it is never scanned."
    fi
fi

echo ""

# =========================================================================

print_summary
