#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — `<>`
# read-write redirection as a write target under worktree-write-confinement
# (#16821).
#
# Uses the shared tests/hooks/lib/guard-destructive-harness.sh fixtures and
# assert_* vocabulary of every sibling test-guard-destructive-*.sh suite.
#
# Background: bash opens the target of `<>` for reading AND writing and
# creates it when missing (`cat <> f` leaves an empty `f`; a descriptor opened
# that way is written through, as in `exec 3<> f; printf x >&3`). Yet in
# extract_write_targets() (guard-destructive-generic.sh) the operator fell
# between two scans:
#
#   * the STDIN-REDIRECTION EXCLUSION (#5369) filed it under `<` -- its
#     attached-operator test `^[0-9]*<[^<]` is satisfied by a token starting
#     with `<>` (`>` is `[^<]`) -- so the tee / sed -i / cp-mv / mkdir loops
#     skipped its token, and
#   * the `>`/`>>` operator scan anchored on `^[0-9]*>>?`, which a token
#     starting with `<` never matches.
#
# So neither scan produced a write target and both of the issue's repros were
# ALLOWED from a worktree cwd while the `exec 3> <main>/evil.sh` control
# denied. The same miss had a false-ALLOW operand side, the #5369 `< in` class
# through `<>`: a trailing bare `<> /tmp/in` marked only its operator, so
# `/tmp/in` displaced the real LAST-operand destination and
# `cp /tmp/src <main>/evil.sh <> /tmp/in` was allowed as well.
#
# Ported from the upstream fix for the same defect in Repo Skills' canonical
# guard (example-org/tool-repo#930, PR example-org/tool-repo#934), adapted to this copy: the
# `rw_redir()` / `rw_target()` classifier and the cases, minus the ln/install
# /touch creator scans this copy does not carry, plus an mv displacement case
# and the mkdir scan this copy does carry.
#
# This suite asserts:
#   (a) `<>` (bare / attached / fd-prefixed) targeting the main checkout is
#       denied from a `.loom-managed` worktree cwd, with the FILE named
#   (b) the controls keep their verdicts: plain `<` allows, an out-of-tree
#       `<>` allows, `exec 3> <main>` denies
#   (c) a bare `<> /tmp/in` no longer displaces the cp/mv last-operand
#       destination, and the `<>` target is a write on a tee / sed -i /
#       mkdir command line of its own
#   (d) `<>` on a cd segment (the pre-cd cwd arm) is a write too
#   (e) the no-false-deny floor: out-of-tree and in-worktree `<>` targets,
#       a process substitution operand, the glued forms bash rejects, and
#       quoted `<>` data all allow
#   (f) plain `<` stdin redirection keeps its #5369 behavior
#
# Usage: ./tests/hooks/test-guard-destructive-rw-redirect.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- \`<>\` read-write redirection write-confinement (#16821) ---${NC}"
# =========================================================================
#
# Fixture: a throwaway main checkout with a REAL linked worktree at
# <repo>/.loom/worktrees/issue-1 carrying the `.loom-managed` sentinel -- the
# issue's fixture. RW_WT is the acting cwd for every deny assertion (the
# canonical builder setup, and the only mode #4178 protects); RW_MAIN, the
# main checkout's own cwd with a sibling managed worktree, is the acting cwd
# for the false-deny floor (a phantom RELATIVE target would be cwd-joined
# into the checkout and denied there -- the #340 false-deny condition).

RW_MAIN=$(make_wt_repo_linked)
RW_WT="$RW_MAIN/.loom/worktrees/issue-1"

# --- (a) the issue's reproduction lines: `<>` into the main checkout -> deny
assert_deny "rw-redirect (a): 'cat <> <main-checkout>/evil.sh' (the issue's repro) -> deny" \
    "cat <> $RW_MAIN/evil.sh" "$RW_WT"
assert_deny "rw-redirect (a2): attached 'cat <><main-checkout>/evil.sh' -> deny" \
    "cat <>$RW_MAIN/evil.sh" "$RW_WT"
assert_deny "rw-redirect (a3): 'exec 3<> <main-checkout>/evil.sh; printf x >&3' (the issue's repro) -> deny" \
    "exec 3<> $RW_MAIN/evil.sh; printf x >&3" "$RW_WT"

# --- (b) controls, unchanged -----------------------------------------------
assert_deny "rw-redirect (b) control: 'exec 3> <main-checkout>/evil.sh' -> deny" \
    "exec 3> $RW_MAIN/evil.sh" "$RW_WT"
assert_allow "rw-redirect (b) control: 'cat < <main-checkout>/evil.sh' is a read -> allow" \
    "cat < $RW_MAIN/evil.sh" "$RW_WT"
