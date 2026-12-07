#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — SEVERAL heredoc
# operators on one command line under worktree-write-confinement (#17088).
#
# Sibling of test-guard-destructive-heredoc-subst.sh, which owns the
# single-opener `$( … )`-in-an-unquoted-body surface (#8035), and of
# test-guard-destructive-write-confinement.sh, which owns the rest of #4178.
# Shared fixtures, assertions and the GUARD path live in
# tests/hooks/lib/guard-destructive-harness.sh exactly as they do there.
#
# Usage: ./tests/hooks/test-guard-destructive-heredoc-openers.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- Several heredoc openers on one line vs. write confinement (#17088) ---${NC}"
# =========================================================================
# #17088 — bash reads the bodies of every `<<` on a line, in operator order
# =========================================================================
#
# `cat <<'A' <<U` opens TWO heredocs with one command. bash collects every
# `<<` operator of the line, then reads the bodies one after another: the
# body of `A` starts on the next line, and the body of `U` starts right
# after the `A` delimiter line. Both block detectors of the guard
# (mask_heredoc_bodies_selective() and heredoc_unquoted_subst_spans())
# placed only the FIRST recognized opener of a line and resumed after its
# delimiter line. The second heredoc therefore owned no body at all:
#
#   * the #8035 span pass never collected it, so a `$( cp … )` there -- live
#     code, since `U` is unquoted -- reached no scan (the primary write scan
#     keys every command-word idiom on toks[1] and never sees a word inside
#     `$( … )`);
#   * the masker treated the lines after the first body as ordinary command
#     lines. When `U` was unterminated and a QUOTED heredoc was "opened"
#     further down, the masker placed that one and blanked the live
#     `$( … )` line as its inert body -- to bash that `cat <<'V'` line is
#     body text of `U`, which runs to the end of the input.
#
# Measured in a throwaway fixture: each of the three issue reproductions
# wrote into the main checkout from a `.loom-managed` worktree cwd while the
# guard allowed.
#
# THE RULE NOW, in three parts:
#   * The span scan places candidates in operator order, each body starting
#     after the previous delimiter line (#17088). The masker stops at the
#     first closed candidate so later false openers cannot erase commands.
#   * An unterminated UNQUOTED opener is a block delimited by END OF INPUT:
#     its body runs to the last line of the command, it masks nothing
#     (#5087), and no later opener on its line owns a body (#17062).
#   * The span pass reads COMMAND_SPAN_SOURCE, the ask-scan copy taken
#     BEFORE heredoc-body masking, so an end-of-input body reaches it
#     unblanked (#17071). The masker is unchanged about the lines after an
#     end-of-input body: it still places a quoted heredoc opened there and
#     still blanks that body, because after a FALSE opener that is what
#     keeps an inert `cd` line away from the cwd tracker.
#
# Test commands are data handed to the guard as JSON. The boundary check at
# the end feeds inert text to the masker directly.
WT17088_REPO=$(make_wt_repo_linked)
WT17088_DIR="$WT17088_REPO/.loom/worktrees/issue-1"
WT17088_MAIN="$WT17088_REPO"
WT17088_SRC="/tmp/loom-17088-src-$$"

# wt17088_deny_names <description> <command> <target> -- from the worktree
# cwd the command is DENIED and the deny names the write target:
# `write to '<target>' resolves to the main repository checkout` (the shape
# wt17071_deny_names pins in test-guard-destructive-heredoc-subst.sh).
wt17088_deny_names() {
    local output reason
    TOTAL=$((TOTAL + 1))
    output=$(run_guard_in_worktree "$2" "$WT17088_DIR") || true
    reason=$(printf '%s' "$output" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null)
    if printf '%s' "$output" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 && \
       printf '%s' "$reason" | grep -qF -- "write to '$3' resolves to the main repository checkout"; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $1"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $1"
        echo -e "       Command: $2"
        echo -e "       Expected: deny naming '$3'"
        echo -e "       Got: $output"
    fi
}

# --- AC1: the three issue reproductions deny, and name the target ---------
wt17088_deny_names "write-confinement (#17088): cat <<'A' <<U -- the \$( cp ) in the SECOND body denies, target named (issue repro 1)" \
    "cat <<'A' <<U
x
A
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
U" "$WT17088_MAIN/b"
wt17088_deny_names "write-confinement (#17088): cat <<'A' <<U with U unterminated and a quoted <<'V' on a later line -- the \$( cp ) blanked as V's body denies, target named (issue repro 2)" \
    "cat <<'A' <<U
x
A
cat <<'V'
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
V" "$WT17088_MAIN/b"
wt17088_deny_names "write-confinement (#17088): cat <<'A' <<'B' <<U with U unterminated -- the \$( cp ) three bodies down denies, target named (issue repro 3)" \
    "cat <<'A' <<'B' <<U
