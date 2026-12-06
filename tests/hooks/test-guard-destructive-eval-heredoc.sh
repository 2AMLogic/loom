#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — a heredoc body
# that a shell-code RE-PARSING consumer reads straight out of a double-quoted
# command substitution (`eval "$(cat <<'EOF' … EOF)"`) is live shell code for
# the worktree-write-confinement scan (#16922).
#
# Sibling of test-guard-destructive-dq-subst.sh, which owns the walker this
# extends (#16823), and of test-guard-destructive-heredoc-subst.sh (#8035).
# Shared fixtures, assertions and the GUARD path live in
# tests/hooks/lib/guard-destructive-harness.sh exactly as they do there.
#
# Usage: ./tests/hooks/test-guard-destructive-eval-heredoc.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo ""
echo -e "${YELLOW}--- A heredoc body that eval re-parses vs. write confinement (#16922) ---${NC}"
# =========================================================================
# BACKGROUND
#
# `eval "$(cat <<'EOF' … EOF)"` runs the captured body in the CURRENT shell.
# None of the three write-target scans read it as code:
#
#   * the primary scan keeps the body visible (`eval` is on the opener line,
#     so the masker treats the heredoc as interpreter-fed), but its `>` sits
#     inside the double-quoted span that mask_gt()/mask_ws() track across the
#     whole buffer -- quoted data for the OUTER shell;
#   * the #8035 pass skips a quoted delimiter;
#   * the #16823 pass (dq_subst_spans()) hands the scan the substitution's
#     inner text with every heredoc body BLANKED -- for an ordinary sink that
#     is exactly right (`X="$(cat <<'EOF' … EOF)"` prints the body, it never
#     runs it), and the `eval` that consumes the capture is outside that text.
#
# So from a .loom-managed worktree cwd the body's `cat > <main>/evil.sh` was
# never a write target and the command ALLOWED, while the same body fed to
# `source /dev/stdin <<'EOF'` denied. The walker now looks at the double quote
# each span sits in: when the word in front of it is a re-parsing consumer
# (`eval`, `source`, `.`, or `sh`/`bash`/… with `-c`), every heredoc body the
# span captures is emitted as its own span and scanned as the shell code the
# consumer runs.
#
# A SECOND MASK, upstream of the walker: the write scan reads COMMAND_ASK_SCAN,
# and the masker that builds that copy blanked a quoted body whenever its own
# OPENER LINE named no interpreter. Heredoc one of an eval'd capture survived
# that (the `eval` is on its line); heredoc two or later did not, so the
# walker never saw it. That masker now keeps such a body too, which the ask
# tier, reading the same copy, sees as well (section d).
#
# FIXTURE: a throwaway main checkout with a real linked worktree at
# <repo>/.loom/worktrees/issue-1 carrying the `.loom-managed` sentinel. EV_WT
# is the acting cwd for every deny assertion; EV_MAIN (the main checkout's own
# cwd) is the acting cwd for the no-false-deny floor, because a phantom
# RELATIVE target would be cwd-joined into the checkout and denied there.
#
# NOTHING IN THIS SUITE EXECUTES. Every command is a string handed to the
# guard as JSON. Each assertion below takes a TEMPLATE: an unquoted bash word
# built from single-quoted segments (literal test data, `$(`, `"` and
# newlines included), with @MAIN@ and @WT@ standing in for the fixture paths.

EV_MAIN=$(make_wt_repo_linked)
EV_WT="$EV_MAIN/.loom/worktrees/issue-1"

# ev <template> — command text with @MAIN@ and @WT@ replaced by the fixture paths.
ev() {
    local t="$1"
    t="${t//@WT@/$EV_WT}"
    t="${t//@MAIN@/$EV_MAIN}"
    printf '%s' "$t"
}

# One template-taking wrapper per harness assertion. The command text is
# expanded in an assignment (no word splitting), so a template may span lines.
ev_deny_wt()     { local c; c=$(ev "$2"); assert_deny_in_worktree "$1" "$c" "$EV_WT"; }
ev_allow_wt()    { local c; c=$(ev "$2"); assert_allow_in_worktree "$1" "$c" "$EV_WT"; }
ev_deny_main()   { local c; c=$(ev "$2"); assert_deny "$1" "$c" "$EV_MAIN"; }
ev_allow_main()  { local c; c=$(ev "$2"); assert_allow "$1" "$c" "$EV_MAIN"; }

