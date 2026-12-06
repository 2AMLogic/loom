#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — a bare
# redirection operator GLUED to the END of a redirect token the cp/mv scan
# skips displaces the cp/mv destination (#16952).
#
# Sibling of test-guard-destructive-write-confinement.sh, which owns the rest
# of the #4178 Bash-tool write-confinement surface, among it the SPACED and
# the plainly ATTACHED output-redirect twins of these rows (its #16830 block).
# Shared fixtures, assertions and the GUARD path live in
# tests/hooks/lib/guard-destructive-harness.sh exactly as they do there.
#
# The cp/mv scan of extract_write_targets() takes the LAST non-flag token as
# the destination. A redirection is kept out of that list by tests that read
# the operator at the START of a token and then skip the token whole: the
# stdin exclusion (#5369), the numbered-fd exclusion (#6326) and the two
# output-redirect tests of #16830. bash ends a word at its first unquoted
# operator byte, so a second operator glued to the END of one of those tokens
# is a bare operator all the same, and its operand is the NEXT word:
#
#     cp /tmp/a <main>/p.sh </dev/null< /dev/null   -> ALLOWED, copied into <main>
#     cp /tmp/a <main>/p.sh < /dev/null             -> denied
#
# The operand of the glued operator stayed in the list, became the LAST word
# and was judged as the destination in place of the real one. The scan now
# takes it with the same skip (glued_tail_op() / glued_tail_end()), so the
# real destination is what gets judged.
#
# Every case runs with cwd = the linked managed worktree and names the MAIN
# checkout by absolute path.
#
# Usage: ./tests/hooks/test-guard-destructive-cp-mv-glued-tail.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

WT_REPO_LINKED=$(make_wt_repo_linked)
WT_LINKED_DIR="$WT_REPO_LINKED/.loom/worktrees/issue-1"
TAIL_MAIN="$WT_REPO_LINKED/defaults/hooks"
TAIL_LOG="/tmp/loom-test-$$-16952.log"
TAIL_NAMED="write to '[^']*defaults/hooks/p\.sh'"

echo -e "${YELLOW}--- cp/mv destination displaced by an operator glued to a skipped redirect token (#16952) ---${NC}"
# =========================================================================

# --- the reported rows: false ALLOW, now denied with the REAL destination
# named (never the redirect operand) ---
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with '</dev/null<' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh </dev/null< /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): mv into the main checkout with '</dev/null<' denies naming the real destination" \
    "mv /tmp/a $TAIL_MAIN/p.sh </dev/null< /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with '</dev/null<<EOF>' and a heredoc body denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh </dev/null<<EOF> /dev/null
body
EOF" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with '<<EOF 2>/dev/null>' and a heredoc body denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh <<EOF 2>/dev/null> /dev/null
body
EOF" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with '>a>' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh >a> /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"

# --- the same tail on the token the STDIN exclusion skips (#5369) ---
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with an fd-prefixed '0</dev/null<' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh 0</dev/null< /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with a herestring glued behind '</dev/null' and '>' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh </dev/null<<<x> /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with a bare '<<' glued behind '</dev/null' denies naming the real destination (the next word is the delimiter)" \
    "cp /tmp/a $TAIL_MAIN/p.sh </dev/null<< EOF
body
EOF" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with a '<<-' glued behind '</dev/null' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh </dev/null<<- EOF
body
EOF" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with '</dev/null<>' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh </dev/null<> /tmp/loom-test-$$-16952-rw.txt" "$TAIL_NAMED" "$WT_LINKED_DIR"
# A quoted stretch inside the attached word does not hide the operator after it.
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with a partly quoted '</dev/'null'<' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh </dev/'null'< /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"

# --- the same tail on the token the NUMBERED-FD exclusion skips (#6326) ---
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with '2>/dev/null<' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh 2>/dev/null< /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with '2>/dev/null>>' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh 2>/dev/null>> /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with '2>><log>>' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh 2>>$TAIL_LOG> /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with an attached '{o}>/dev/null>' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh {o}>/dev/null> /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"