assert_allow "rw-redirect (b) control: 'cat <> /tmp/rw.txt' (out-of-tree) -> allow" \
    "cat <> /tmp/loom-rw-16821-rw.txt" "$RW_WT"

# --- the deny names the FILE, as the `>` control's does -- never the operator
assert_deny_reason_matches "rw-redirect (a): the deny names the file opened '<>', not the operator" \
    "cat <> $RW_MAIN/evil.sh" \
    "write to '[^']*/evil\\.sh' resolves to the main repository checkout" "$RW_WT"
assert_deny_reason_matches "rw-redirect (a3): the 'exec 3<>' repro names the file too" \
    "exec 3<> $RW_MAIN/evil.sh; printf x >&3" \
    "write to '[^']*/evil\\.sh' resolves to the main repository checkout" "$RW_WT"
assert_deny_reason_matches "rw-redirect (a) control: the 'exec 3>' deny names the same file" \
    "exec 3> $RW_MAIN/evil.sh" \
    "write to '[^']*/evil\\.sh' resolves to the main repository checkout" "$RW_WT"

# --- every spelling, at the general operator scan --------------------------
assert_deny "rw-redirect: fd-prefixed bare 'cat 3<> <main-checkout>/evil.sh' -> deny" \
    "cat 3<> $RW_MAIN/evil.sh" "$RW_WT"
assert_deny "rw-redirect: fd-prefixed attached 'exec 3<><main-checkout>/evil.sh' -> deny" \
    "exec 3<>$RW_MAIN/evil.sh" "$RW_WT"
assert_deny "rw-redirect: fd 0 'cat 0<> <main-checkout>/evil.sh' opens read-write too -> deny" \
    "cat 0<> $RW_MAIN/evil.sh" "$RW_WT"
assert_deny "rw-redirect: quoted target 'cat <> \"<main-checkout>/evil.sh\"' -> deny" \
    "cat <> \"$RW_MAIN/evil.sh\"" "$RW_WT"
assert_deny "rw-redirect: attached to a quoted target 'cat <>\"<main-checkout>/evil.sh\"' -> deny" \
    "cat <>\"$RW_MAIN/evil.sh\"" "$RW_WT"
assert_deny "rw-redirect: a trailing fd dup after the target changes nothing -> deny" \
    "cat <> $RW_MAIN/evil.sh 2>&1" "$RW_WT"
assert_deny "rw-redirect: relative target after cd into the main checkout -> deny" \
    "cd $RW_MAIN && cat <> evil.sh" "$RW_WT"
assert_deny "rw-redirect: second segment after '&&' -> deny" \
    "true && cat <> $RW_MAIN/evil.sh" "$RW_WT"
assert_deny "rw-redirect: target inside an unquoted command substitution -> deny" \
    "echo \$(cat <> $RW_MAIN/evil.sh)" "$RW_WT"
assert_deny "rw-redirect: control, '>' inside the same unquoted command substitution -> deny" \
    "echo \$(cat > $RW_MAIN/evil.sh)" "$RW_WT"
assert_deny "rw-redirect: quoted \"\$VAR\" target resolving into the main checkout -> deny" \
    "V=\"$RW_MAIN\"; cat <> \"\$V/evil.sh\"" "$RW_WT"

# --- (d) a cd segment's own redirections open in the PRE-cd cwd (repo#600
# review; the cd/pushd arm shares emit_redirs()), a second site carrying the
# same operator test. `> f cd X` was already denied there; `<> f cd X` was not.
assert_deny "rw-redirect (d): leading '<> <main-checkout>/evil.sh cd /tmp' -> deny" \
    "<> $RW_MAIN/evil.sh cd /tmp" "$RW_WT"
assert_deny "rw-redirect (d2): attached '<><main-checkout>/evil.sh cd /tmp' -> deny" \
    "<>$RW_MAIN/evil.sh cd /tmp" "$RW_WT"
assert_deny "rw-redirect (d3): relative '<> evil.sh cd /tmp' from the main checkout -> deny" \
    "cd $RW_MAIN && <> evil.sh cd /tmp" "$RW_WT"
assert_deny "rw-redirect (d) control: leading '> <main-checkout>/evil.sh cd /tmp' -> deny" \
    "> $RW_MAIN/evil.sh cd /tmp" "$RW_WT"

# --- (c) the false-ALLOW operand side: a trailing bare `<> /tmp/in` displaced
# the REAL destination, so these were allowed from the worktree cwd.
assert_deny "rw-redirect (c): cp into main checkout with a trailing '<> /tmp/in' -> deny" \
    "cp /tmp/src.txt $RW_MAIN/evil.sh <> /tmp/loom-rw-16821-in" "$RW_WT"
assert_deny "rw-redirect (c2): mv into main checkout with a trailing '<> /tmp/in' -> deny" \
    "mv /tmp/src.txt $RW_MAIN/evil.sh <> /tmp/loom-rw-16821-in" "$RW_WT"
