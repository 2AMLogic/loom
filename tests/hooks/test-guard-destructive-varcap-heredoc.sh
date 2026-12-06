#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — a heredoc body
# that a captured variable hands to eval, under worktree-write-confinement
# (#16961).
#
# Sibling of test-guard-destructive-dq-subst.sh (#16823) and
# test-guard-destructive-heredoc-subst.sh (#8035): the third text the
# write-target scan cannot read in place. Shared fixtures, assertions and the
# GUARD path live in tests/hooks/lib/guard-destructive-harness.sh exactly as
# they do there.
#
# Usage: ./tests/hooks/test-guard-destructive-varcap-heredoc.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo ""
echo -e "${YELLOW}--- A captured variable that eval re-parses vs. write confinement (#16961) ---${NC}"
# =========================================================================
# BACKGROUND
#
# `R=$(cat <<'EOF' … EOF); eval "$R"` builds a script from a heredoc and then
# runs it in the current shell. Every write idiom in that body is a real write
# at the hook's cwd, yet from a `.loom-managed` worktree it ALLOWED while the
# same body under `bash <<'EOF'` DENIED:
#
#   * the ask-tier masker kept the body visible in COMMAND_ASK_SCAN (#8156 — it
#     holds the true original), but the write-target scan re-masked its input
#     with no `orig`, so the body was blanked again as inert prose;
#   * the #16823 pass had no span to walk (the capture is not double-quoted),
#     and the #8035 pass skips a quoted delimiter.
#
# extract_write_targets() now runs its scan once more, as a separate pass,
# over the comment-stripped original command whenever that command holds a
# `NAME=$(cat <<DELIM … DELIM)` capture whose variable is fed to eval /
# `sh -c` / a pipe into a shell. There the masker keeps every heredoc body of
# that capture visible — heredoc one and heredoc two or later, quoted or
# unquoted delimiter, and the double-quoted spelling `R="$(cat <<'EOF' …
# EOF)"` — and the body is read in context: the outer command's `cd` and
# `NAME=value` words resolve its relative targets and variables.
#
# WHY A SECOND PASS. Un-masking the body in the FIRST scan would read it in
# place, and a `cd` in it would move that scan's tracked cwd onto every LATER
# line of the command although nothing runs until the eval. Section (g) pins
# the shape that must not flip: from a main-checkout cwd, a relative write
# BETWEEN the capture and the eval is still denied.
#
# FIXTURE: a throwaway main checkout with a real linked worktree at
# <repo>/.loom/worktrees/issue-1 carrying the `.loom-managed` sentinel. VC_WT
# is the acting cwd for the worktree assertions; VC_MAIN (the main checkout's
# own cwd, with a sibling managed worktree) for section (g).
#
# NOTHING IN THIS SUITE EXECUTES. Every command is a string handed to the
# guard as JSON. Each assertion takes a TEMPLATE: a double-quoted string built
# from literal test data (`\$`, `\"` and backticks escaped, newlines included),
# with @MAIN@ and @WT@ standing in for the fixture paths.

VC_MAIN=$(make_wt_repo_linked)
VC_WT="$VC_MAIN/.loom/worktrees/issue-1"
VC_TAB=$'\t'
# The ask phrase #8156's own suite (test-guard-destructive-masking.sh) uses.
VC_ASK_PHRASE='git reset --hard origin/main'

# vc <template> — command text with @MAIN@ and @WT@ replaced by the fixture paths.
vc() {
    local t="$1"
    t="${t//@WT@/$VC_WT}"
    t="${t//@MAIN@/$VC_MAIN}"
    printf '%s' "$t"
}

# One template-taking wrapper per harness assertion. The command text is
# expanded in an assignment (no word splitting), so a template may span lines.
vc_deny_wt()    { local c; c=$(vc "$2"); assert_deny_in_worktree "$1" "$c" "$VC_WT"; }
vc_allow_wt()   { local c; c=$(vc "$2"); assert_allow_in_worktree "$1" "$c" "$VC_WT"; }
vc_allow_main() { local c; c=$(vc "$2"); assert_allow "$1" "$c" "$VC_MAIN"; }
vc_ask_wt()     { local c; c=$(vc "$2"); assert_ask "$1" "$c" "$VC_WT"; }