x
A
y
B
cat <<'V'
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
V" "$WT17088_MAIN/b"

# --- AC2: the quoted control keeps its verdict ------------------------------
# Real bash writes nothing: both delimiters are quoted, so both bodies are
# literal. ALLOWED before the fix as well; the second body is now blanked as
# the inert body it is instead of being scanned as ordinary command lines.
assert_allow_in_worktree "write-confinement (#17088, AC2 control): cat <<'A' <<'B' -- both bodies quoted, the same \$( cp ) text still allows" \
    "cat <<'A' <<'B'
x
A
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
B" "$WT17088_DIR"
assert_allow_in_worktree "write-confinement (#17088, AC2 control): a double-quoted second delimiter (<<\"B\") allows too" \
    "cat <<'A' <<\"B\"
x
A
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
B" "$WT17088_DIR"

# --- A CLOSED second body is collected by the span pass --------------------
# Each wrote into the main checkout before the fix.
assert_deny_in_worktree "write-confinement (#17088): three openers, the third unquoted and closed -- \$( cp ) denies" \
    "cat <<'A' <<'B' <<U
x
A
y
B
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
U" "$WT17088_DIR"
assert_deny_in_worktree "write-confinement (#17088): the MIDDLE opener unquoted and closed -- \$( cp ) denies" \
    "cat <<'A' <<U <<'B'
