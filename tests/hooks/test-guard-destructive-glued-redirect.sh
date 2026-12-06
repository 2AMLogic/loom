#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — an output
# operator GLUED to the word before it, under worktree-write-confinement
# (#16829).
#
# Background: extract_write_targets() splits a command segment on whitespace
# and recognizes `>` / `>>` only at the START of a token. bash splits
# `WORD>target` at the operator, so `cat src>MAIN/f`, `cat src> MAIN/f` and
# `cat src>> MAIN/f` are the same write as the spaced control `cat src > MAIN/f`
# -- but the whitespace split keeps each of them inside ONE token, where no
# token-start pattern sees the operator. From a Loom-managed worktree every
# glued spelling therefore silently ALLOWed a write into the main checkout
# while its spaced control denied.
#
# The fix is an additive pass inside emit_redirs() (emit_glued_gt()): it reads
# the quote-masked token (mtoks[]), so it inherits the guards that already stop
# a `>` which is DATA from being read as an operator, and it never rewrites
# toks[] -- so the cp/mv/tee/sed -i/mkdir operand loops see exactly the tokens
# they saw before.
#
# This suite asserts, from a real linked-worktree cwd (.loom-managed):
#   (a) the glued spellings deny, with the target named in the reason -- the
#       `src>`, `src> `, `src>>` file forms and the glued `>(tee …)` process
#       substitution, whose spaced form the existing arm already read
#   (b) the spaced controls keep denying
#   (c) a glued target outside the main checkout keeps allowing
#   (d) a `>` that is data keeps its verdict (worktree cwd AND main cwd -- a
#       relative phantom target is only visible from the main cwd)
#   (e) the discriminating neighbours of (d): NOT data, so they deny
#   (f) the other write idioms keep their verdict when a glued redirect rides
#       along, including the fully-glued cp destination that denied before
#
# Usage: ./tests/hooks/test-guard-destructive-glued-redirect.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- glued > / >> operator (guards.worktreeIsolation, #16829) ---${NC}"
# =========================================================================
#
# Fixture: a throwaway repo with a REAL linked git worktree carrying the
# `.loom-managed` sentinel (make_wt_repo_linked -- the canonical builder setup,
# `cd .loom/worktrees/issue-N`). The main checkout is MAIN_TARGET's parent.

WT_REPO_LINKED=$(make_wt_repo_linked)
WT_LINKED_DIR="$WT_REPO_LINKED/.loom/worktrees/issue-1"
MAIN_TARGET="$WT_REPO_LINKED/defaults/hooks/evil.sh"
TMP_OUT="/tmp/loom-glued-redirect-$$.txt"

# --- (a) the glued operator is the same write as the spaced control ---------
GLUED_REASON="write to '[^']*defaults/hooks/evil\\.sh'"
assert_deny_reason_matches "glued-redirect (a1): 'cat src.txt>MAIN/evil.sh' denies, target named" \
    "cat src.txt>$MAIN_TARGET" "$GLUED_REASON" "$WT_LINKED_DIR"
assert_deny_reason_matches "glued-redirect (a2): 'cat src.txt> MAIN/evil.sh' denies, target named" \
    "cat src.txt> $MAIN_TARGET" "$GLUED_REASON" "$WT_LINKED_DIR"
assert_deny_reason_matches "glued-redirect (a3): 'cat src.txt>> MAIN/evil.sh' denies, target named" \
    "cat src.txt>> $MAIN_TARGET" "$GLUED_REASON" "$WT_LINKED_DIR"
# The same trio with LOOM_WORKTREE_PATH published, the other way a session
# names its worktree.
assert_deny_in_worktree "glued-redirect (a4): 'cat src.txt>MAIN/evil.sh' denies with LOOM_WORKTREE_PATH set" \
    "cat src.txt>$MAIN_TARGET" "$WT_LINKED_DIR"
assert_deny_in_worktree "glued-redirect (a5): 'cat src.txt> MAIN/evil.sh' denies with LOOM_WORKTREE_PATH set" \
    "cat src.txt> $MAIN_TARGET" "$WT_LINKED_DIR"
assert_deny_in_worktree "glued-redirect (a6): 'cat src.txt>> MAIN/evil.sh' denies with LOOM_WORKTREE_PATH set" \
    "cat src.txt>> $MAIN_TARGET" "$WT_LINKED_DIR"

assert_deny "glued-redirect (a7): 'cat src.txt>>MAIN/evil.sh' (append, fully glued) denies" \
    "cat src.txt>>$MAIN_TARGET" "$WT_LINKED_DIR"
assert_deny "glued-redirect (a8): 'echo hi>MAIN/evil.sh' (command word glued to the operator) denies" \
    "echo hi>$MAIN_TARGET" "$WT_LINKED_DIR"
