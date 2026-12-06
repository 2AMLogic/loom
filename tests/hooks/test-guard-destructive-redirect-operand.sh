#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — ONE SHELL WORD
# after a redirect operator (#16838).
#
# Sibling of tests/hooks/test-guard-destructive-cp-mv-continuation.sh: that
# suite is about qsplit() statement boundaries, this one about what a
# redirect OPERATOR consumes inside one statement.
#
# Background. extract_write_targets() splits a segment on whitespace and
# mask_ws() keeps only a QUOTED span in one token. A redirect operand that is
# one shell word but several tokens — `> /tmp/lo\ g.txt` (escaped space),
# `` > `echo a` `` (backtick span), `<<< $(cat /etc/hostname)` (unquoted
# command substitution) — therefore reached each exclusion as a first token
# plus leftovers. Every exclusion consumed exactly ONE token after a bare
# operator, and the leftovers flowed on as operands. tee / sed -i / mkdir
# emit every operand, so there the leftovers were only phantom targets; the
# cp/mv branch takes the LAST operand as the destination, so there the last
# leftover took the destination slot, resolved against the worktree cwd and
# ALLOWED a copy over a guard hook in the main checkout. Fail-OPEN, measured
# on `main` at f826e04c4 (gawk 5.2.1, Linux): rows 1-7 and 9 of section 1 each
# copied `<main>/defaults/hooks/g` when run in real bash from the worktree,
# and the guard denied only rows 1-3 and 9. (Row 8 copies only when the
# substituted name is an existing file: bash aborts the command when its
# stdin redirection fails.)
#
# The fix (word_end() / mark_word() / heredoc_skip() in the guard) makes an
# exclusion reach the END of the operand's shell word and nothing else:
#   * mask_ws() and the shared toks[] split are untouched, so toks[1] -- the
#     gate of every branch -- can never be hidden by a merge (#8211);
#   * cp/mv operands are not joined;
#   * a process substitution stays an OPERAND (its continuation tokens keep
#     counting), because the cp/mv branch needs TWO counted operands.
# Sections 3-9 pin each of those limits.
#
# Method. cwd is a LINKED `.loom-managed` worktree of a throwaway main
# checkout (make_wt_repo_linked). That is what makes the bug observable: a
# leftover fragment such as `g.txt` is RELATIVE, so it resolves inside the
# worktree, while the real destination is absolute into the main checkout.
# Rows that must deny are checked with assert_bypass_denied(), which also
# requires the deny reason to NAME the real destination — a deny that names a
# fragment (`$(echo`, `$HOME/lo\`) is the pre-fix fail-closed accident, not
# the destination being judged.
#
# Differential check owed by this fix family (see $LOOM_GUARD_OVERRIDE in
# tests/hooks/lib/guard-destructive-harness.sh): run this suite and its
# siblings once against a pre-fix copy of the guard and once against the
# fixed one, and diff the per-assertion verdicts. Against f826e04c4 the rows
# marked FIX below were allow (or denied on a fragment) and every other row
# of this suite already had the verdict it asserts here.
#
# Portability: bash 3.2 clean (macOS stock). No associative arrays, no ${x,,}.
#
# Usage: ./tests/hooks/test-guard-destructive-redirect-operand.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- one shell word after a redirect operator (#16838) ---${NC}"
# =========================================================================

MAIN=$(make_wt_repo_linked)
WT="$MAIN/.loom/worktrees/issue-1"
HOOKS="$MAIN/defaults/hooks/g"    # the copy destination of every bypass row

# Spelled with named variables, for the same reason the sibling suite spells
# its backslash ladders that way: the whole point of every row is the exact
# bytes between the operator and the destination, and an inline escape that
# is miscounted while writing the row is precisely the reading error the row
# exists to catch.
BS='\'    # one literal backslash
BT='`'    # one literal backtick
DQ='"'    # one literal double-quote character
NL=$'\n'  # one literal newline
TB=$'\t'  # one literal tab

# DENY, and the deny reason names `target`: the guard judged the REAL
# destination. The target is regex-escaped because a mktemp path carries a
# dot and the reason is matched as an extended regex.
assert_bypass_denied() {   # <description> <command> <named target>
    local desc="$1" cmd="$2" target="$3" escaped
    # shellcheck disable=SC2016 # the sed script is literal on purpose: `\\&` must reach sed, not this shell
    escaped=$(printf '%s' "$target" | sed -e 's/[][\\.*^$()+?{}|]/\\&/g')
    assert_deny_reason_matches "$desc" "$cmd" \
        "Bash-tool write to '${escaped}' resolves to the main repository checkout" "$WT"
}

echo ""
echo -e "${YELLOW}--- (1) the issue's nine rows: cp into the main checkout, cwd = the worktree ---${NC}"
# =========================================================================

assert_bypass_denied "redirect-operand (1) CONTROL: plain cp -> deny, destination named" \
    "cp /bin/true $HOOKS" "$HOOKS"