x
A
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
U
y
B" "$WT17088_DIR"
assert_deny_in_worktree "write-confinement (#17088): both openers unquoted and closed -- \$( cp ) in the second body denies" \
    "cat <<U <<V
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
U
\$( cp $WT17088_SRC \"$WT17088_MAIN/d\" )
V" "$WT17088_DIR"
assert_deny_in_worktree "write-confinement (#17088): mkdir -p in the second body denies" \
    "cat <<'A' <<U
x
A
\$( mkdir -p \"$WT17088_MAIN/d\" )
U" "$WT17088_DIR"
# Denied before the fix as well, pinned as a control: a bare `>` is caught
# by the boundary-agnostic `>` scan on the already-visible live line, with
# no command word needed. The command-word idioms are what escaped.
assert_deny_in_worktree "write-confinement (#17088 control): a bare '>' in the second body's \$( ) span denies (already covered pre-fix)" \
    "cat <<'A' <<U
x
A
\$( echo hi > \"$WT17088_MAIN/b\" )
U" "$WT17088_DIR"
assert_deny_in_worktree "write-confinement (#17088): the backtick spelling of the span in the second body denies" \
    "cat <<'A' <<U
x
A
\` cp $WT17088_SRC \"$WT17088_MAIN/b\" \`
U" "$WT17088_DIR"
assert_deny_in_worktree "write-confinement (#17088): a tab-stripping <<-U as the second opener denies" \
    "cat <<'A' <<-U
x
A
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
$(printf '\t')U" "$WT17088_DIR"
# The interpreter test reads the whole OPENER line, so a shell-fed line
# keeps both bodies visible; the `$( … )` still needs the span pass.
assert_deny_in_worktree "write-confinement (#17088): bash <<'A' <<U -- the \$( cp ) in the unquoted second body denies" \
    "bash <<'A' <<U
echo one
A
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
U" "$WT17088_DIR"
# A span that spans lines, and one nested a level down, in the second body.
assert_deny_in_worktree "write-confinement (#17088): a MULTI-LINE \$( ) span in the second body denies" \
    "cat <<'A' <<U
x
A
\$( echo one
cp $WT17088_SRC \"$WT17088_MAIN/b\" )
U" "$WT17088_DIR"
assert_deny_in_worktree "write-confinement (#17088): a NESTED \$( \$( … ) ) span in the second body denies" \
    "cat <<'A' <<U
x
A
\$( echo \$( cp $WT17088_SRC \"$WT17088_MAIN/b\" ) )
U" "$WT17088_DIR"
# PLACEMENT: the second body starts after the FIRST body's delimiter line,
# never after the opener line. A `U` line inside the body of `A` does not
# terminate `U`; real bash then reads `U` to the end of the input, and the
# `$( cp )` after the `A` line is live.
wt17088_deny_names "write-confinement (#17088): a 'U' line INSIDE the first body does not close U -- the \$( cp ) after the A delimiter line is U's end-of-input body and denies, target named" \
    "cat <<'A' <<U
U
A
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )" "$WT17088_MAIN/b"

# --- The second body passes through the same per-sink rules as the first ---
# A span writing INSIDE the acting worktree is a legitimate write.
assert_allow_in_worktree "write-confinement (#17088): a \$( cp ) span in the SECOND body writing inside the acting worktree allows" \
    "cat <<'A' <<U
x
A
\$( cp $WT17088_SRC \"$WT17088_DIR/src/ok.txt\" )
U" "$WT17088_DIR"
# The one expansion suppressor the shell honours in an unquoted body.
assert_allow_in_worktree "write-confinement (#17088): a backslash-escaped \\\$( ) in the second body is literal text and allows" \
    "cat <<'A' <<U
x
A
\\\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
U" "$WT17088_DIR"
# #7247 for a second body: prose lines of an unquoted body are masked, only
# lines a live substitution spans stay visible. Before the fix these lines
# were scanned as ordinary command lines; they are an unquoted body's prose
# either way, so the verdict does not move and this pins that it does not.
assert_allow_in_worktree "write-confinement (#17088 x #7247): prose with a literal '>' in the SECOND body of an unquoted heredoc allows" \
    "cat <<'A' <<U
x
A
rotting >=3d, clean
U" "$WT17088_DIR"
assert_allow_in_worktree "write-confinement (#17088 x #7247): the same prose plus a harmless \$( date ) line allows" \
    "cat <<'A' <<U
x
A
rotting >=3d, clean
generated \$( date -u +%Y-%m-%d )
U" "$WT17088_DIR"
# The first-closed masking limit leaves ordinary-looking commands in a second
# quoted body visible. Only the additive span scan uses the later opener.
assert_deny_in_worktree "write-confinement (#17088): a plain cp line in a second quoted body remains visible to the write scan" \
    "cat <<'A' <<'B'
x
A
cp $WT17088_SRC \"$WT17088_MAIN/b\"
B" "$WT17088_DIR"
assert_allow_in_worktree "write-confinement (#17088): a span writing outside the worktree in the second quoted body is literal and allows" \
    "cat > out.txt <<'A' <<'B'
x
A
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
B" "$WT17088_DIR"
assert_allow_in_worktree "write-confinement (#17088): an unquoted second body with nothing that looks like a write allows" \
    "cat <<'A' <<U
x
A
just prose, nothing that writes
U" "$WT17088_DIR"
# An unterminated QUOTED later opener is inert: real bash gives it the rest
# of the input as a literal body and writes nothing.
assert_allow_in_worktree "write-confinement (#17088 control): cat <<'A' <<'U' with U unterminated -- the end-of-input body is literal and the same \$( cp ) allows" \
    "cat <<'A' <<'U'
x
A
cat <<'V'
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
V" "$WT17088_DIR"
# The first delimiter line INSIDE the second body's would-be region: real
# bash reads `B` as the body of `A`, closes `A` on the next line, and reads
# the rest as the (literal) body of `B`. Nothing is written.
assert_allow_in_worktree "write-confinement (#17088): a 'B' line inside the first body -- the \$( cp ) after it is B's quoted end-of-input body and allows" \
    "cat <<'A' <<'B'
B
A
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
B" "$WT17088_DIR"
assert_allow_in_worktree "write-confinement (#17088): an unquoted FIRST opener closed by its own delimiter line, then an unterminated quoted second -- the literal rest allows" \
    "cat <<U <<'A'
A
U
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )" "$WT17088_DIR"
assert_allow_in_worktree "write-confinement (#17088): the same with the quoted second opener closed -- allows" \
    "cat <<U <<'A'
A
U
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
A" "$WT17088_DIR"

# --- A LATER unterminated unquoted opener: its end-of-input body is live ---
# Real bash warns "here-document delimited by end-of-file" and expands every
# later line. The quoted heredoc "opened" inside that body is body text, so
# the masker's blanking of it must not hide the span from the span pass.
assert_deny_in_worktree "write-confinement (#17088): the backtick spelling in the end-of-input body of a later opener denies" \
    "cat <<'A' <<U
x
A
cat <<'V'
\` cp $WT17088_SRC \"$WT17088_MAIN/b\" \`
V" "$WT17088_DIR"
assert_deny_in_worktree "write-confinement (#17088): a double-quoted later delimiter (<<\"V\") is body text the same way -- denies" \
    "cat <<'A' <<U
x
A
cat <<\"V\"
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
V" "$WT17088_DIR"
assert_deny_in_worktree "write-confinement (#17088): a tab-stripping <<-U as the later unterminated opener -- denies" \
    "cat <<'A' <<-U
x
A
cat <<'V'
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
$(printf '\t')V" "$WT17088_DIR"
assert_deny_in_worktree "write-confinement (#17088): a later opener fed to a shell interpreter (bash <<'V') is body text too -- denies" \
    "cat <<'A' <<U
x
A
bash <<'V'
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
V" "$WT17088_DIR"
assert_deny_in_worktree "write-confinement (#17088): a later opener fed to a structured interpreter (python3 <<'V') likewise -- denies" \
    "cat <<'A' <<U
x
A
python3 <<'V'
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
V" "$WT17088_DIR"
assert_deny_in_worktree "write-confinement (#17088): a span AFTER the later opener's delimiter line is still the outer body -- denies" \
    "cat <<'A' <<U
x
A
cat <<'V'
V
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )" "$WT17088_DIR"
# The rm scan reads the same span text (#8217).
assert_deny_in_worktree "rm-scope (#17088 via #8217): rm inside the end-of-input body of a later opener denies, although no rm is visible in the masked scan buffer" \
    "cat <<'A' <<U
x
A
cat <<'V'
\$( rm -rf /opt/vendor )
V" "$WT17088_DIR"

# --- FALSE openers: the masker keeps the cwd tracker safe ------------------
# `<<U` is quoted text / an arithmetic shift here, so no `U` heredoc exists
# and the quoted heredoc on the next line is real. Its inert `cd /tmp` line
# must stay blanked: had the masker stopped placing openers after the false
# one, that line would have moved the tracked cwd and the relative cp would
# have been judged from /tmp and allowed. Real bash runs the cp from the
# worktree and writes into the main checkout.
wt17088_deny_names "write-confinement (#17088 control): a quoted-text false opener (\"<<U\") after a real quoted heredoc, then a quoted heredoc whose body says cd /tmp, then a RELATIVE cp into the main checkout -- cp denies, target named" \
    "cat <<'A' \"<<U\"
x
A
cat > out.txt <<'EOF'
cd /tmp
EOF
cp $WT17088_SRC ../../../pwned.txt" "$WT17088_MAIN/pwned.txt"
wt17088_deny_names "write-confinement (#17088 control): the same with an arithmetic-shift false opener (\$(( x << U ))) -- cp denies, target named" \
    "cat <<'A' \$(( x << U ))
x
A
cat > out.txt <<'EOF'
cd /tmp
EOF
cp $WT17088_SRC ../../../pwned.txt" "$WT17088_MAIN/pwned.txt"

# --- STATED COST: fail-closed denies where bash writes nothing (pinned) ----
# Real bash writes nothing but out.txt: the quoted heredoc is inert. The
# span pass takes the end-of-input body after the false opener for a real
# one and reads the unmasked copy, so the `$( … )` in that quoted body is
# scanned as code. Possible false deny, never a missed one.
assert_deny_in_worktree "write-confinement (#17088, stated cost): a quoted-text false opener after a real quoted heredoc leaves a \$( cp ) in the next quoted heredoc's body visible to the span pass -- denies although bash writes nothing" \
    "cat <<'A' \"<<U\"
x
A
cat > out.txt <<'EOF'
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
EOF" "$WT17088_DIR"
assert_deny_in_worktree "write-confinement (#17088, stated cost): the same with an arithmetic-shift false opener" \
    "cat <<'A' \$(( x << U ))
x
A
cat > out.txt <<'EOF'
\$( cp $WT17088_SRC \"$WT17088_MAIN/b\" )
EOF" "$WT17088_DIR"
# A plain write-idiom line is not a live span: the span pass never scans it,
# and the masker blanks it as the quoted body it is.
assert_allow_in_worktree "write-confinement (#17088): a plain cp line in a quoted heredoc inside the end-of-input body of a later opener is not a span and allows" \
    "cat <<'A' <<U
x
A
cat <<'V'
cp $WT17088_SRC \"$WT17088_MAIN/b\"
V" "$WT17088_DIR"

# Exercise the masker with inert text. A second candidate inside a shell word
# or arithmetic expression must not remove text after the first heredoc.
check_masker_boundary() (
    # shellcheck disable=SC1090
    source <(sed -n "/^_MASKHEREDOC_AWK=/,/^'\$/p" "$GUARD")
    awk "$_MASKHEREDOC_AWK"'
    BEGIN {
        sq = sprintf("%c", 39)
        dq = sprintf("%c", 34)
        prefix = "cat <<" sq "A" sq " "
        suffix = "\nfirst body\nA\npreserved text\nB"
        candidates[1] = dq "<<" sq "B" sq dq
        candidates[2] = sq "<<" dq "B" dq sq
        candidates[3] = "$(( x << " sq "B" sq " ))"
        for (i = 1; i <= 3; i++) {
            text = mask_heredoc_bodies_selective(prefix candidates[i] suffix)
            if (index(text, "first body") || !index(text, "\npreserved text\n")) {
                print "unexpected masking for inert candidate " i
                failed = 1
            }
        }
        exit failed
    }'
)
TOTAL=$((TOTAL + 1))
if check_masker_boundary; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: quoted words and arithmetic leave text after the first heredoc visible"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: quoted words and arithmetic must leave text after the first heredoc visible"
fi

rm -rf "$WT17088_REPO"

echo ""

# =========================================================================

print_summary