assert_deny "glued-redirect (a9): glued target that is a main-checkout DIRECTORY denies" \
    "cat src.txt>$WT_REPO_LINKED/defaults/hooks" "$WT_LINKED_DIR"
assert_deny "glued-redirect (a10): glued RELATIVE target after 'cd <main>' denies (cwd tracked)" \
    "cd $WT_REPO_LINKED && cat src.txt>evil.sh" "$WT_LINKED_DIR"
assert_deny "glued-redirect (a11): glued target reached through a same-command \$VAR assignment denies" \
    "DEST=$MAIN_TARGET; cat src.txt>\$DEST" "$WT_LINKED_DIR"
assert_deny "glued-redirect (a12): glued target that is an UNRESOLVABLE \$VAR fails closed (#4921)" \
    "cat src.txt>\$GLUED_DEST_NOT_ASSIGNED_ANYWHERE" "$WT_LINKED_DIR"
# bash ends the operand word at the next operator, so one token can carry two
# redirections: `<MAIN>/evil.sh>b.log` is `> <MAIN>/evil.sh` then `> b.log`.
assert_deny "glued-redirect (a13): TWO glued operators in one token -- the first operand lands in main" \
    "cat src.txt>$MAIN_TARGET>b.log" "$WT_LINKED_DIR"
assert_deny "glued-redirect (a14): glued operator in a LATER '&&' segment denies" \
    "cd $WT_LINKED_DIR && cat src.txt>$MAIN_TARGET" "$WT_LINKED_DIR"
# A process substitution into tee is the same shape with the same root cause:
# the spaced operator is read by the `>(tee` arm (#13814); glued to the word
# before it, that arm never saw the operator.
assert_deny "glued-redirect (a15): 'echo x>(tee MAIN/evil.sh)' denies (the tee operands are write targets)" \
    "echo x>(tee $MAIN_TARGET)" "$WT_LINKED_DIR"
assert_deny "glued-redirect (a16): control 'echo x >(tee MAIN/evil.sh)' still denies" \
    "echo x >(tee $MAIN_TARGET)" "$WT_LINKED_DIR"
assert_allow "glued-redirect (a17): 'echo x>(tee /tmp/…)' allows" \
    "echo x>(tee $TMP_OUT)" "$WT_LINKED_DIR"

# --- (b) the spaced controls keep denying -----------------------------------
assert_deny "glued-redirect (b1): control 'cat src.txt >MAIN/evil.sh' still denies" \
    "cat src.txt >$MAIN_TARGET" "$WT_LINKED_DIR"
assert_deny "glued-redirect (b2): control 'cat src.txt >>MAIN/evil.sh' still denies" \
    "cat src.txt >>$MAIN_TARGET" "$WT_LINKED_DIR"
assert_deny "glued-redirect (b3): control 'cat src.txt > MAIN/evil.sh' still denies" \
    "cat src.txt > $MAIN_TARGET" "$WT_LINKED_DIR"
assert_deny "glued-redirect (b4): control 'cat src.txt 2>MAIN/evil.sh' (fd-prefixed, attached) still denies" \
    "cat src.txt 2>$MAIN_TARGET" "$WT_LINKED_DIR"
assert_deny "glued-redirect (b5): control 'echo hi &2> MAIN/evil.sh' still denies" \
    "echo hi &2> $MAIN_TARGET" "$WT_LINKED_DIR"

# --- (c) a glued target OUTSIDE the main checkout keeps allowing ------------
assert_allow "glued-redirect (c1): 'cat src.txt>/tmp/…' allows" \
    "cat src.txt>$TMP_OUT" "$WT_LINKED_DIR"
assert_allow "glued-redirect (c2): 'cat src.txt>>/tmp/…' allows" \
    "cat src.txt>>$TMP_OUT" "$WT_LINKED_DIR"
assert_allow "glued-redirect (c3): 'cat src.txt> /tmp/…' allows" \
    "cat src.txt> $TMP_OUT" "$WT_LINKED_DIR"
assert_allow "glued-redirect (c4): 'cat src.txt>/dev/null' allows" \
    "cat src.txt>/dev/null" "$WT_LINKED_DIR"
assert_allow "glued-redirect (c5): glued ABSOLUTE target inside the worktree allows" \
    "cat src.txt>$WT_LINKED_DIR/out.txt" "$WT_LINKED_DIR"
assert_allow "glued-redirect (c6): glued RELATIVE target inside the worktree allows" \
    "cat src.txt>out.txt" "$WT_LINKED_DIR"
assert_allow "glued-redirect (c7): glued './'-relative target inside the worktree allows" \
    "cat src.txt>./out.txt" "$WT_LINKED_DIR"