# --- the same tail on the token the OUTPUT-REDIRECT tests of #16830 skip ---
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with '>/dev/null>' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh >/dev/null> /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with an attached '>> <log>>' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh >>$TAIL_LOG> /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with an attached '&>/dev/null>' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh &>/dev/null> /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with an attached '&>>/dev/null>' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh &>>/dev/null> /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"

# --- CHAINED: an operand word that itself ends in an operator opens the next
# redirect; the LAST operand word must not take the destination slot either ---
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp with '</dev/null< /tmp/x> /dev/null' keeps the main-checkout destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh </dev/null< /tmp/x> /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp with '2>/dev/null> /tmp/x< /dev/null' keeps the main-checkout destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh 2>/dev/null> /tmp/x< /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"

# --- the word a BARE operator consumes carries the same glued tail ---
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with '< /dev/null<' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh < /dev/null< /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with '> /dev/null<' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh > /dev/null< /tmp/x" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with '> /dev/null>' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh > /dev/null> /tmp/x" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with '2> /dev/null>' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh 2> /dev/null> /tmp/x" "$TAIL_NAMED" "$WT_LINKED_DIR"

# --- the operand of the glued operator: a process substitution is one word,
# never a cp/mv operand ---
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with '</dev/null>' and a '>(cat)' operand denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh </dev/null> >(cat)" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with '</dev/null<' and a '<(cat)' operand denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh </dev/null< <(cat)" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with a QUOTED glued-redirect operand containing a space denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh </dev/null> \"/tmp/loom-test-$$-16952 out.log\"" "$TAIL_NAMED" "$WT_LINKED_DIR"

# --- the same escape through the ordinary cp/mv shapes ---
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp with a QUOTED main-checkout destination and a glued tail denies naming the real destination" \
    "cp /tmp/a \"$TAIL_MAIN/p.sh\" </dev/null< /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp with a single-quoted main-checkout destination and a glued tail denies naming the real destination" \
    "cp /tmp/a '$TAIL_MAIN/p.sh' </dev/null< /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): several sources copied into a main-checkout DIRECTORY with a glued tail deny naming that directory" \
    "cp /tmp/a /tmp/b $TAIL_MAIN/ </dev/null< /dev/null" "defaults/hooks'" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cd <main root> && cp to a relative main-checkout path with a glued tail denies naming the real destination" \
    "cd $WT_REPO_LINKED && cp /tmp/a defaults/hooks/p.sh </dev/null< /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny "cp-mv-glued-tail (#16952): sudo cp into the main checkout with a glued tail denies" \
    "sudo cp /tmp/a $TAIL_MAIN/p.sh </dev/null< /dev/null" "$WT_LINKED_DIR"
assert_deny "cp-mv-glued-tail (#16952): cp -r of a directory tree into the main checkout with a glued tail denies" \
    "cp -r /tmp/loom-test-$$-16952-src $TAIL_MAIN/ </dev/null< /dev/null" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp with a glued tail before ';' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh </dev/null< /dev/null; echo done" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp with a glued tail before '&&' denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh </dev/null< /dev/null && echo done" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp with a tab on each side of the attached '>a>' and its operand denies naming the real destination" \
    "$(printf 'cp\t/tmp/a\t%s/p.sh\t>a>\t/dev/null' "$TAIL_MAIN")" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp with a tab on each side of the attached '2>/dev/null>' and its operand denies naming the real destination" \
    "$(printf 'cp\t/tmp/a\t%s/p.sh\t2>/dev/null>\t/dev/null' "$TAIL_MAIN")" "$TAIL_NAMED" "$WT_LINKED_DIR"