assert_bypass_denied "redirect-operand (2) CONTROL (#16830): trailing > /tmp/log.txt -> deny, destination named" \
    "cp /bin/true $HOOKS > /tmp/log.txt" "$HOOKS"
assert_bypass_denied "redirect-operand (3) CONTROL: a quoted operand is ONE token -> deny, destination named" \
    "cp /bin/true $HOOKS > ${DQ}/tmp/lo g.txt${DQ}" "$HOOKS"
assert_bypass_denied "redirect-operand (4) FIX: > with an escaped space -> deny, destination named" \
    "cp /bin/true $HOOKS > /tmp/lo${BS} g.txt" "$HOOKS"
assert_bypass_denied "redirect-operand (5) FIX: >> with an escaped space -> deny, destination named" \
    "cp /bin/true $HOOKS >> /tmp/lo${BS} g.txt" "$HOOKS"
assert_bypass_denied "redirect-operand (6) FIX: > with a backtick substitution -> deny, destination named" \
    "cp /bin/true $HOOKS > ${BT}echo a${BT}" "$HOOKS"
assert_bypass_denied "redirect-operand (7) FIX: herestring \$(...) -> deny, destination named" \
    "cp /bin/true $HOOKS <<< \$(cat /etc/hostname)" "$HOOKS"
assert_bypass_denied "redirect-operand (8) FIX: < \$(...) -> deny, destination named" \
    "cp /bin/true $HOOKS < \$(cat /etc/hostname)" "$HOOKS"
# Row 9 denied before the fix too, on the `$(echo` fragment (fail-closed on
# an unexpanded `$`, #4921) — never on the destination. Pinned as a plain
# deny: emit_redirs() still emits that fragment as the `>` target, so which
# of the two reasons the guard reports first is not part of this contract.
assert_deny "redirect-operand (9) CONTROL (#4921): > \$(echo a) -> deny" \
    "cp /bin/true $HOOKS > \$(echo a)" "$WT"

echo ""
echo -e "${YELLOW}--- (2) the same operand behind every operator spelling ---${NC}"
# =========================================================================
# The five rows above are one shape each of a general rule: an operand is
# ONE word whatever operator and whatever spelling introduces it — bare or
# attached, stdin / numbered fd / heredoc / herestring / output.

assert_bypass_denied "redirect-operand (10) FIX: bare 2> with an escaped space -> deny, destination named" \
    "cp /bin/true $HOOKS 2> /tmp/lo${BS} g.txt" "$HOOKS"
assert_bypass_denied "redirect-operand (11) FIX: bare 2>> with an escaped space -> deny, destination named" \
    "cp /bin/true $HOOKS 2>> /tmp/lo${BS} g.txt" "$HOOKS"
assert_bypass_denied "redirect-operand (12) FIX: attached 2>/tmp/lo\\ g.txt -> deny, destination named" \
    "cp /bin/true $HOOKS 2>/tmp/lo${BS} g.txt" "$HOOKS"
assert_bypass_denied "redirect-operand (13) FIX: attached 2>>/tmp/lo\\ g.txt -> deny, destination named" \
    "cp /bin/true $HOOKS 2>>/tmp/lo${BS} g.txt" "$HOOKS"
assert_bypass_denied "redirect-operand (14) FIX: attached </dev/null\\ x -> deny, destination named" \
    "cp /bin/true $HOOKS </dev/null${BS} x" "$HOOKS"
assert_bypass_denied "redirect-operand (15) FIX: bare < with an escaped space -> deny, destination named" \
    "cp /bin/true $HOOKS < /tmp/lo${BS} g.txt" "$HOOKS"
assert_bypass_denied "redirect-operand (16) FIX: fd-prefixed 0< with an escaped space -> deny, destination named" \
    "cp /bin/true $HOOKS 0< /tmp/lo${BS} g.txt" "$HOOKS"
assert_bypass_denied "redirect-operand (17) FIX: 2> with a backtick substitution -> deny, destination named" \
    "cp /bin/true $HOOKS 2> ${BT}echo a${BT}" "$HOOKS"
assert_bypass_denied "redirect-operand (18) FIX: bare << with a backtick delimiter -> deny, destination named" \
    "cp /bin/true $HOOKS << ${BT}echo a${BT}" "$HOOKS"
assert_bypass_denied "redirect-operand (19) FIX: herestring with a backtick word -> deny, destination named" \
    "cp /bin/true $HOOKS <<< ${BT}echo a${BT}" "$HOOKS"
assert_bypass_denied "redirect-operand (20) FIX: herestring with an escaped space -> deny, destination named" \
    "cp /bin/true $HOOKS <<< a${BS} b" "$HOOKS"
assert_bypass_denied "redirect-operand (21) FIX: attached heredoc delimiter <<EOF\\ x -> deny, destination named" \
    "cp /bin/true $HOOKS <<EOF${BS} x" "$HOOKS"
assert_bypass_denied "redirect-operand (22) FIX: bare << with a \$(...) delimiter -> deny, destination named" \
    "cp /bin/true $HOOKS << \$(cat /etc/hostname)" "$HOOKS"