assert_allow "glued-redirect (c8): 'cat src.txt> <worktree>/out.txt' allows" \
    "cat src.txt> $WT_LINKED_DIR/out.txt" "$WT_LINKED_DIR"
assert_allow "glued-redirect (c9): glued dup-to-fd 'cat src.txt>&2' writes no file, allows" \
    "cat src.txt>&2" "$WT_LINKED_DIR"

# --- (d) a `>` that is DATA keeps its verdict: ALLOW ------------------------
# Every command below contains a `>` glued to the preceding byte that bash
# does NOT read as an operator. They allow today and must keep allowing.
assert_allow "glued-redirect (d1): double-quoted 'a>b' is data" \
    'echo "a>b"' "$WT_LINKED_DIR"
assert_allow "glued-redirect (d2): single-quoted 'a>b' is data" \
    "echo 'a>b'" "$WT_LINKED_DIR"
assert_allow "glued-redirect (d3): glued comparison inside [[ ]] is data" \
    "[[ \$a > \$b ]] && echo hi" "$WT_LINKED_DIR"
assert_allow "glued-redirect (d4): glued comparison inside (( )) is data" \
    '(( x > y )) && echo hi' "$WT_LINKED_DIR"
assert_allow "glued-redirect (d5): glued comparison inside \$(( )) is data" \
    "echo \$(( x>y ))" "$WT_LINKED_DIR"
assert_allow "glued-redirect (d6): '>' inside a quoted awk program is data" \
    "awk '{if (\$1 > 5) print}' src.txt" "$WT_LINKED_DIR"
assert_allow "glued-redirect (d7): backslash-escaped 'a\>b' is data" \
    'echo a\>b' "$WT_LINKED_DIR"
assert_allow "glued-redirect (d8): escaped comparison 'expr \$a \> \$b' is data" \
    "expr \$a \\> \$b" "$WT_LINKED_DIR"
assert_allow "glued-redirect (d9): '>' inside a parameter expansion '\${x%>}' is data" \
    "echo \${x%>}" "$WT_LINKED_DIR"
assert_allow "glued-redirect (d10): '>' inside an assigned-then-expanded '\${x%>}' is data" \
    "x=\"a>\"; echo \${x%>}" "$WT_LINKED_DIR"
assert_allow "glued-redirect (d11): '>' inside a default-value expansion '\${x:-a>b}' is data" \
    "echo \${x:-a>b}" "$WT_LINKED_DIR"
assert_allow "glued-redirect (d12): '>' inside a NESTED expansion '\${x:-\${y%>}}' is data" \
    "echo \${x:-\${y%>}}" "$WT_LINKED_DIR"
assert_allow "glued-redirect (d13): '>' quoted inside a commit message is data" \
    "git commit -m \"price > \$5 total\"" "$WT_LINKED_DIR"
assert_allow "glued-redirect (d14): '>' inside a heredoc body is data" \
    "cat <<EOF
a > b
EOF" "$WT_LINKED_DIR"
# The same data shapes from the MAIN-checkout cwd. A relative phantom target
# resolves against cwd there, so this is where a misread `>` would turn into a
# false DENY of an ordinary write-free command.
assert_allow "glued-redirect (d15): MAIN cwd, double-quoted 'a>b' is data" \
    'echo "a>b"' "$WT_REPO_LINKED"
assert_allow "glued-redirect (d16): MAIN cwd, glued comparison inside [[ ]] is data" \
    "[[ \$a > \$b ]] && echo hi" "$WT_REPO_LINKED"
assert_allow "glued-redirect (d17): MAIN cwd, glued comparison inside (( )) is data" \
    '(( x > y )) && echo hi' "$WT_REPO_LINKED"
assert_allow "glued-redirect (d18): MAIN cwd, backslash-escaped 'a\>b' is data" \
    'echo a\>b' "$WT_REPO_LINKED"
assert_allow "glued-redirect (d19): MAIN cwd, '>' inside '\${x%>}' is data" \
    "echo \${x%>}" "$WT_REPO_LINKED"
assert_allow "glued-redirect (d20): MAIN cwd, '>' inside '\${x:-a>b}' is data" \
    "echo \${x:-a>b}" "$WT_REPO_LINKED"
# Review of #16853: an expansion or arithmetic context that spans tokens or
# quotes. Each prints/assigns only; Bash leaves the directory empty.
assert_allow "glued-redirect (d21): MAIN cwd, '\${l:-default a>b}' opened in an earlier token is data" \
    'echo ${label:-default a>b}' "$WT_REPO_LINKED"
assert_allow "glued-redirect (d22): MAIN cwd, quoted '}' inside '\${l:-'"'"'}'"'"'a>b}' does not close it" \
    "echo \${label:-'}'a>b}" "$WT_REPO_LINKED"