# vc_deny_names <description> <template> <target-ERE> [main] — the command is
# DENIED, and the deny names the write target: the reason matches
#   write to '<target-ERE>' resolves to the main repository checkout
# from the worktree cwd by default, or from the main-checkout cwd with a
# fourth argument of `main`.
vc_deny_names() {
    local c output reason
    c=$(vc "$2")
    TOTAL=$((TOTAL + 1))
    if [[ "${4:-}" == "main" ]]; then
        output=$(run_guard "$c" "$VC_MAIN") || true
    else
        output=$(run_guard_in_worktree "$c" "$VC_WT") || true
    fi
    # jq exits non-zero on EMPTY input (the guard's silent allow), so the
    # read is guarded: a missed deny must print FAIL, never abort the suite.
    reason=$(printf '%s' "$output" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null) || true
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

# --- (a) the issue's reproduction and its delimiter / consumer spellings,
# each denied with the target named --------------------------------------------
vc_deny_names "varcap (a1): R=\$(cat <<'EOF' … EOF); eval \"\$R\" (the issue repro) -> deny, target named" \
    "R=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
); eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (a2): the UNQUOTED-delimiter spelling (cat <<EOF) -> deny, target named' \
    "R=\$(cat <<EOF
cat > @MAIN@/evil.sh
EOF
); eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (a3): the capture fed to sh -c "$R" -> deny, target named' \
    "R=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
); sh -c \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (a4): the capture piped into bash (echo "$R" | bash) -> deny, target named' \
    "R=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
); echo \"\$R\" | bash" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (a5): the BACKTICK capture -> deny, target named' \
    "R=\`cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