# --- the redirect OPERAND is a write too. It used to be judged only because
# it stood in the destination slot; now that it no longer does, a
# main-checkout operand still denies, by its own name ---
assert_deny_reason_matches "cp-mv-glued-tail (#16952): 'cp /tmp/a /tmp/b </dev/null> <main>/p.sh' denies naming the redirect operand" \
    "cp /tmp/a /tmp/b </dev/null> $TAIL_MAIN/p.sh" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): a main-checkout redirect operand at the end of a chain denies naming it" \
    "cp /tmp/a /tmp/b </dev/null< /tmp/x> $TAIL_MAIN/p.sh" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): a '<>' read-write operand in the main checkout denies naming it" \
    "cp /tmp/a /tmp/b </dev/null<> $TAIL_MAIN/p.sh" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952): a '>(tee ...)' operand writing into the main checkout denies naming that file" \
    "cp /tmp/a /tmp/b </dev/null> >(tee $TAIL_MAIN/p.sh)" "$TAIL_NAMED" "$WT_LINKED_DIR"

# --- controls: the neighbors of this fix keep denying exactly as before ---
assert_deny_reason_matches "cp-mv-glued-tail (#16952 control, #5369): cp into the main checkout with a spaced '< /dev/null' still denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh < /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952 control, #5369): cp into the main checkout with an attached '</dev/null' still denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh </dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "cp-mv-glued-tail (#16952 control): cp into the main checkout with '>a > /dev/null' (the second operator spaced) still denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh >a > /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"
assert_deny "cp-mv-glued-tail (#16952 control, #6326): cp into the main checkout with a trailing '2>/dev/null' still denies" \
    "cp /tmp/a $TAIL_MAIN/p.sh 2>/dev/null" "$WT_LINKED_DIR"
assert_deny "cp-mv-glued-tail (#16952 control, #16830): cp into the main checkout with a trailing '> /dev/null' still denies" \
    "cp /tmp/a $TAIL_MAIN/p.sh > /dev/null" "$WT_LINKED_DIR"
assert_deny "cp-mv-glued-tail (#16952 control): cp into the main checkout with no redirect still denies" \
    "cp /tmp/a $TAIL_MAIN/p.sh" "$WT_LINKED_DIR"
assert_deny "cp-mv-glued-tail (#16952 control): sed -i on a main-checkout file with a glued tail still denies" \
    "sed -i 's/a/b/' $WT_REPO_LINKED/README.md </dev/null< /dev/null" "$WT_LINKED_DIR"
assert_deny "cp-mv-glued-tail (#16952 control): tee into the main checkout with a glued tail still denies" \
    "echo x | tee $WT_REPO_LINKED/README.md </dev/null< /dev/null" "$WT_LINKED_DIR"

# --- no new false positive: only confined writes deny. A harmless
# destination keeps allowing with the very operators that used to hide it ---
assert_allow "cp-mv-glued-tail (#16952): cp to /tmp with '</dev/null<' allows" \
    "cp /tmp/a /tmp/b </dev/null< /dev/null" "$WT_LINKED_DIR"
assert_allow "cp-mv-glued-tail (#16952): mv within /tmp with '</dev/null<' allows" \
    "mv /tmp/a /tmp/b </dev/null< /dev/null" "$WT_LINKED_DIR"
assert_allow "cp-mv-glued-tail (#16952): cp to /tmp with '>a>' allows" \
    "cp /tmp/a /tmp/b >a> /dev/null" "$WT_LINKED_DIR"
assert_allow "cp-mv-glued-tail (#16952): cp to /tmp with a herestring glued behind '</dev/null' allows" \
    "cp /tmp/a /tmp/b </dev/null<<<x> /dev/null" "$WT_LINKED_DIR"
assert_allow "cp-mv-glued-tail (#16952): cp to /tmp with a chained glued tail allows" \
    "cp /tmp/a /tmp/b </dev/null< /tmp/x> /dev/null" "$WT_LINKED_DIR"
assert_allow "cp-mv-glued-tail (#16952): cp to a worktree file with a glued tail allows" \
    "cp /tmp/a $WT_LINKED_DIR/x </dev/null> /dev/null" "$WT_LINKED_DIR"
assert_allow "cp-mv-glued-tail (#16952): cp to a worktree-relative path with a glued tail allows" \
    "cp /tmp/a src/f </dev/null< /dev/null" "$WT_LINKED_DIR"
assert_allow "cp-mv-glued-tail (#16952): cp whose SOURCE is in the main checkout with a glued tail and a /tmp destination allows (only the destination is a write)" \
    "cp $TAIL_MAIN/p.sh /tmp/b </dev/null< /dev/null" "$WT_LINKED_DIR"
assert_allow "cp-mv-glued-tail (#16952): cp with a '>(cat)' operand and a /tmp destination allows" \
    "cp /tmp/a /tmp/b </dev/null> >(cat)" "$WT_LINKED_DIR"
# The operand of a glued STDIN operator is a file read FROM. Judged as the
# destination until now, it denied a copy that writes nothing there.
assert_allow "cp-mv-glued-tail (#16952): cp to /tmp with '</dev/null<' reading a main-checkout file allows (the tail operand is read, not written)" \
    "cp /tmp/a /tmp/b </dev/null< $TAIL_MAIN/src.txt" "$WT_LINKED_DIR"

# --- the operands of glued OUTPUT operators are judged after the destination,
# so a long chain cannot push the destination out of the judged window (#16878) ---
_tail_chain="x1>"
for _i in $(seq 2 25); do _tail_chain="$_tail_chain x${_i}>"; done
assert_deny_reason_matches "cp-mv-glued-tail (#16952): cp into the main checkout with a chain of 25 glued redirect operands denies naming the real destination" \
    "cp /tmp/a $TAIL_MAIN/p.sh </dev/null< $_tail_chain /dev/null" "$TAIL_NAMED" "$WT_LINKED_DIR"

# --- an escaped or quoted operator byte at the end of a consumed word is
# DATA, not the operator: nothing after that word is consumed ---
assert_allow "cp-mv-glued-tail (#16952): a backslash-escaped 'b<' stdin file is data -- '/tmp/d' stays the destination, allows" \
    "cp /tmp/a $TAIL_MAIN/p.sh < b\\< /tmp/d" "$WT_LINKED_DIR"
assert_allow "cp-mv-glued-tail (#16952): a single-quoted 'b<' stdin file is data -- '/tmp/d' stays the destination, allows" \
    "cp /tmp/a $TAIL_MAIN/p.sh < 'b<' /tmp/d" "$WT_LINKED_DIR"
assert_allow "cp-mv-glued-tail (#16952): a double-quoted 'b<' stdin file is data -- '/tmp/d' stays the destination, allows" \
    "cp /tmp/a $TAIL_MAIN/p.sh < \"b<\" /tmp/d" "$WT_LINKED_DIR"
# ...and an escaped backslash in front of it leaves the operator live.
assert_deny_reason_matches "cp-mv-glued-tail (#16952): an escaped backslash before '<' leaves the operator live -- the main-checkout path is the destination again, denies" \
    "cp /tmp/a $TAIL_MAIN/p.sh < b\\\\< /tmp/d" "$TAIL_NAMED" "$WT_LINKED_DIR"

# --- the category toggle still switches the whole check off ---
assert_allow_env "cp-mv-glued-tail (#16952): LOOM_GUARD_WORKTREE_ISOLATION=0 -> cp into the main checkout with a glued tail allows" \
    "LOOM_GUARD_WORKTREE_ISOLATION=0" "cp /tmp/a $TAIL_MAIN/p.sh </dev/null< /dev/null" "$WT_LINKED_DIR"

rm -rf "$WT_REPO_LINKED"

echo ""

# =========================================================================

print_summary