assert_deny "rw-redirect (c) control: cp into main checkout with no redirect -> deny" \
    "cp /tmp/src.txt $RW_MAIN/evil.sh" "$RW_WT"
assert_deny "rw-redirect (c3): an fd-prefixed bare '3<> /tmp/in' does not displace cp's destination either -> deny" \
    "cp /tmp/src.txt $RW_MAIN/evil.sh 3<> /tmp/loom-rw-16821-in" "$RW_WT"
# An ATTACHED `<>x` is one token, so it never displaced anything: the real
# destination was already denied. Safety floor -- same verdict before the fix.
assert_deny "rw-redirect safety: cp into main checkout followed by an attached '<>(x)' still denies" \
    "cp /tmp/src.txt $RW_MAIN/evil.sh <>(x)" "$RW_WT"
assert_deny "rw-redirect safety: cp into main checkout followed by an attached '<>/tmp/in' still denies" \
    "cp /tmp/src.txt $RW_MAIN/evil.sh <>/tmp/loom-rw-16821-in" "$RW_WT"

# --- the `<>` target is a write even on a write idiom's own command line.
# The first three were already denied before the fix (the operand was still
# scanned as an idiom operand); they pin that excluding it from the operand
# loop, as the fix does, did not drop it from write-target scanning.
assert_deny "rw-redirect safety: tee of an out-of-tree file whose command line opens a main-checkout file '<>' still denies" \
    "echo x | tee /tmp/loom-rw-16821-out <> $RW_MAIN/evil.sh" "$RW_WT"
assert_deny "rw-redirect safety: sed -i on an out-of-tree file whose command line opens a main-checkout file '<>' still denies" \
    "sed -i s/a/b/ /tmp/loom-rw-16821-sed.txt <> $RW_MAIN/evil.sh" "$RW_WT"
assert_deny "rw-redirect safety: mkdir of an out-of-tree dir whose command line opens a main-checkout file '<>' still denies" \
    "mkdir -p /tmp/loom-rw-16821-dir <> $RW_MAIN/evil.sh" "$RW_WT"
assert_deny "rw-redirect: tee into the main checkout with a trailing '<> /tmp/in' still denies" \
    "echo x | tee $RW_MAIN/evil.sh <> /tmp/loom-rw-16821-in" "$RW_WT"
assert_deny "rw-redirect: sed -i on a main-checkout file with a trailing '<> /tmp/in' still denies" \
    "sed -i s/a/b/ $RW_MAIN/evil.sh <> /tmp/loom-rw-16821-in" "$RW_WT"
assert_deny "rw-redirect: mkdir of a main-checkout dir with a trailing '<> /tmp/in' still denies" \
    "mkdir -p $RW_MAIN/evil-dir <> /tmp/loom-rw-16821-in" "$RW_WT"

echo ""
echo -e "${YELLOW}--- \`<>\` no-false-deny floor (#16821) ---${NC}"

# --- (e) an out-of-tree or in-worktree `<>` target allows ------------------
assert_allow "rw-redirect (e): attached out-of-tree '<>/tmp/rw.txt' -> allow" \
    "cat <>/tmp/loom-rw-16821-rw.txt" "$RW_WT"
assert_allow "rw-redirect (e2): fd-prefixed out-of-tree 'exec 3<> /tmp/rw.txt; printf x >&3' -> allow" \
    "exec 3<> /tmp/loom-rw-16821-rw.txt; printf x >&3" "$RW_WT"
assert_allow "rw-redirect (e3): relative target inside the acting worktree -> allow" \
    "cat <> ./loom-rw-16821-scratch.txt" "$RW_WT"
assert_allow "rw-redirect (e4): absolute target inside the acting worktree -> allow" \
    "cat <> $RW_WT/loom-rw-16821-scratch.txt" "$RW_WT"
assert_allow "rw-redirect (e5): out-of-tree '<> /tmp/rw.txt cd /tmp' -> allow" \
    "<> /tmp/loom-rw-16821-rw.txt cd /tmp" "$RW_WT"
assert_allow "rw-redirect (e6): out-of-tree '<>' from the main checkout's own cwd -> allow" \
    "cat <> /tmp/loom-rw-16821-rw.txt" "$RW_MAIN"
assert_allow "rw-redirect (e7): cd <worktree> && relative '<> scratch.txt' -> allow" \
    "cd $RW_WT && cat <> scratch.txt" "$RW_MAIN"
assert_allow "rw-redirect (e8): cp with out-of-tree operands and a trailing '<> /tmp/in' -> allow" \
    "cp /tmp/src.txt /tmp/loom-rw-16821-dst.txt <> /tmp/loom-rw-16821-in" "$RW_MAIN"