assert_allow "glued-redirect (d23): MAIN cwd, array subscript 'scores[2>1]=ok' is arithmetic" \
    'scores[2>1]=ok; echo "${scores[1]}"' "$WT_REPO_LINKED"
assert_allow "glued-redirect (d24): MAIN cwd, bracket arithmetic 'echo \$[2>1]' is data" \
    'echo $[2>1]' "$WT_REPO_LINKED"
assert_deny "glued-redirect (d25): MAIN cwd, a '>' AFTER the multi-token expansion closes still denies" \
    'echo ${label:-default a}>'"$MAIN_TARGET" "$WT_LINKED_DIR"
assert_deny "glued-redirect (d26): MAIN cwd, 'cat x[1]>MAIN/f' (argument, not assignment) still denies" \
    'cat x[1]>'"$MAIN_TARGET" "$WT_LINKED_DIR"

# --- (e) the discriminating neighbours of (d): NOT data, so they deny -------
# An EVEN number of backslashes leaves the `>` an operator (`a\\>f` passes the
# word `a\` and writes f); one escaped `>` followed by a real one is `a\` then
# a redirect; a `>` AFTER a closed `${...}` is an operator again; and a brace
# with no `$` in front of it is a brace expansion, not an expansion span.
assert_deny "glued-redirect (e1): an EVEN run of backslashes before the operator leaves it a real redirect" \
    'echo a\\>'"$MAIN_TARGET" "$WT_LINKED_DIR"
assert_deny "glued-redirect (e2): an escaped '>' immediately followed by the real operator is a real redirect" \
    'echo a\>>'"$MAIN_TARGET" "$WT_LINKED_DIR"
assert_deny "glued-redirect (e3): operator AFTER a closed expansion 'echo \${x%>}>MAIN/evil.sh' denies" \
    "echo \${x%>}>$MAIN_TARGET" "$WT_LINKED_DIR"
assert_allow "glued-redirect (e4): the same shape aimed at /tmp allows" \
    "echo \${x%>}>$TMP_OUT" "$WT_LINKED_DIR"
assert_deny "glued-redirect (e5): brace WITHOUT '\$' 'echo {a>MAIN/evil.sh}' is a real redirect" \
    'echo {a>'"$MAIN_TARGET" "$WT_LINKED_DIR"
assert_deny "glued-redirect (e6): quoted 'a>b' followed by a glued real operator 'echo \"a>b\">MAIN/evil.sh' denies" \
    'echo "a>b">'"$MAIN_TARGET" "$WT_LINKED_DIR"
assert_deny "glued-redirect (e7): closed \$(( )) followed by a glued real operator denies" \
    "echo \$(( x > y ))>$MAIN_TARGET" "$WT_LINKED_DIR"
assert_deny "glued-redirect (e8): quoted awk program followed by a glued real operator denies" \
    "awk '{if (\$1 > 5) print}' src.txt>$MAIN_TARGET" "$WT_LINKED_DIR"

# --- (f) other write idioms keep their verdict with a glued redirect --------
# (f1) is the regression guard for the pass being ADDITIVE. Before the fix the
# glued token `<MAIN>/evil.sh>/dev/null` was the LAST cp operand and denied; a
# fix that really split the token would hand cp the operands `<MAIN>/evil.sh`
# and `/dev/null`, and the LAST one would displace the real destination.
assert_deny "glued-redirect (f1): 'cp /tmp/a MAIN/evil.sh>/dev/null' still denies (destination not displaced)" \
    "cp /tmp/a $MAIN_TARGET>/dev/null" "$WT_LINKED_DIR"
assert_deny "glued-redirect (f2): 'cp /tmp/a /tmp/b>MAIN/evil.sh' denies (the glued redirect writes main)" \
    "cp /tmp/a /tmp/b>$MAIN_TARGET" "$WT_LINKED_DIR"
assert_deny "glued-redirect (f3): 'echo x | tee /tmp/b>MAIN/evil.sh' denies" \
    "echo x | tee /tmp/b>$MAIN_TARGET" "$WT_LINKED_DIR"
assert_deny "glued-redirect (f4): 'mkdir -p /tmp/d>MAIN/evil.sh' denies" \
    "mkdir -p /tmp/d>$MAIN_TARGET" "$WT_LINKED_DIR"
assert_allow "glued-redirect (f5): 'cp /tmp/a /tmp/b>/tmp/c' allows" \
    "cp /tmp/a /tmp/b>/tmp/c" "$WT_LINKED_DIR"
assert_allow "glued-redirect (f6): 'cp /tmp/a /tmp/b><worktree>/out.txt' allows" \
    "cp /tmp/a /tmp/b>$WT_LINKED_DIR/out.txt" "$WT_LINKED_DIR"

rm -rf "$WT_REPO_LINKED"

echo ""

# =========================================================================

print_summary