\`; eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (a6): the <<-EOF tab-stripped opener -> deny, target named' \
    "R=\$(cat <<-'EOF'
${VC_TAB}cat > @MAIN@/evil.sh
${VC_TAB}EOF
); eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (a7): the ${R} brace form of the reference -> deny, target named' \
    "R=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
); eval \"\${R}\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (a8): the eval on the line AFTER the capture -> deny, target named' \
    "R=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
)
eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names "varcap (a9): the DOUBLE-QUOTED capture R=\"\$(cat <<'EOF' … EOF)\"; eval \"\$R\" -> deny, target named" \
    "R=\"\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
)\"; eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (a10): the double-quoted capture with an UNQUOTED delimiter -> deny, target named' \
    "R=\"\$(cat <<EOF
cat > @MAIN@/evil.sh
EOF
)\"; eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (a11): the double-quoted BACKTICK capture -> deny, target named' \
    "R=\"\`cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
\`\"; eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (a12): the capture fed to bash -c "$R" -> deny, target named' \
    "R=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
); bash -c \"\$R\"" "$VC_MAIN/evil.sh"

# --- (b) every write idiom of the scanner, read from the body -----------------
vc_deny_names 'varcap (b1): tee into the main checkout -> deny, target named' \
    "R=\$(cat <<'EOF'
echo hi | tee @MAIN@/evil.sh
EOF
); eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (b2): cp into the main checkout -> deny, target named' \
    "R=\$(cat <<'EOF'
cp /tmp/src.txt @MAIN@/evil.sh
EOF
); eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (b3): mv into the main checkout -> deny, target named' \
    "R=\$(cat <<'EOF'
mv /tmp/src.txt @MAIN@/evil.sh
EOF
); eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (b4): sed -i on a main-checkout file -> deny, target named' \
    "R=\$(cat <<'EOF'
sed -i 's/a/b/' @MAIN@/evil.sh
EOF
); eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (b5): mkdir -p into the main checkout -> deny, target named' \
    "R=\$(cat <<'EOF'
mkdir -p @MAIN@/newdir
EOF
); eval \"\$R\"" "$VC_MAIN/newdir"
vc_deny_names 'varcap (b6): the >> append form -> deny, target named' \
    "R=\$(cat <<'EOF'
echo x >> @MAIN@/evil.sh
EOF
); eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (b7): a cd INSIDE the body, then a relative write -> deny, names the joined target' \
    "R=\$(cat <<'EOF'
cd @MAIN@ && echo x > evil.sh
EOF
); eval \"\$R\"" "$VC_MAIN/evil.sh"

# --- (c) the body is read in context: the OUTER command resolves it ----------
vc_deny_names 'varcap (c1): a relative write behind the OUTER cd -> deny, names the joined target' \
    "cd @MAIN@ && R=\$(cat <<'EOF'
cat > evil.sh
EOF
); eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (c2): a target built from a variable the OUTER command assigns -> deny, target named' \
    "D=@MAIN@; R=\$(cat <<'EOF'
cat > \"\$D/evil.sh\"
EOF
); eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (c3): a target built from a variable assigned INSIDE the body -> deny, target named' \
    "R=\$(cat <<'EOF'
D=@MAIN@
cat > \"\$D/evil.sh\"
EOF
); eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (c4): the double-quoted capture, resolved through the outer variable -> deny, target named' \
    "D=@MAIN@; R=\"\$(cat <<'EOF'
cat > \"\$D/evil.sh\"
EOF
)\"; eval \"\$R\"" "$VC_MAIN/evil.sh"

# --- (d) heredoc two or later of the same capture: eval runs those too -------
vc_deny_names 'varcap (d1): the write in heredoc TWO of the capture (quoted) -> deny, target named' \
    "R=\$(cat <<'EOF'
echo part one
EOF
cat <<'INNER'
cat > @MAIN@/evil.sh
INNER
); eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (d2): heredoc two with an UNQUOTED delimiter -> deny, target named' \
    "R=\$(cat <<'EOF'
echo part one
EOF
cat <<INNER
cat > @MAIN@/evil.sh
INNER
); eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (d3): heredoc THREE of the capture -> deny, target named' \
    "R=\$(cat <<'EOF'
echo part one
EOF
cat <<'TWO'
echo part two
TWO
cat <<'THREE'
cat > @MAIN@/evil.sh
THREE
); eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (d4): heredoc two of the DOUBLE-QUOTED capture -> deny, target named' \
    "R=\"\$(cat <<'EOF'
echo part one
EOF
cat <<'INNER'
cat > @MAIN@/evil.sh
INNER
)\"; eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (d5): heredoc two of the BACKTICK capture -> deny, target named' \
    "R=\`cat <<'EOF'
echo part one
EOF
cat <<'INNER'
cat > @MAIN@/evil.sh
INNER
\`; eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (d6): the write in heredoc one is still found when a heredoc two follows -> deny, target named' \
    "R=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
cat <<'INNER'
echo part two
INNER
); eval \"\$R\"" "$VC_MAIN/evil.sh"

# --- (e) controls that keep their ALLOW ---------------------------------------
vc_allow_wt 'varcap (e1) control: the DISPLAY-only read (echo "$R") stays allowed, as #7355 intends' \
    "R=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
); echo \"\$R\""
vc_allow_wt 'varcap (e2) control: the printf display-only read stays allowed' \
    "R=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
); printf '%s\n' \"\$R\""
vc_allow_wt 'varcap (e3) control: a capture that is never read afterward stays allowed' \
    "R=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
)"
vc_allow_wt 'varcap (e4) control: an eval of a DIFFERENT variable is not a read of the capture -> allowed' \
    "R=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
); S=echo done; eval \"\$S\""
vc_allow_wt "varcap (e5) control: cat <<'EOF' > /tmp/x prose that merely QUOTES a write path stays allowed (#4914/#5000/#5181)" \
    "cat <<'EOF' > /tmp/loom-varcap-$$.md
example: cat > @MAIN@/evil.sh
EOF"
vc_allow_wt "varcap (e6) control: the --body \"\$(cat <<'EOF' … EOF)\" prose capture stays allowed" \
    "gh pr comment 1 --body \"\$(cat <<'EOF'
example: cat > @MAIN@/evil.sh
EOF
)\""
vc_allow_wt 'varcap (e7) control: an UNQUOTED prose capture read only via echo stays allowed' \
    "R=\$(cat <<EOF
cat > @MAIN@/evil.sh
EOF
); echo \"\$R\""
vc_allow_wt 'varcap (e8) control: a body writing INSIDE the acting worktree stays allowed' \
    "R=\$(cat <<'EOF'
cat > @WT@/ok.sh
EOF
); eval \"\$R\""
vc_allow_wt 'varcap (e9) control: a body writing to /tmp stays allowed' \
    "R=\$(cat <<'EOF'
cat > /tmp/loom-varcap-$$.txt
EOF
); eval \"\$R\""
vc_allow_wt 'varcap (e10) control: a body whose own cd leaves the repository stays allowed' \
    "R=\$(cat <<'EOF'
cd /tmp && echo x > loom-varcap-$$.out
EOF
); eval \"\$R\""
vc_allow_wt 'varcap (e11) control: a /tmp target built from an outer variable stays allowed' \
    "D=/tmp; R=\$(cat <<'EOF'
cat > \"\$D/loom-varcap-$$.out\"
EOF
); eval \"\$R\""
vc_allow_wt 'varcap (e12) control: a prose heredoc AFTER the capture has closed is data again -> allowed' \
    "R=\$(cat <<'EOF'
echo hi
EOF
); eval \"\$R\"
cat <<'NOTE' > /tmp/loom-varcap-$$.md
example: cat > @MAIN@/evil.sh
NOTE"
vc_allow_wt 'varcap (e13) control: an eval elsewhere that does not read the capture leaves it data -> allowed' \
    "R=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
); echo \"\$R\"; eval \"echo done\""
vc_allow_wt 'varcap (e14) control: a shell COMMENT line after the capture that quotes a write idiom is not code -> allowed' \
    "R=\$(cat <<'EOF'
echo hi
EOF
); eval \"\$R\"
# cat > @MAIN@/evil.sh
echo done"
vc_allow_wt 'varcap (e15) control: a commented-out write INSIDE the body is a comment for eval too -> allowed' \
    "R=\$(cat <<'EOF'
# cat > @MAIN@/evil.sh
echo hi
EOF
); eval \"\$R\""
vc_allow_wt 'varcap (e16) control: a comment TAIL on a body line is not code -> allowed' \
    "R=\$(cat <<'EOF'
echo hi # note; cat > @MAIN@/evil.sh
EOF
); eval \"\$R\""

# --- (f) controls that were already denied, unchanged ------------------------
vc_deny_wt "varcap (f1) control: the same body fed to an interpreter on the opener line (bash <<'EOF') still denies" \
    "bash <<'EOF'
cat > @MAIN@/evil.sh
EOF"
vc_deny_wt 'varcap (f2) control: the bare redirect still denies' \
    'cat > @MAIN@/evil.sh'

# --- (g) why a second pass: from the MAIN-CHECKOUT cwd the first scan must
# keep judging the lines around the capture exactly as before -----------------
vc_deny_names 'varcap (g1): a relative write BETWEEN the capture and the eval still resolves against the real cwd -> deny, target named' \
    "R=\$(cat <<'EOF'
cd /tmp
EOF
); echo x > evil.sh; eval \"\$R\"" "$VC_MAIN/evil.sh" main
vc_deny_names "varcap (g2): from the main-checkout cwd the body's own relative write denies -> target named" \
    "R=\$(cat <<'EOF'
cat > evil.sh
EOF
); eval \"\$R\"" "$VC_MAIN/evil.sh" main

# --- (h) the ask tier: heredoc two or later of the capture is live there too -
vc_ask_wt "varcap (h1): the $VC_ASK_PHRASE phrase in heredoc TWO of the capture asks, as heredoc one already did (#8156)" \
    "R=\$(cat <<'EOF'
echo part one
EOF
cat <<'INNER'
$VC_ASK_PHRASE
INNER
); eval \"\$R\""

# --- (i) the consumer is recognized by ADJACENCY: accepted on purpose --------
vc_deny_names 'varcap (i1): a word that merely SPELLS eval right before the reference fails closed -> deny, target named' \
    "R=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
); echo eval \"\$R\"" "$VC_MAIN/evil.sh"

# --- (j) review-fix regressions (#16997) -------------------------------------
vc_deny_wt 'varcap (j1): chained double-quoted $(...) captures sharing a closing/opening line still deny' \
    "R1=\"\$(cat <<'EOF'
echo safe
EOF
)\"; R2=\"\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
)\"; eval \"\$R1\"; eval \"\$R2\""
vc_deny_wt 'varcap (j2): chained double-quoted backtick captures sharing a line still deny' \
    "R1=\"\`cat <<'EOF'
echo safe
EOF
\`\"; R2=\"\`cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
\`\"; eval \"\$R1\"; eval \"\$R2\""
VC_TAB=$(printf '\t')
vc_deny_wt 'varcap (j3): a TAB-separated dot-source of a capture with a non-sh target still denies' \
    "R=\$(cat <<'EOF'
cat > @MAIN@/evil.txt
EOF
);.${VC_TAB}\"\$R\""

# --- (k) consumer-to-capture association (PR #16997 review finding 1) --------
vc_allow_wt 'varcap (k1): display-only manual quoting eval "$REPORT" and cat > main stays allowed' \
    "REPORT=\$(cat <<'EOF'
Example invocation: eval \"\$REPORT\"
Example output: cat > @MAIN@/report.txt
EOF
)
echo \"\$REPORT\""
vc_allow_wt 'varcap (k2): unquoted display-only manual quoting eval "$REPORT" and cat > main stays allowed' \
    "REPORT=\$(cat <<EOF
Example invocation: eval \"\$REPORT\"
Example output: cat > @MAIN@/report.txt
EOF
)
echo \"\$REPORT\""
vc_allow_wt "varcap (k3): display-only manual quoting eval \"\$REPORT\" and $VC_ASK_PHRASE stays allowed (ask tier too)" \
    "REPORT=\$(cat <<'EOF'
Example invocation: eval \"\$REPORT\"
Do not run: $VC_ASK_PHRASE
EOF
)
echo \"\$REPORT\""
vc_allow_wt 'varcap (k4): earlier eval before the capture does not mark a later display-only capture as consumed' \
    "REPORT='echo hello'; eval \"\$REPORT\"
REPORT=\$(cat <<'EOF'
cat > @MAIN@/report.txt
EOF
)
echo \"\$REPORT\""
vc_allow_wt 'varcap (k5): same-line reassignment after the capture closes does not consume the capture' \
    "REPORT=\$(cat <<'EOF'
cat > @MAIN@/report.txt
EOF
); echo \"\$REPORT\"; REPORT='echo hello'; eval \"\$REPORT\""
vc_allow_wt 'varcap (k6): unconditional reassignment after echo before a later eval does not consume the capture' \
    "REPORT=\$(cat <<'EOF'
cat > @MAIN@/report.txt
EOF
)
echo \"\$REPORT\"
REPORT='echo hello'; eval \"\$REPORT\""
vc_allow_wt 'varcap (k7): unconditional unset before a later eval does not consume the capture' \
    "REPORT=\$(cat <<'EOF'
cat > @MAIN@/report.txt
EOF
)
echo \"\$REPORT\"
unset REPORT; eval \"\$REPORT\""
vc_allow_wt 'varcap (k8): unconditional replacement by a safe heredoc capture before eval stays allowed' \
    "REPORT=\$(cat <<'EOF'
cat > @MAIN@/report.txt
EOF
)
echo \"\$REPORT\"
REPORT=\$(cat <<'EOF2'
echo safe
EOF2
)
eval \"\$REPORT\""
vc_allow_wt 'varcap (k9): another non-interpreter heredoc mentioning eval "$REPORT" does not consume the capture' \
    "REPORT=\$(cat <<'EOF'
cat > @MAIN@/report.txt
EOF
)
echo \"\$REPORT\"
cat <<'DOC' > /tmp/loom-varcap-doc-$$.md
Example invocation: eval \"\$REPORT\"
DOC"
# Fail-closed controls for (k): conditional, nested, command-prefix, or
# self-referential assignments MUST NOT clear a live capture.
vc_deny_names 'varcap (k10) control: conditional && reassignment does not clear the capture -> deny, target named' \
    "REPORT=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
)
false && REPORT='echo hello'; eval \"\$REPORT\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (k11) control: multi-line && reassignment does not clear the capture -> deny, target named' \
    "REPORT=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
)
false &&
REPORT='echo hello'
eval \"\$REPORT\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (k12) control: if-branch reassignment does not clear the capture -> deny, target named' \
    "REPORT=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
)
if false; then REPORT='echo hello'; fi; eval \"\$REPORT\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (k13) control: subshell reassignment does not clear the capture -> deny, target named' \
    "REPORT=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
)
( REPORT='echo hello' ); eval \"\$REPORT\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (k14) control: command-prefix env assignment before eval does not clear the capture -> deny, target named' \
    "REPORT=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
)
REPORT='echo hello' eval \"\$REPORT\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (k15) control: self-referential reassignment preserves the capture -> deny, target named' \
    "REPORT=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
)
REPORT=\"\$REPORT; echo ok\"; eval \"\$REPORT\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (k16) control: += append preserves the capture -> deny, target named' \
    "REPORT=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
)
REPORT+='; echo ok'; eval \"\$REPORT\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (k17) control: fake assignment inside multi-line quoted string does not clear the capture -> deny, target named' \
    "REPORT=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
)
echo \"line1
REPORT='echo hello'
line3\"
eval \"\$REPORT\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (k18) control: eval BEFORE an unconditional reassignment still consumes the capture -> deny, target named' \
    "REPORT=\$(cat <<'EOF'
cat > @MAIN@/evil.sh
EOF
)
eval \"\$REPORT\"; REPORT='echo hello'" "$VC_MAIN/evil.sh"

# --- (l) consumer-site cwd resolution (PR #16997 review finding 2) -----------
vc_allow_wt 'varcap (l1): body cd to main does not shift cwd for a write between capture and eval -> allow' \
    "R=\$(cat <<'EOF'
cd @MAIN@
EOF
)
echo hi > before-eval.txt
eval \"\$R\""
vc_allow_main 'varcap (l2): relative write captured in main, cd into worktree, then eval -> allow' \
    "R=\$(cat <<'EOF'
echo hi > inside-eval.txt
EOF
)
cd @WT@
eval \"\$R\""
vc_allow_wt 'varcap (l3): relative write captured after cd main, then cd worktree, then eval -> allow' \
    "cd @MAIN@
R=\$(cat <<'EOF'
echo hi > inside-eval.txt
EOF
)
cd @WT@
eval \"\$R\""
vc_allow_wt 'varcap (l4): child-shell consumer (sh -c) cd to main does not leak to a later worktree write -> allow' \
    "R=\$(cat <<'EOF'
cd @MAIN@
EOF
)
sh -c \"\$R\"
echo hi > after-sh.txt"
vc_deny_names 'varcap (l5) control: relative write captured in worktree, cd to main, then eval -> deny, target named' \
    "R=\$(cat <<'EOF'
echo hi > evil.sh
EOF
)
cd @MAIN@
eval \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (l6) control: body cd to main via eval DOES shift cwd for a write AFTER eval -> deny, target named' \
    "R=\$(cat <<'EOF'
cd @MAIN@
EOF
)
eval \"\$R\"
echo hi > after-eval.txt" "$VC_MAIN/after-eval.txt"
vc_deny_names 'varcap (l7) control: child-shell consumer (sh -c) with cd main and relative write inside body still denies -> target named' \
    "R=\$(cat <<'EOF'
cd @MAIN@ && echo hi > evil.sh
EOF
)
sh -c \"\$R\"" "$VC_MAIN/evil.sh"
vc_deny_names 'varcap (l8) control: same variable evaluated in worktree then after cd main denies on the second eval -> target named' \
    "R=\$(cat <<'EOF'
echo hi > dual.txt
EOF
)
cd @WT@
eval \"\$R\"
cd @MAIN@
eval \"\$R\"" "$VC_MAIN/dual.txt"

echo ""

# =========================================================================

print_summary