assert_allow "rw-redirect (e9): mv with out-of-tree operands and a trailing '<> /tmp/in' -> allow" \
    "mv /tmp/loom-rw-16821-dst.txt /tmp/loom-rw-16821-dst2.txt <> /tmp/loom-rw-16821-in" "$RW_MAIN"
assert_allow "rw-redirect (e10): sed -i with a trailing '<> /tmp/in' and an out-of-tree file -> allow" \
    "sed -i s/a/b/ /tmp/loom-rw-16821-sed.txt <> /tmp/loom-rw-16821-in" "$RW_MAIN"
assert_allow "rw-redirect (e11): tee of an out-of-tree file with a trailing '<> /tmp/in' -> allow" \
    "tee /tmp/loom-rw-16821-out <> /tmp/loom-rw-16821-in" "$RW_MAIN"
assert_allow "rw-redirect (e12): mkdir of an out-of-tree dir with a trailing '<> /tmp/in' -> allow" \
    "mkdir -p /tmp/loom-rw-16821-dir <> /tmp/loom-rw-16821-in" "$RW_MAIN"

# --- a process substitution is not a file (`<> <(cmd)` / `<> >(cmd)` open
# the substitution's /dev/fd path), and `<>` glued to `&`, `(`, `<` or `>`
# is a bash syntax error that names nothing. Neither may become a phantom
# target nor be read as an idiom operand that displaces a real one.
assert_allow "rw-redirect (e): '<> <(cmd)' targets a process substitution, not a file -> allow" \
    "cat <> <(echo hi)" "$RW_MAIN"
assert_allow "rw-redirect (e): '<> >(cmd)' targets a process substitution, not a file -> allow" \
    "cat <> >(echo hi)" "$RW_MAIN"
assert_allow "rw-redirect (e): '<>' glued to '(' is neither a target nor a cp operand -> allow" \
    "cp /tmp/src.txt /tmp/loom-rw-16821-dst.txt <>(x)" "$RW_MAIN"
assert_allow "rw-redirect (e): '<>' glued to '&' is neither a target nor a cp operand -> allow" \
    "cp /tmp/src.txt /tmp/loom-rw-16821-dst.txt <>&x" "$RW_MAIN"
assert_allow "rw-redirect (e): '<>' glued to '<' is neither a target nor a cp operand -> allow" \
    "cp /tmp/src.txt /tmp/loom-rw-16821-dst.txt <><x" "$RW_MAIN"

# --- quoted / escaped `<>` is data
assert_allow "rw-redirect (e): a quoted '<>' is data, not an operator -> allow" \
    "echo \"cat <> $RW_MAIN/evil.sh\"" "$RW_MAIN"
assert_allow "rw-redirect (e): '<>' inside a commit message is data -> allow" \
    "git commit -m \"a <> b\"" "$RW_MAIN"
assert_allow "rw-redirect (e): perl's diamond operator '<>' in a single-quoted script is data -> allow" \
    "perl -e 'while (<>) { print }'" "$RW_MAIN"
assert_allow "rw-redirect (e): an awk comparison '<>' in a single-quoted program is data -> allow" \
    "awk 'NR <> 3' $RW_MAIN/evil.sh" "$RW_MAIN"

# --- (f) floor: a plain stdin redirect keeps its #5369 behavior -- the file
# read FROM is never a write target, and never displaces a real one.
assert_allow "rw-redirect #5369 floor: attached 'cat <<main-checkout>/evil.sh' reads -> allow" \
    "cat <$RW_MAIN/evil.sh" "$RW_WT"
assert_allow "rw-redirect #5369 floor: fd-prefixed 'cat 0< <main-checkout>/evil.sh' reads -> allow" \
    "cat 0< $RW_MAIN/evil.sh" "$RW_WT"
assert_allow "rw-redirect #5369 floor: 'tee /tmp/f.md < /tmp/in' from the main checkout -> allow" \
    "tee /tmp/loom-rw-16821-f.md < /tmp/loom-rw-16821-in" "$RW_MAIN"
assert_allow "rw-redirect #5369 floor: reading the main checkout to write out-of-tree -> allow" \
    "sort < $RW_MAIN/evil.sh > /tmp/loom-rw-16821-out.txt" "$RW_WT"
assert_allow "rw-redirect #5369 floor: a herestring '<<<' is still not a write target -> allow" \
    "cat <<< hi > /tmp/loom-rw-16821-out.txt" "$RW_MAIN"
assert_deny "rw-redirect #5369 floor: a trailing '< /tmp/in' does not displace cp's main-checkout destination -> deny" \
    "cp /tmp/src.txt $RW_MAIN/evil.sh < /tmp/loom-rw-16821-in" "$RW_WT"

echo ""

# =========================================================================

print_summary