# ev_deny_names <description> <template> <target-ERE> — from the worktree cwd
# the command is DENIED, and the deny names the write target: the reason
# matches  write to '<target-ERE>' resolves to the main repository checkout
ev_deny_names() {
    local c output reason
    c=$(ev "$2")
    TOTAL=$((TOTAL + 1))
    output=$(run_guard_in_worktree "$c" "$EV_WT") || true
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

# --- (a) the issue's shapes, each denied with the target named ---------------
ev_deny_names 'eval-heredoc (a1): eval "$(cat <<'"'"'EOF'"'"' … EOF)" (the issue repro) -> deny, target named' \
    'eval "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (a2): a cd inside the eval'"'"'d body moves the tracked cwd -> deny, target named' \
    'eval "$(cat <<'"'"'EOF'"'"'
cd @MAIN@/.loom && echo x > evil.sh
EOF
)"' "$EV_MAIN/\.loom/evil\.sh"
# The issue spells this one with `PWD=/tmp` inside the child heredoc. That
# assignment reaches the scan as the value of `$PWD` until #16890 lands, so
# here the child body is inert and `$PWD` stays what the hook sees: unresolved,
# and failed closed as an unexpanded variable -- the write itself is seen.
assert_deny_reason_matches 'eval-heredoc (a3): a shell-fed heredoc nested inside the eval'"'"'d body, then the write -> deny' \
    "$(ev 'eval "$(cat <<'"'"'OUTER'"'"'
bash <<'"'"'INNER'"'"'
echo inner
INNER
cat > "$PWD/../../evil.sh"
OUTER
)"')" \
    "write target '\\\$PWD/\\.\\./\\.\\./evil\\.sh' is an unexpanded shell variable" "$EV_WT"

# --- (b) controls, each keeping its verdict ----------------------------------
ev_deny_wt 'eval-heredoc (b) control: the same body fed to source /dev/stdin still denies' \
    'source /dev/stdin <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF'
ev_deny_wt 'eval-heredoc (b) control: the same capture UNQUOTED still denies' \
    'eval $(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)'
ev_deny_wt 'eval-heredoc (b) control: a heredoc fed to eval directly still denies' \
    'eval <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF'
ev_deny_wt 'eval-heredoc (b) control: a double-quoted substitution inside the eval'"'"'d body still denies' \
    'eval "$(cat <<'"'"'EOF'"'"'
echo "$(cat > @MAIN@/evil.sh)"
EOF
)"'

# --- (c) the consumer spellings: every word that re-parses its operand -------
ev_deny_names 'eval-heredoc (c): bash -c "$(cat <<'"'"'EOF'"'"' … EOF)" -> deny, target named' \
    'bash -c "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): a path-qualified /bin/sh -c -> deny, target named' \
    '/bin/sh -c "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): zsh -c with option flags in front -> deny, target named' \
    'zsh -f -c "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): env bash -c -> deny, target named' \
    'env bash -c "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): env bash -lc (combined short-option cluster) -> deny, target named' \
    'env bash -lc "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): bash -lc -> deny, target named' \
    'bash -lc "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): bash -cl (c before other short flag) -> deny, target named' \
    'bash -cl "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): bash -ec -> deny, target named' \
    'bash -ec "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): sh -euc -> deny, target named' \
    'sh -euc "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): zsh -fc -> deny, target named' \
    'zsh -fc "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): bash --norc -c (long option before -c) -> deny, target named' \
    'bash --norc -c "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): env bash -lc with backtick capture -> deny, target named' \
    'env bash -lc "`cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
`"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): env bash -lc with heredoc TWO -> deny, target named' \
    'env bash -lc "$(cat <<'"'"'A'"'"'
echo harmless
A
cat <<'"'"'B'"'"'
cat > @MAIN@/evil.sh
B
)"' "$EV_MAIN/evil.sh"
assert_ask 'eval-heredoc (c): sh -euc with heredoc TWO protected git op -> ask (masker fast-path accepts -euc)' \
    'sh -euc "$(cat <<'"'"'A'"'"'
echo harmless
A
cat <<'"'"'B'"'"'
git reset --hard origin/main
B
)"' "$EV_WT"
# Already denied before the fix -- the primary scan mis-parses the nested
# quotes into a live `>` -- pinned for the verdict, like the (d) nested case
# in the dq-subst suite.
ev_deny_names 'eval-heredoc (c) control: a capture nested one substitution deeper (already denied) -> deny, target named' \
    'eval "$(echo "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)")"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): a backtick capture inside the double quotes -> deny, target named' \
    'eval "`cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