assert_bypass_denied "redirect-operand (23) FIX: attached >\$(...) -> deny, destination named" \
    "cp /bin/true $HOOKS >\$(echo a)" "$HOOKS"
assert_bypass_denied "redirect-operand (24) FIX: attached <<<\$(...) -> deny, destination named" \
    "cp /bin/true $HOOKS <<<\$(cat /etc/hostname)" "$HOOKS"
assert_bypass_denied "redirect-operand (25) FIX: > with a process substitution -> deny, destination named" \
    "cp /bin/true $HOOKS > <(cat /etc/hostname)" "$HOOKS"
assert_bypass_denied "redirect-operand (26) FIX: 2> with a process substitution -> deny, destination named" \
    "cp /bin/true $HOOKS 2> <(cat /etc/hostname)" "$HOOKS"
# An arithmetic expansion is one word as much as a command substitution.
assert_bypass_denied "redirect-operand (27) FIX: 2> \$((1 + 1)) is one word -> deny, destination named" \
    "cp /bin/true $HOOKS 2> \$((1 + 1))" "$HOOKS"
assert_bypass_denied "redirect-operand (28) FIX: mv, > with an escaped space -> deny, destination named" \
    "mv /bin/true $HOOKS > /tmp/lo${BS} g.txt" "$HOOKS"
assert_bypass_denied "redirect-operand (29) FIX: mv, herestring \$(...) -> deny, destination named" \
    "mv /bin/true $HOOKS <<< \$(cat /etc/hostname)" "$HOOKS"
# The same statement under the prefixes an agent really types.
assert_bypass_denied "redirect-operand (30) FIX: behind sudo -> deny, destination named" \
    "sudo cp /bin/true $HOOKS > /tmp/lo${BS} g.txt" "$HOOKS"
assert_bypass_denied "redirect-operand (31) FIX: behind an env assignment -> deny, destination named" \
    "FOO=bar cp /bin/true $HOOKS > /tmp/lo${BS} g.txt" "$HOOKS"
assert_bypass_denied "redirect-operand (32) FIX: after cd && -> deny, destination named" \
    "cd $WT && cp /bin/true $HOOKS > /tmp/lo${BS} g.txt" "$HOOKS"
assert_bypass_denied "redirect-operand (33) FIX: operator on a continuation line -> deny, destination named" \
    "cp /bin/true $HOOKS ${BS}${NL}  > /tmp/lo${BS} g.txt" "$HOOKS"

echo ""
echo -e "${YELLOW}--- (3) the controls keep allowing: a wholly out-of-tree write is not denied ---${NC}"
# =========================================================================
# The FIX removes operands from the list; it must not leave a denial behind
# for a cp/mv whose real destination is outside the main checkout.

assert_allow "redirect-operand (34) CONTROL: cp /tmp -> /tmp, > with an escaped space -> allow" \
    "cp /tmp/a /tmp/b > /tmp/lo${BS} g.txt" "$WT"
assert_allow "redirect-operand (35) CONTROL: cp /tmp -> /tmp, >> with an escaped space -> allow" \
    "cp /tmp/a /tmp/b >> /tmp/lo${BS} g.txt" "$WT"
assert_allow "redirect-operand (36) CONTROL: cp /tmp -> /tmp, herestring \$(...) -> allow" \
    "cp /tmp/a /tmp/b <<< \$(cat /etc/hostname)" "$WT"
assert_allow "redirect-operand (37) CONTROL: cp /tmp -> /tmp, < \$(...) -> allow" \
    "cp /tmp/a /tmp/b < \$(cat /etc/hostname)" "$WT"
assert_allow "redirect-operand (38) CONTROL: cp /tmp -> /tmp, > with a backtick substitution -> allow" \
    "cp /tmp/a /tmp/b > ${BT}echo a${BT}" "$WT"
assert_allow "redirect-operand (39) CONTROL: mv /tmp -> /tmp, > with an escaped space -> allow" \
    "mv /tmp/a /tmp/b > /tmp/lo${BS} g.txt" "$WT"
assert_allow "redirect-operand (40) CONTROL: cp /tmp -> /tmp, bare 2> with an escaped space -> allow" \
    "cp /tmp/a /tmp/b 2> /tmp/lo${BS} g.txt" "$WT"
assert_allow "redirect-operand (41) CONTROL: cp /tmp -> /tmp, attached 2>/tmp/lo\\ g.txt -> allow" \
    "cp /tmp/a /tmp/b 2>/tmp/lo${BS} g.txt" "$WT"
assert_allow "redirect-operand (42) CONTROL: cp /tmp -> /tmp, < with an escaped space -> allow" \
    "cp /tmp/a /tmp/b < /tmp/lo${BS} g.txt" "$WT"
assert_allow "redirect-operand (43) CONTROL: cp /tmp -> /tmp, herestring with an escaped space -> allow" \
    "cp /tmp/a /tmp/b <<< a${BS} b" "$WT"
assert_allow "redirect-operand (44) CONTROL: cp /tmp -> /tmp, attached heredoc delimiter -> allow" \
    "cp /tmp/a /tmp/b <<EOF${BS} x" "$WT"
assert_allow "redirect-operand (45) CONTROL: cp /tmp -> /tmp, < <(...) -> allow" \
    "cp /tmp/a /tmp/b < <(cat /etc/hostname)" "$WT"
assert_allow "redirect-operand (46) CONTROL: tee /tmp, herestring \$(...) -> allow" \
    "tee /tmp/f <<< \$(cat /etc/hostname)" "$WT"
assert_allow "redirect-operand (47) CONTROL: mkdir in-worktree, herestring \$(...) -> allow" \
    "mkdir -p $WT/x <<< \$(cat /etc/hostname)" "$WT"
assert_allow "redirect-operand (48) CONTROL: sed -i in-worktree file, < with an escaped space -> allow" \
    "sed -i s/a/b/ $WT/f < /tmp/lo${BS} g.txt" "$WT"

echo ""
echo -e "${YELLOW}--- (4) exactly ONE word is consumed: the operand after it keeps the destination slot ---${NC}"
# =========================================================================
# If the exclusion reached past one word it would swallow a real operand and
# hand the destination slot to something earlier. Each row puts an operand
# AFTER a multi-token redirect word; that operand decides the verdict, in
# either direction, exactly as it did before the fix.

assert_bypass_denied "redirect-operand (49) PIN: operand after > /tmp/lo\\ g.txt is the destination -> deny, named" \
    "cp /tmp/a /tmp/b > /tmp/lo${BS} g.txt $MAIN/c" "$MAIN/c"
assert_bypass_denied "redirect-operand (50) PIN: operand after <<< \$(...) is the destination -> deny, named" \
    "cp /tmp/a /tmp/b <<< \$(echo x) $MAIN/c" "$MAIN/c"
assert_bypass_denied "redirect-operand (51) PIN: operand after < \$(...) is the destination -> deny, named" \
    "cp /tmp/a /tmp/b < \$(cat /etc/hostname) $MAIN/c" "$MAIN/c"
assert_bypass_denied "redirect-operand (52) PIN: operand after 2> /tmp/lo\\ g.txt is the destination -> deny, named" \
    "cp /tmp/a /tmp/b 2> /tmp/lo${BS} g.txt $MAIN/c" "$MAIN/c"
assert_bypass_denied "redirect-operand (53) PIN: operand after <<EOF\\ x is the destination -> deny, named" \
    "cp /tmp/a /tmp/b <<EOF${BS} x $MAIN/c" "$MAIN/c"
assert_allow "redirect-operand (54) PIN: the same operand inside the worktree -> allow" \
    "cp /tmp/a /tmp/b > /tmp/lo${BS} g.txt $WT/c" "$WT"
assert_allow "redirect-operand (55) PIN: herestring, then an in-worktree destination -> allow" \
    "cp /tmp/a /tmp/b <<< \$(echo x) $WT/c" "$WT"
assert_allow "redirect-operand (56) PIN: an in-worktree destination is judged, not the /tmp source before it -> allow" \
    "cp $MAIN/g /tmp/b > /tmp/lo${BS} g.txt $WT/c" "$WT"
# The every-operand branches: the operand after the herestring / stdin word
# is still a target of its own.
assert_bypass_denied "redirect-operand (57) PIN: mkdir, directory after <<< \$(...) is still emitted -> deny, named" \
    "mkdir -p $WT/x <<< \$(echo a) $MAIN/y" "$MAIN/y"
assert_bypass_denied "redirect-operand (58) PIN: tee, file after <<< \$(...) is still emitted -> deny, named" \
    "tee /tmp/f <<< \$(echo a) $MAIN/y" "$MAIN/y"
assert_bypass_denied "redirect-operand (59) PIN: sed -i, file after < \$(...) is still emitted -> deny, named" \
    "sed -i s/a/b/ $WT/f < \$(cat /etc/hostname) $MAIN/y" "$MAIN/y"
assert_bypass_denied "redirect-operand (60) PIN: mkdir, directory after 2> /tmp/lo\\ g.txt is still emitted -> deny, named" \
    "mkdir -p $WT/x 2> /tmp/lo${BS} g.txt $MAIN/y" "$MAIN/y"

echo ""
echo -e "${YELLOW}--- (5) a process substitution is an OPERAND, not a redirect ---${NC}"
# =========================================================================
# `<(cmd)` is the cp SOURCE. Absorbing its continuation tokens drops
# `cp <(cat f) <main>/g` to ONE counted operand, under the two-operand gate
# (`nf >= 2`) that tells a copy from a one-argument no-op, and the copy
# stops being judged. These rows denied before the fix and must keep
# denying; a first version of the fix that marked the whole word turned
# every one of them into an allow.