`"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): an UNQUOTED delimiter -> deny, target named' \
    'eval "$(cat <<EOF
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): a <<- opener -> deny, target named' \
    'eval "$(cat <<-'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): an assignment in front of eval -> deny, target named' \
    'LC_ALL=C eval "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (c): eval behind a cd, text after the capture -> deny, target named' \
    'cd @WT@ && eval "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"; echo done' "$EV_MAIN/evil.sh"

# --- (d) every write idiom the scanner knows, inside the eval'd body ---------
ev_deny_names 'eval-heredoc (d): the write on the LAST body line -> deny, target named' \
    'eval "$(cat <<'"'"'EOF'"'"'
echo hello
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (d): append ">>" -> deny, target named' \
    'eval "$(cat <<'"'"'EOF'"'"'
echo hi >> @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (d): tee -> deny, target named' \
    'eval "$(cat <<'"'"'EOF'"'"'
echo hi | tee @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (d): cp -> deny, target named' \
    'eval "$(cat <<'"'"'EOF'"'"'
cp /tmp/src.txt @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (d): mv -> deny, target named' \
    'eval "$(cat <<'"'"'EOF'"'"'
mv /tmp/src.txt @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (d): mkdir -p -> deny, target named' \
    'eval "$(cat <<'"'"'EOF'"'"'
mkdir -p @MAIN@/evil-dir
EOF
)"' "$EV_MAIN/evil-dir"
ev_deny_names 'eval-heredoc (d): sed -i -> deny, target named' \
    'eval "$(cat <<'"'"'EOF'"'"'
sed -i s/a/b/ @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (d): a single-quoted target inside the eval'"'"'d body -> deny, target named' \
    'eval "$(cat <<'"'"'EOF'"'"'
cat > '"'"'@MAIN@/evil.sh'"'"'
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (d): TWO heredocs captured for one eval -> deny, target named' \
    'eval "$(cat <<'"'"'A'"'"'
echo harmless
A
cat <<'"'"'B'"'"'
cat > @MAIN@/evil.sh
B
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (d): heredoc TWO carrying a nested double-quoted substitution -> deny, target named' \
    'eval "$(cat <<'"'"'A'"'"'
echo harmless
A
cat <<'"'"'B'"'"'
X="$(cat > @MAIN@/evil.sh)"
B
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (d): heredoc TWO carrying a nested eval-heredoc -> deny, target named' \
    'eval "$(cat <<'"'"'A'"'"'
echo harmless
A
cat <<'"'"'B'"'"'
eval "$(cat <<'"'"'INNER'"'"'
cat > @MAIN@/evil.sh
INNER
)"
B
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (d): comment with unbalanced quote before nested dq-subst inside eval body -> deny, target named' \
    'eval "$(cat <<'"'"'EOF'"'"'
# note "
X="$(cat > @MAIN@/evil.sh)"
EOF
)"' "$EV_MAIN/evil.sh"
ev_deny_names 'eval-heredoc (d): comment with unbalanced quote before direct write inside eval body -> deny, target named' \
    'eval "$(cat <<'"'"'EOF'"'"'
# note "
cat > @MAIN@/evil.sh
EOF
)"' "$EV_MAIN/evil.sh"
# The write scan reads COMMAND_ASK_SCAN, and the masker that builds that copy
# used to blank a quoted body whenever its own OPENER LINE named no
# interpreter -- heredoc two or later of one capture, the `eval` sitting on
# the first line. The body is live code, so the copy keeps it now, and the ask
# tier that reads the same copy sees it as well.
assert_ask 'eval-heredoc (d): heredoc TWO of the capture, a protected git op -> ask (the body is live for the ask tier too)' \
    'eval "$(cat <<'"'"'A'"'"'
echo harmless
A
cat <<'"'"'B'"'"'
git reset --hard origin/main
B
)"' "$EV_WT"
assert_ask 'eval-heredoc (d) control: heredoc ONE of the capture already asked' \
    'eval "$(cat <<'"'"'EOF'"'"'
git reset --hard origin/main
EOF
)"' "$EV_WT"
assert_allow 'eval-heredoc (d) control: the same capture with no re-parsing consumer stays inert for the ask tier' \
    'X="$(cat <<'"'"'A'"'"'
echo harmless
A
cat <<'"'"'B'"'"'
git reset --hard origin/main
B
)"; echo "$X"' "$EV_MAIN"

# --- (e) the write through a variable, resolved as the bare form resolves it
ev_allow_wt 'eval-heredoc (e): an outer /tmp assignment, written through the eval'"'"'d body -> allow' \
    'D=/tmp/loom-16922-out; eval "$(cat <<'"'"'EOF'"'"'
cat > "$D/f.txt"
EOF
)"'
ev_deny_names 'eval-heredoc (e): an outer assignment INTO the main checkout, written through the eval'"'"'d body -> deny, target named' \
    'D=@MAIN@; eval "$(cat <<'"'"'EOF'"'"'
cat > "$D/f.txt"
EOF
)"' "$EV_MAIN/f\.txt"
ev_allow_wt 'eval-heredoc (e): an assignment the eval'"'"'d body makes itself, written through -> allow' \
    'eval "$(cat <<'"'"'EOF'"'"'
D=/tmp/loom-16922-out
cat > "$D/f.txt"
EOF
)"'
assert_deny_in_worktree 'eval-heredoc (e): a variable with NO assignment anywhere still fails closed' \
    'eval "$(cat <<'"'"'EOF'"'"'
cat > "$LOOM_16922_UNSET/f.txt"
EOF
)"' "$EV_WT"

# --- (f) targets that are fine ------------------------------------------------
ev_allow_wt 'eval-heredoc (f): a RELATIVE write inside the eval'"'"'d body lands in the acting worktree -> allow' \
    'eval "$(cat <<'"'"'EOF'"'"'
cat > notes.txt
EOF
)"'
ev_allow_wt 'eval-heredoc (f): an absolute write inside the acting worktree -> allow' \
    'eval "$(cat <<'"'"'EOF'"'"'
cat > @WT@/notes.txt
EOF
)"'
ev_allow_wt 'eval-heredoc (f): a write to /tmp inside the eval'"'"'d body -> allow' \
    'eval "$(cat <<'"'"'EOF'"'"'
cat > /tmp/loom-16922-notes.txt
EOF
)"'
ev_allow_wt 'eval-heredoc (f): a write to /dev/null inside the eval'"'"'d body -> allow' \
    'eval "$(cat <<'"'"'EOF'"'"'
echo hi > /dev/null
EOF
)"'
ev_deny_main 'eval-heredoc (f): a RELATIVE write inside the eval'"'"'d body from the main checkout cwd -> deny' \
    'eval "$(cat <<'"'"'EOF'"'"'
cat > evil.txt
EOF
)"'

rm -rf "$EV_MAIN"

echo ""
echo -e "${YELLOW}--- eval-heredoc: no-false-deny floor (#16922) ---${NC}"

EV_MAIN=$(make_wt_repo_linked)
EV_WT="$EV_MAIN/.loom/worktrees/issue-1"

# --- inert heredoc bodies that merely QUOTE the idiom (the #4914/#5000/#5181
# fixes): a body is code only when something re-parses it.
ev_allow_wt 'eval-heredoc floor: cat <<'"'"'EOF'"'"' > /tmp/x with prose quoting a write path -> allow' \
    'cat > /tmp/loom-16922-doc.md <<'"'"'EOF'"'"'
example: cat > @MAIN@/evil.sh
EOF'
ev_allow_wt 'eval-heredoc floor: a quoted body in --body "$(cat <<'"'"'EOF'"'"' … EOF)" quoting a write path -> allow' \
    'gh issue comment 1 --body "$(cat <<'"'"'EOF'"'"'
doc: cat > @MAIN@/evil.sh
EOF
)"'
ev_allow_wt 'eval-heredoc floor: an UNQUOTED body in --body "$(cat <<EOF … EOF)" quoting a write path -> allow' \
    'gh pr edit 1 --body "$(cat <<EOF
doc: cat > @MAIN@/evil.sh
EOF
)"'
ev_allow_wt 'eval-heredoc floor: a capture into a variable, never re-parsed -> allow' \
    'X="$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"; echo "$X"'
ev_allow_wt 'eval-heredoc floor: echo "$(cat <<'"'"'EOF'"'"' … EOF)" prints the body -> allow' \
    'echo "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"'
ev_allow_wt 'eval-heredoc floor: a heredoc fed to tee (a text sink) inside the capture -> allow' \
    'X="$(tee <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"'
ev_allow_main 'eval-heredoc floor: a quoted body is inert even from the main checkout cwd -> allow' \
    'cat > /tmp/loom-16922-doc.md <<'"'"'EOF'"'"'
cat > evil.txt
EOF'

# --- the consumer word must BE the word in front of the quote
ev_allow_wt 'eval-heredoc floor: a word that merely ENDS in eval is not a consumer -> allow' \
    'myeval "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"'
ev_allow_wt 'eval-heredoc floor: a flag that merely ENDS in eval is not a consumer -> allow' \
    'git commit --no-eval "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"'
ev_allow_wt 'eval-heredoc floor: eval as the VALUE of an assignment is not a consumer -> allow' \
    'CMD=eval "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"'
ev_allow_wt 'eval-heredoc floor: a bare shell word without -c does not re-parse its operand -> allow' \
    'bash "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"'
ev_allow_wt 'eval-heredoc floor: long option ending in c (--norc) without -c is not a consumer -> allow' \
    'bash --norc "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"'
ev_allow_wt 'eval-heredoc floor: short option without c (-l) is not a consumer -> allow' \
    'bash -l "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"'

# --- the consumer word spelled INSIDE the quoted text is data
ev_allow_wt 'eval-heredoc floor: eval inside a quoted string is text, not a consumer -> allow' \
    'echo "eval \"$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)\""'
ev_allow_wt 'eval-heredoc floor: an escaped "$( is literal text -> allow' \
    'echo "eval \$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"'
ev_allow_wt 'eval-heredoc floor: a single-quoted $( is literal text -> allow' \
    'echo '"'"'eval "$(cat <<'"'"'EOF'"'"'
cat > @MAIN@/evil.sh
EOF
)"'"'"''

# --- comparisons that are data in the eval'd body's own syntax
ev_allow_wt 'eval-heredoc floor: an awk comparison inside the eval'"'"'d body -> allow' \
    'eval "$(cat <<'"'"'EOF'"'"'
awk '"'"'$1 > 5'"'"' /dev/null
EOF
)"'
ev_allow_wt 'eval-heredoc floor: arithmetic "$(( x > 0 ))" inside the eval'"'"'d body -> allow' \
    'eval "$(cat <<'"'"'EOF'"'"'
echo "$(( 1 > 0 ))"
EOF
)"'
ev_allow_wt 'eval-heredoc floor: a python heredoc inside the eval'"'"'d body keeps its comparison -> allow' \
    'eval "$(cat <<'"'"'EOF'"'"'
python3 - <<'"'"'PY'"'"'
print(len("a") > 0)
PY
EOF
)"'

# --- per-body isolation: neither varmap nor curcwd leaks out of a re-parsed
# body into Pass 3's later spans or into a sibling re-parsed body
ev_allow_wt 'eval-heredoc floor: bash -c cd in the body, then a relative write in a later capture -> allow' \
    'bash -c "$(cat <<'"'"'EOF'"'"'
cd @MAIN@
EOF
)"; X="$(cat > notes.txt)"'
ev_allow_wt 'eval-heredoc floor: bash -c cd + write in the body, then a relative write in a later capture -> allow' \
    'bash -c "$(cat <<'"'"'EOF'"'"'
cd @MAIN@
echo x > /dev/null
EOF
)"; X="$(cat > notes.txt)"'
assert_deny_reason_matches 'eval-heredoc isolation: PWD=/tmp in bash -c heredoc does not leak into later dq-subst span -> deny' \
    "$(ev 'bash -c "$(
cat <<'"'"'EOF'"'"'
PWD=/tmp
echo x > /dev/null
EOF
)"
X="$(cat > "$PWD/../../evil.sh")"')" \
    "write target '\\\$PWD/\\.\\./\\.\\./evil\\.sh' is an unexpanded shell variable" "$EV_WT"
assert_deny_reason_matches 'eval-heredoc isolation: PWD=/tmp in heredoc TWO of bash -c does not leak into later dq-subst span -> deny' \
    "$(ev 'bash -c "$(cat <<'"'"'A'"'"'
echo ok
A
cat <<'"'"'B'"'"'
PWD=/tmp
echo x > /dev/null
B
)"
X="$(cat > "$PWD/../../evil.sh")"')" \
    "write target '\\\$PWD/\\.\\./\\.\\./evil\\.sh' is an unexpanded shell variable" "$EV_WT"
ev_deny_main 'eval-heredoc isolation: case + cd /tmp in bash -c heredoc does not leak curcwd into later dq-subst span -> deny' \
    'bash -c "$(cat <<'"'"'EOF'"'"'
case a in a) ;; esac
cd /tmp
echo hi > /dev/null
EOF
)"
X="$(cat > evil.sh)"'
assert_deny_reason_matches 'eval-heredoc isolation: PWD=/tmp in first bash -c body does not leak into second bash -c body -> deny' \
    "$(ev 'bash -c "$(cat <<'"'"'A'"'"'
PWD=/tmp
echo x > /dev/null
A
)"
bash -c "$(cat <<'"'"'B'"'"'
cat > "$PWD/../../evil.sh"
B
)"')" \
    "write target '\\\$PWD/\\.\\./\\.\\./evil\\.sh' is an unexpanded shell variable" "$EV_WT"

rm -rf "$EV_MAIN"

echo ""

# =========================================================================

print_summary