assert_bypass_denied "redirect-operand (61) PIN: cp <(cat f) <main>/g -> deny, destination named" \
    "cp <(cat /etc/hostname) $MAIN/g" "$MAIN/g"
assert_bypass_denied "redirect-operand (62) PIN: cp <(x) <main>/g -> deny, destination named" \
    "cp <(cat x) $MAIN/g" "$MAIN/g"
assert_bypass_denied "redirect-operand (63) PIN: mv <(cat f) <main>/g -> deny, destination named" \
    "mv <(cat /etc/hostname) $MAIN/g" "$MAIN/g"
assert_bypass_denied "redirect-operand (64) PIN: two process substitutions as sources -> deny, destination named" \
    "cp <(cat /etc/hostname) <(cat /etc/hostname) $MAIN/g" "$MAIN/g"
assert_bypass_denied "redirect-operand (65) PIN: cp -r <(cat f) <main>/g -> deny, destination named" \
    "cp -r <(cat /etc/hostname) $MAIN/g" "$MAIN/g"
# A real stdin redirect INTO a process substitution is the bare form and
# takes the whole word — it allowed before the fix.
assert_bypass_denied "redirect-operand (66) FIX: < <(...) is one operand word -> deny, destination named" \
    "cp /bin/true $HOOKS < <(cat /etc/hostname)" "$HOOKS"
assert_bypass_denied "redirect-operand (67) FIX: fd-prefixed 0< <(...) -> deny, destination named" \
    "cp /bin/true $HOOKS 0< <(cat /etc/hostname)" "$HOOKS"
assert_bypass_denied "redirect-operand (68) FIX: herestring <<< <(...) -> deny, destination named" \
    "cp /bin/true $HOOKS <<< <(cat /etc/hostname)" "$HOOKS"
assert_allow "redirect-operand (69) CONTROL: cp /tmp -> /tmp with < <(...) -> allow" \
    "cp /tmp/a /tmp/b < <(cat /etc/hostname)" "$WT"
# A trailing process substitution is NOT a write target: cp gets a third
# operand that is not a directory and fails. Verdict unchanged by the fix.
assert_allow "redirect-operand (70) PIN: a trailing <(...) is an operand, not a redirect -> allow (unchanged)" \
    "cp /tmp/a $MAIN/g <(cat /etc/hostname)" "$WT"

echo ""
echo -e "${YELLOW}--- (6) quote state: the walk joins only where the shell sees one word ---${NC}"
# =========================================================================
# The word walk re-derives the quote model of mask_ws(). These rows are
# where a second, sloppier model would get a different answer.

# Backslash parity. TWO backslashes are an escaped literal backslash followed
# by an ordinary separator, so `x` is the last operand: no write into the
# main checkout. ONE backslash escapes the space, `x` belongs to the redirect
# word, and <main>/g is the destination.
assert_allow "redirect-operand (71) PARITY: \\\\ before the space is a real separator -> the operand after it wins -> allow" \
    "cp /tmp/a $MAIN/g 2> /tmp/lo${BS}${BS} x" "$WT"
assert_bypass_denied "redirect-operand (72) PARITY / FIX: \\ before the space continues the word -> deny, destination named" \
    "cp /tmp/a $MAIN/g 2> /tmp/lo${BS} x" "$MAIN/g"
# A backslash has no escaping power inside single quotes: the span ends at
# the quote after it and the space is a real separator, so `g.txt` is the
# last operand (cp fails: not a directory) -> allow. Treating `\ ` inside
# the quotes as an escape would skip `g.txt` and deny <main>/g.
assert_allow "redirect-operand (73) QUOTES: no backslash parity inside '...' -> the word after the span wins -> allow" \
    "cp /tmp/a $MAIN/g 2> '/tmp/lo${BS}' g.txt" "$WT"
# Inside double quotes the backslash is literal and the space is quoted: one
# token, the redirect operand, as in row 3.
assert_bypass_denied "redirect-operand (74) QUOTES: \"...\" keeps the operand in one token -> deny, destination named" \
    "cp /tmp/a $MAIN/g 2> ${DQ}/tmp/lo${BS} g.txt${DQ}" "$MAIN/g"
assert_bypass_denied "redirect-operand (75) QUOTES: a quoted \$(...) is one token -> deny, destination named" \
    "cp /tmp/a $MAIN/g 2> ${DQ}\$(echo lo g)${DQ}" "$MAIN/g"
# A quote inside an unquoted backtick span is DATA (#8211): the span runs to
# the second backtick, the whitespace inside it is in-word, and the
# substitution yields one word.
assert_bypass_denied "redirect-operand (76) QUOTES / FIX: \" inside a \`...\` span does not end the word -> deny, destination named" \
    "cp /tmp/a $MAIN/g 2> ${BT}echo ${DQ}a${DQ}${BT}" "$MAIN/g"
# Quote characters that open nothing: an escaped quote is literal data and
# the whitespace after it is a separator again.
assert_allow "redirect-operand (77) QUOTES: an escaped quote opens no span; the operand after it wins -> allow" \
    "cp /tmp/a /tmp/b 2> a${BS}${DQ}b x" "$WT"

echo ""
echo -e "${YELLOW}--- (7) untouched by the fix: operands, other verbs, other targets ---${NC}"
# =========================================================================

assert_allow "redirect-operand (78) PIN: an escaped-space SOURCE with an in-worktree destination -> allow (#7945 g)" \
    "cp /tmp/a${BS} b.txt $WT/src/" "$WT"
assert_bypass_denied "redirect-operand (79) PIN: an escaped-space source, destination in the main checkout -> deny, named" \
    "cp /tmp/a${BS} b.txt $MAIN/g" "$MAIN/g"
assert_allow "redirect-operand (80) PIN: echo > /tmp with an escaped space -> allow" \
    "echo hi > /tmp/lo${BS} g.txt" "$WT"
assert_allow "redirect-operand (81) PIN: cat < \$(...) reads, writes nothing -> allow" \
    "cat < \$(echo /etc/hostname)" "$WT"
assert_allow "redirect-operand (82) PIN: sort < /tmp > in-worktree file -> allow" \
    "sort < /tmp/lo${BS} g.txt > $WT/out" "$WT"
assert_allow "redirect-operand (83) PIN: a second statement after ; keeps its own verdict -> allow" \
    "echo x; cp /tmp/a /tmp/b 2> /tmp/lo${BS} g.txt" "$WT"
assert_allow "redirect-operand (84) PIN: a main-checkout path that is only echoed is not a write -> allow" \
    "echo $MAIN/y 2> /tmp/lo${BS} g.txt" "$WT"

echo ""
echo -e "${YELLOW}--- (8) false positives removed in the every-operand branches ---${NC}"
# =========================================================================
# tee / sed -i / mkdir emit every operand, so a leftover fragment was a
# PHANTOM target there. When the fragment starts with `$` the confinement
# check fails closed on it and denied a write that touched nothing outside
# the worktree.

assert_allow "redirect-operand (85) FIX: mkdir in-worktree, herestring \$(echo \$MAIN/y) -> allow" \
    "mkdir -p $WT/x <<< \$(echo \$MAIN/y)" "$WT"
assert_allow "redirect-operand (86) FIX: tee /tmp, herestring \$(echo \$HOME) -> allow" \
    "tee /tmp/f <<< \$(echo \$HOME)" "$WT"
assert_allow "redirect-operand (87) FIX: sed -i in-worktree file, < \$(cat \$HOME/x) -> allow" \
    "sed -i s/a/b/ $WT/f < \$(cat \$HOME/x)" "$WT"
assert_allow "redirect-operand (88) FIX: cp in-worktree, herestring \$(echo \$MAIN/y) is not an operand -> allow" \
    "cp /tmp/a $WT/f <<< \$(echo \$MAIN/y)" "$WT"

echo ""
echo -e "${YELLOW}--- (9) whitespace shapes: the walk must line up with the split before it can join ---${NC}"
# =========================================================================
# The word walk re-derives the token boundaries of the split and joins
# nothing unless they line up. These are the shapes where a re-derivation
# that assumed "one separator, nothing at either end" would drift.

assert_bypass_denied "redirect-operand (89) FIX: doubled separators around the operator -> deny, destination named" \
    "cp /bin/true $HOOKS  >  /tmp/lo${BS} g.txt" "$HOOKS"
assert_bypass_denied "redirect-operand (90) FIX: a tab between operator and operand -> deny, destination named" \
    "cp /bin/true $HOOKS >${TB}/tmp/lo${BS} g.txt" "$HOOKS"
assert_bypass_denied "redirect-operand (91) FIX: a trailing separator after the operand (an empty last token) -> deny, destination named" \
    "cp /bin/true $HOOKS > /tmp/lo${BS} g.txt " "$HOOKS"
assert_bypass_denied "redirect-operand (92) FIX: an escaped TAB inside the operand word -> deny, destination named" \
    "cp /bin/true $HOOKS > /tmp/lo${BS}${TB}g.txt" "$HOOKS"

echo -e "${YELLOW}--- (10) nested quote/substitution spans must not swallow the destination (review of b454bc319) ---${NC}"
# =========================================================================
# A quoted `$(` / `<(` inside a backtick span, or an inner double quote inside
# "$( ... )" / "${ ... }", opened a phantom substitution that joined every
# later operand into the redirect word. Each row denied before #16838.

SQ="'"
BT='`'
n=93
for verb in "cp /bin/true" "tee" "mkdir" "sed -i s/old/new/"; do
    for body in \
        "<<< ${BT}echo ${SQ}\$(${SQ}${BT}" \
        "<<< ${BT}echo ${SQ}<(${SQ}${BT}" \
        "<<< ${BT}echo ${DQ}\$(${DQ}${BT}" \
        "<<< \$(echo ${BT}echo ${SQ}(${SQ}${BT})" \
        "<<< ${DQ}\$(echo ${DQ}<(${DQ})${DQ}" \
        "<<< ${DQ}\${x:-${DQ}<(${DQ}}${DQ}"; do
        assert_bypass_denied "redirect-operand ($n) FIX: $verb $body -> deny, destination named" \
            "$verb $body $HOOKS" "$HOOKS"
        n=$((n + 1))
    done
done
assert_bypass_denied "redirect-operand ($n) FIX: subshell form of a nested-quote herestring -> deny, destination named" \
    "(tee <<< ${DQ}\$(echo ${DQ}<(${DQ})${DQ} $HOOKS)" "$HOOKS"
n=$((n + 1))
assert_bypass_denied "redirect-operand ($n) FIX: a quoted ) inside backticks inside \$( ) -> deny, destination named" \
    "cp /bin/true $HOOKS <<< \$(echo ${BT}echo ${SQ})${SQ}${BT} foo)" "$HOOKS"

echo ""
echo -e "${YELLOW}--- (11) double-quoted backtick spans must track btick inside Q (review of 014fc0729) ---${NC}"
# =========================================================================
# Ignoring backticks while top == "Q" let an inner double quote inside
# "`echo "<("`" pop "Q", exposing `<(` / `>(` to push "P" and swallow the
# trailing destination (and a later `)` -- from a subshell or a second
# double-quoted backtick word -- popped "P" back to sp == 0).

n=$((n + 1))
for verb in "cp /bin/true" "tee" "mkdir -p" "sed -i s/old/new/"; do
    for op in "<(" ">("; do
        assert_bypass_denied "redirect-operand ($n) FIX: $verb double-quoted backtick ${op} paired form -> deny, destination named" \
            "$verb <<< ${DQ}${BT}echo ${DQ}${op}${DQ}${BT}${DQ} $HOOKS > /tmp/v3-${DQ}${BT}echo ${DQ})${DQ}${BT}${DQ}" "$HOOKS"
        n=$((n + 1))
        assert_bypass_denied "redirect-operand ($n) FIX: ($verb) double-quoted backtick ${op} subshell form -> deny, destination named" \
            "($verb <<< ${DQ}${BT}echo ${DQ}${op}${DQ}${BT}${DQ} $HOOKS)" "$HOOKS"
        n=$((n + 1))
    done
done
assert_bypass_denied "redirect-operand ($n) FIX: cp > and 2> double-quoted backtick paired form -> deny, destination named" \
    "cp /bin/true > /tmp/v3-${DQ}${BT}echo ${DQ}<(${DQ}${BT}${DQ} $HOOKS 2> /tmp/v3-${DQ}${BT}echo ${DQ})${DQ}${BT}${DQ}" "$HOOKS"
n=$((n + 1))
assert_bypass_denied "redirect-operand ($n) FIX: (cp >) double-quoted backtick subshell form -> deny, destination named" \
    "(cp /bin/true > ${DQ}${BT}echo ${DQ}<(${DQ}${BT}${DQ} $HOOKS)" "$HOOKS"
n=$((n + 1))
assert_bypass_denied "redirect-operand ($n) FIX: (cp 2>) double-quoted backtick subshell form -> deny, destination named" \
    "(cp /bin/true 2> ${DQ}${BT}echo ${DQ}<(${DQ}${BT}${DQ} $HOOKS)" "$HOOKS"
n=$((n + 1))
assert_bypass_denied "redirect-operand ($n) FIX: (cp <<< \$(echo double-quoted backtick)) subshell form -> deny, destination named" \
    "(cp /bin/true <<< \$(echo ${DQ}${BT}echo ${DQ}<(${DQ}${BT}${DQ}) $HOOKS)" "$HOOKS"
n=$((n + 1))
assert_bypass_denied "redirect-operand ($n) FIX: cp with trailing double-quoted backtick containing nested spaces -> deny, destination named" \
    "cp /bin/true $HOOKS <<< ${DQ}${BT}echo ${DQ}a b${DQ}${BT}${DQ}" "$HOOKS"

echo ""
echo -e "${YELLOW}--- (12) active quote/expansion frames join unmasked in-word whitespace (review of 7f63fae74) ---${NC}"
# =========================================================================
# mask_ws() has a flat quote model, so a space inside a nested double-quoted
# parameter default ("${greeting:-"hi $person"}") or an unquoted ${...}
# arrives unmasked in wseg. calc_word_ends() tracks the active quote and
# expansion frames, so it must join unmasked whitespace while any frame or
# quote is open, and still stop right before the next independent word.

n=$((n + 1))
NESTED_HS="${DQ}\${greeting:-${DQ}hi \$person${DQ}}${DQ}"
NESTED_HS_LIT="${DQ}\${greeting:-${DQ}hi there${DQ}}${DQ}"

# Worktree-local targets across all five here-string callers (cp, mv, tee,
# mkdir -p, sed -i, plus sed -i -- end-of-options and attached <<<form):
# the trailing `$person"}"` fragment must stay inside the here-string word
# and never leak as a phantom write target.
assert_allow "redirect-operand ($n) FIX: cp worktree-local with nested double-quoted parameter default here-string -> allow" \
    "cp src/a src/b <<< ${NESTED_HS}" "$WT"
n=$((n + 1))
assert_allow "redirect-operand ($n) FIX: mv worktree-local with nested double-quoted parameter default here-string -> allow" \
    "mv src/a src/b <<< ${NESTED_HS}" "$WT"
n=$((n + 1))
assert_allow "redirect-operand ($n) FIX: tee worktree-local with nested double-quoted parameter default here-string -> allow" \
    "tee src/out <<< ${NESTED_HS}" "$WT"
n=$((n + 1))
assert_allow "redirect-operand ($n) FIX: mkdir -p worktree-local with nested double-quoted parameter default here-string -> allow" \
    "mkdir -p src/dir <<< ${NESTED_HS}" "$WT"
n=$((n + 1))
assert_allow "redirect-operand ($n) FIX: sed -i worktree-local with nested double-quoted parameter default here-string -> allow" \
    "sed -i s/old/new/ src/f <<< ${NESTED_HS}" "$WT"
n=$((n + 1))
assert_allow "redirect-operand ($n) FIX: sed -i -- worktree-local with nested double-quoted parameter default here-string -> allow" \
    "sed -i s/old/new/ -- src/f <<< ${NESTED_HS}" "$WT"
n=$((n + 1))
assert_allow "redirect-operand ($n) FIX: cp worktree-local with attached nested double-quoted parameter default here-string -> allow" \
    "cp src/a src/b <<<${NESTED_HS}" "$WT"
n=$((n + 1))

# Boundary controls: the here-string ends right after its closing `"`, so an
# operand that follows it is still judged and denied.
for verb in "cp /bin/true" "mv /bin/true" "tee" "mkdir -p" "sed -i s/old/new/" "sed -i s/old/new/ --"; do
    assert_bypass_denied "redirect-operand ($n) CONTROL: $verb target after nested parameter-default here-string -> deny, destination named" \
        "$verb <<< ${NESTED_HS} $HOOKS" "$HOOKS"
    n=$((n + 1))
done

# Trailing nested parameter-default here-string with a plain-word second token
# ("hi there") or unquoted ${greeting:-hi there}: must not displace a real
# main-checkout destination on cp/mv, and still stops before a following target.
assert_bypass_denied "redirect-operand ($n) FIX: cp main target + nested parameter-default here-string with literal fragment -> deny, destination named" \
    "cp /bin/true $HOOKS <<< ${NESTED_HS_LIT}" "$HOOKS"
n=$((n + 1))
assert_bypass_denied "redirect-operand ($n) FIX: mv main target + nested parameter-default here-string with literal fragment -> deny, destination named" \
    "mv /bin/true $HOOKS <<< ${NESTED_HS_LIT}" "$HOOKS"
n=$((n + 1))
assert_bypass_denied "redirect-operand ($n) FIX: cp main target + unquoted \${greeting:-hi there} here-string -> deny, destination named" \
    "cp /bin/true $HOOKS <<< \${greeting:-hi there}" "$HOOKS"
n=$((n + 1))
assert_bypass_denied "redirect-operand ($n) CONTROL: cp target after unquoted \${greeting:-hi there} here-string -> deny, destination named" \
    "cp /bin/true <<< \${greeting:-hi there} $HOOKS" "$HOOKS"
n=$((n + 1))

# Other redirect operators (<, >, 2>) with the same nested parameter-default word.
assert_bypass_denied "redirect-operand ($n) FIX: cp main target + < /tmp/nested parameter-default -> deny, destination named" \
    "cp /bin/true $HOOKS < /tmp/${NESTED_HS_LIT}" "$HOOKS"
n=$((n + 1))
assert_bypass_denied "redirect-operand ($n) FIX: cp main target + 2> /tmp/nested parameter-default -> deny, destination named" \
    "cp /bin/true $HOOKS 2> /tmp/${NESTED_HS_LIT}" "$HOOKS"
n=$((n + 1))
assert_bypass_denied "redirect-operand ($n) FIX: cp main target + > /tmp/nested parameter-default -> deny, destination named" \
    "cp /bin/true $HOOKS > /tmp/${NESTED_HS_LIT}" "$HOOKS"
n=$((n + 1))
assert_bypass_denied "redirect-operand ($n) CONTROL: cp target after > /tmp/nested parameter-default -> deny, destination named" \
    "cp /bin/true > /tmp/${NESTED_HS} $HOOKS" "$HOOKS"
n=$((n + 1))

# Fail-closed control: an unclosed ${...} must not join across to swallow a
# trailing main-checkout destination.
assert_bypass_denied "redirect-operand ($n) CONTROL: unclosed \${ does not swallow trailing target -> deny, destination named" \
    "cp /bin/true <<< \${greeting:-hi there $HOOKS" "$HOOKS"

echo ""

# =========================================================================

print_summary
