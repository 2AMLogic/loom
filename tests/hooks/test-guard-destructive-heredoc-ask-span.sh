#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — the ASK tier
# reads an UNQUOTED heredoc body's live `$( … )` / backtick spans (#17089).
#
# Sibling of test-guard-destructive-heredoc-subst.sh, which owns the same span
# text under worktree-write-confinement (#8035). There the span text reaches
# extract_write_targets()/extract_rm_targets() as a second pass; here it
# reaches the three ask-tier readers that used to see only the heredoc-masked
# COMMAND_ASK_SCAN: the ASK_PATTERNS loop, the force-op scan and the
# stash-scope scan.
#
# The reported shape. `U` is never terminated, so bash reads every later line
# as the body of `U` and expands it; to bash `cat <<'V'` is body text, not a
# command:
#     cat <<U
#     cat <<'V'
#     $( git checkout . )
#     V
# mask_heredoc_bodies_selective() drops the unterminated `<<U` (#5087), places
# `cat <<'V'` on the next line as an ordinary opener and blanks the span line
# as V's inert body -- so the pattern tiers never saw the `git checkout .`
# and the guard ALLOWED a command that really runs it (measured in a
# throwaway repo: a marker file lands). The ask tier now reads the span text
# too, as a text of its own, so the cwd/variable trackers keep reading the
# masked buffer (the AC3 block below pins why that matters).
#
# NOTHING IN THIS SUITE EXECUTES. Every command is a STRING handed to the
# guard as JSON; `$(` and the backtick are spelled through DS/BT so this file
# contains no live substitution of them.
#
# Usage: ./tests/hooks/test-guard-destructive-heredoc-ask-span.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

NL=$'\n'
DS='$('
BT='`'

# --- helpers ---------------------------------------------------------------
# span_repro <inner command> -> the reported four-line shape, with the given
# command inside the live substitution of the unterminated unquoted heredoc.
span_repro() { printf "cat <<U${NL}cat <<'V'${NL}${DS} %s )${NL}V" "$1"; }
# span_closed <inner command> -> the same span in a CLOSED unquoted heredoc.
span_closed() { printf "cat <<U${NL}${DS} %s )${NL}U" "$1"; }
# span_quoted <inner command> -> the quoted control: the same four-line shape
# with `cat <<'U'`, whose end-of-input body is inert.
span_quoted() { printf "cat <<'U'${NL}cat <<'V'${NL}${DS} %s )${NL}V" "$1"; }

SPAN_DL_DIR=$(mktemp -d 2>/dev/null || mktemp -d -t loom-17089-dl)

# span_decide <command> <cwd> [ENV=VAL ...] -> three lines: the guard's
# decision (allow when it emitted none), the decision log's `pattern` tag for
# that decision ("" when it allowed), and the decision's reason text.
span_decide() {
    local cmd="$1" cwd="$2" log out dec tag reason
    shift 2
    log=$(mktemp "$SPAN_DL_DIR/log.XXXXXX")
    out=$(make_input "$cmd" "$cwd" | env LOOM_WORKTREE_PATH="$cwd" \
        LOOM_GUARD_DECISION_LOG=1 LOOM_GUARD_DECISION_LOG_FILE="$log" "$@" "$GUARD" 2>&1) || true
    dec=$(printf '%s' "$out" | jq -r '.hookSpecificOutput.permissionDecision // "allow"' 2>/dev/null) || dec=""
    tag=$( { tail -1 "$log" 2>/dev/null || true; } | jq -r '.pattern // ""' 2>/dev/null) || tag=""
    reason=$(printf '%s' "$out" | jq -r '.hookSpecificOutput.permissionDecisionReason // ""' 2>/dev/null) || reason=""
    printf '%s\n%s\n%s\n' "${dec:-allow}" "${tag:-}" "${reason:-}"
}

# span_reason_tail <command> <reason> -> the reason without the command echo
# the guard prints at its head ("Command requires confirmation: <command>" /
# "Blocked: <command>"), so two commands can be compared on everything else.
span_reason_tail() {
    local reason="$2"
    reason="${reason#Command requires confirmation: $1}"
    reason="${reason#Blocked: $1}"
    printf '%s' "$reason"
}

# assert_span <description> <allow|ask|deny> <tag regex, '' = any> <command>
#             <cwd> [ENV=VAL ...]
assert_span() {
    local desc="$1" want="$2" tagre="$3" cmd="$4" cwd="$5" out dec tag
    TOTAL=$((TOTAL + 1))
    shift 5
    out=$(span_decide "$cmd" "$cwd" "$@")
    dec=$(sed -n 1p <<< "$out")
    tag=$(sed -n 2p <<< "$out")
    if [[ "$dec" == "$want" && ( -z "$tagre" || "$tag" =~ $tagre ) ]] \
        && [[ "$want" != "allow" || -z "$tag" ]]; then
        PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: $desc"
    else
        FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: $desc"
        echo "       Command: $cmd"
        echo "       Expected: $want${tagre:+ (tag ~ $tagre)}; got: $dec [$tag]"
        sed -n '3,$p' <<< "$out" | sed 's/^/       Reason: /'
    fi
    return 0
}

# assert_same_as_top <description> <span command> <top-level command> <cwd>
#                    [ENV=VAL ...]
# The span command must get the SAME decision, the SAME decision-log tag and
# the same reason text (after the command echo) as the top-level command: the
# heredoc spelling changes where the guard reads the command, not its verdict.
assert_same_as_top() {
    local desc="$1" span_cmd="$2" top_cmd="$3" cwd="$4" top span
    local top_dec top_tag top_rest span_dec span_tag span_rest
    TOTAL=$((TOTAL + 1))
    shift 4
    top=$(span_decide "$top_cmd" "$cwd" "$@")
    span=$(span_decide "$span_cmd" "$cwd" "$@")
    top_dec=$(sed -n 1p <<< "$top"); top_tag=$(sed -n 2p <<< "$top")
    span_dec=$(sed -n 1p <<< "$span"); span_tag=$(sed -n 2p <<< "$span")
    top_rest=$(span_reason_tail "$top_cmd" "$(sed -n '3,$p' <<< "$top")")
    span_rest=$(span_reason_tail "$span_cmd" "$(sed -n '3,$p' <<< "$span")")
    if [[ ( "$top_dec" == "ask" || "$top_dec" == "deny" ) \
        && "$span_dec" == "$top_dec" && "$span_tag" == "$top_tag" \
        && "$span_rest" == "$top_rest" ]]; then
        PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: $desc"
    else
        FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: $desc"
        echo "       top-level '$top_cmd': $top_dec [$top_tag]"
        echo "       span form: $span_dec [$span_tag]"
        if [[ "$top_rest" != "$span_rest" ]]; then
            echo "       reason differs after the command echo:"
            echo "         top-level: $top_rest"
            echo "         span form: $span_rest"
        fi
    fi
    return 0
}

# assert_both_allow <description> <span command> <top-level command> <cwd>
#                    [ENV=VAL ...]
# Neither command gets a decision: the span form passes exactly where the bare
# command does.
assert_both_allow() {
    local desc="$1" span_cmd="$2" top_cmd="$3" cwd="$4" top span
    TOTAL=$((TOTAL + 1))
    shift 4
    top=$(span_decide "$top_cmd" "$cwd" "$@")
    span=$(span_decide "$span_cmd" "$cwd" "$@")
    if [[ "$(sed -n 1p <<< "$top")" == "allow" && -z "$(sed -n 2p <<< "$top")" \
        && "$(sed -n 1p <<< "$span")" == "allow" && -z "$(sed -n 2p <<< "$span")" ]]; then
        PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: $desc"
    else
        FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: $desc"
        echo "       top-level '$top_cmd': $(sed -n 1p <<< "$top") [$(sed -n 2p <<< "$top")]"
        echo "       span form: $(sed -n 1p <<< "$span") [$(sed -n 2p <<< "$span")]"
        sed -n '3,$p' <<< "$span" | sed 's/^/       Reason: /'
    fi
    return 0
}

echo -e "${YELLOW}--- Ask tier reads an unquoted heredoc body's live spans (#17089) ---${NC}"

SPAN_REPO=$(make_wt_repo_linked)
SPAN_WT="$SPAN_REPO/.loom/worktrees/issue-1"

# ===========================================================================
# AC1 — the reported shape asks, with the reason the top-level command gets
# ===========================================================================
# Pre-fix verdict for every row here: ALLOW (the span line was blanked as the
# inert body of `cat <<'V'`). Each row compares against the bare command.
assert_same_as_top "ASK_PATTERNS (#17089): \$( git checkout . ) behind an unterminated <<U and a later quoted heredoc asks exactly like the bare command" \
    "$(span_repro 'git checkout .')" 'git checkout .' "$SPAN_WT"
assert_same_as_top "ASK_PATTERNS (#17089): \$( git clean -fd ) in the reported shape asks like the bare command" \
    "$(span_repro 'git clean -fd')" 'git clean -fd' "$SPAN_WT"
assert_same_as_top "ASK_PATTERNS (#17089): \$( git restore . ) in the reported shape asks like the bare command" \
    "$(span_repro 'git restore .')" 'git restore .' "$SPAN_WT"
assert_same_as_top "ASK_PATTERNS (#17089): a BACKTICK span in the reported shape asks like the bare command" \
    "$(span_repro "${BT} git checkout . ${BT}")" 'git checkout .' "$SPAN_WT"
# Both openers on ONE line (`cat <<U <<'V'`): bash has no body left to give V,
# so the span is the end-of-input body of U just the same.
assert_same_as_top "ASK_PATTERNS (#17089): both openers on one line (cat <<U <<'V') ask like the bare command" \
    "cat <<U <<'V'${NL}${DS} git checkout . )${NL}V" 'git checkout .' "$SPAN_WT"
# `<<-U` (tab-stripping) opener -- same body semantics, different opener.
assert_same_as_top "ASK_PATTERNS (#17089): an unterminated <<-U opener asks like the bare command" \
    "cat <<-U${NL}cat <<'V'${NL}${DS} git checkout . )${NL}V" 'git checkout .' "$SPAN_WT"
# A span that opens and closes on different lines is one live command too.
assert_same_as_top "ASK_PATTERNS (#17089): a MULTI-LINE \$( ) span in the reported shape asks like the bare command" \
    "cat <<U${NL}cat <<'V'${NL}${DS} echo one${NL}git checkout . )${NL}V" 'git checkout .' "$SPAN_WT"
# Controls that already asked before the fix, pinned so the fix cannot move
# them: the span line stays visible when no quoted heredoc is placed over it.
assert_same_as_top "ASK_PATTERNS (#17089 control): a LONE unterminated <<U asks like the bare command" \
    "cat <<U${NL}${DS} git checkout . )" 'git checkout .' "$SPAN_WT"
assert_same_as_top "ASK_PATTERNS (#17089 control): a CLOSED unquoted heredoc asks like the bare command" \
    "$(span_closed 'git checkout .')" 'git checkout .' "$SPAN_WT"

# ===========================================================================
# AC2 — the quoted control still allows
# ===========================================================================
assert_span "ASK_PATTERNS (#17089, AC2): an unterminated QUOTED <<'U' keeps the span inert and allows" \
    allow '' "$(span_quoted 'git checkout .')" "$SPAN_WT"
assert_span "ASK_PATTERNS (#17089, AC2): an unterminated double-quoted <<\"U\" allows too" \
    allow '' "cat <<\"U\"${NL}cat <<'V'${NL}${DS} git checkout . )${NL}V" "$SPAN_WT"
assert_span "ASK_PATTERNS (#17089, AC2): a backslash-escaped \\\$( ) in the reported shape is literal text and allows" \
    allow '' "cat <<U${NL}cat <<'V'${NL}\\${DS} git checkout . )${NL}V" "$SPAN_WT"

# ===========================================================================
# Narrows, never widens: prose and harmless spans stay inert
# ===========================================================================
assert_span "ASK_PATTERNS (#17089): the reported shape carrying only a harmless \$( echo ) span allows" \
    allow '' "$(span_repro 'echo hi')" "$SPAN_WT"
assert_span "ASK_PATTERNS (#17089): a QUOTED heredoc body that quotes 'git checkout .' as prose allows" \
    allow '' "cat > /tmp/loom-17089-note.md <<'EOF'${NL}never run \$( git checkout . ) here${NL}EOF" "$SPAN_WT"
assert_span "ASK_PATTERNS (#17089): the Judge idiom --body \"\$(cat <<'EOF' … EOF)\" quoting an ask phrase allows" \
    allow '' "gh pr comment 1 --body \"${DS}cat <<'EOF'${NL}advice: git checkout . discards edits${NL}EOF${NL})\"" "$SPAN_WT"
assert_span "ASK_PATTERNS (#17089): plain prose in an UNQUOTED body plus a harmless \$( date ) span allows" \
    allow '' "cat > /tmp/loom-17089-note.md <<EOF${NL}rotting >=3d, clean${NL}generated \$( date -u +%Y-%m-%d )${NL}EOF" "$SPAN_WT"

# Stated cost, pinned so it cannot change silently: heredoc_delim_at() is
# quote-blind, so an unquoted FALSE opener (an arithmetic shift with
# identifier operands) makes the rest of the command count as a live body,
# and a span inside a real quoted heredoc opened after it is scanned as code.
# An ask, never a missed one.
assert_span "ASK_PATTERNS (#17089 stated cost): after an unquoted false opener, a \$( ) in a later quoted body asks" \
    ask '^ask:' "x=\$(( a << b ))${NL}cat <<'EOF'${NL}run \$( git checkout . ) first${NL}EOF" "$SPAN_WT"

# Fail closed (#16331): the span collector is an awk pass like every other
# masked copy, so a host whose awk rejects it must not turn the reported shape
# back into an allow. The selective stub below fails ONLY the program file
# that defines heredoc_unquoted_subst_spans() (_run_awk_prog hands awk its
# program through `-f <file>`) and runs every other program for real; the
# guard then has no span text to match and its final ALLOW refuses to fire.
SPAN_SEL_DIR=$(mktemp -d 2>/dev/null || mktemp -d -t loom-17089-sel)
SPAN_REAL_AWK=$(command -v awk)
cat > "$SPAN_SEL_DIR/awk" <<STUB
#!/usr/bin/env bash
_span_expect_file=false
for _span_a in "\$@"; do
    if [[ "\$_span_expect_file" == true ]]; then
        if grep -q heredoc_unquoted_subst_spans "\$_span_a" 2>/dev/null; then exit 2; fi
        break
    fi
    [[ "\$_span_a" == "-f" ]] && _span_expect_file=true
done
exec "$SPAN_REAL_AWK" "\$@"
STUB
chmod +x "$SPAN_SEL_DIR/awk"
assert_span "fail-closed (#17089 x #16331): a host whose awk rejects the span collector denies the reported shape masker-failed, naming the pass" \
    deny '^masker-failed$' "$(span_repro 'git checkout .')" "$SPAN_WT" PATH="$SPAN_SEL_DIR:$PATH"
TOTAL=$((TOTAL + 1))
SPAN_SEL_OUT=$(span_decide "$(span_repro 'git checkout .')" "$SPAN_WT" PATH="$SPAN_SEL_DIR:$PATH")
if [[ "$(sed -n 3p <<< "$SPAN_SEL_OUT")" == *masker-failed*ask_span_text* ]]; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: fail-closed (#17089 x #16331): the masker-failed reason names the ask_span_text pass"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: fail-closed (#17089 x #16331): the masker-failed reason names the ask_span_text pass"
    sed 's/^/       /' <<< "$SPAN_SEL_OUT" | cut -c1-300
fi
# The same stub leaves an ordinary command alone: only the one program fails.
assert_span "fail-closed (#17089 x #16331 control): with only the span collector broken, the quoted control still allows" \
    allow '' "$(span_quoted 'git checkout .')" "$SPAN_WT" PATH="$SPAN_SEL_DIR:$PATH"

echo ""
echo -e "${YELLOW}--- Force-op scan reads the span text (#17089) ---${NC}"

# Default mode (all): any force op asks. Same tag and reason as the bare command.
assert_same_as_top "force-op (#17089): an own-branch force push in the reported shape asks like the bare command (mode all)" \
    "$(span_repro 'git push --force origin feature/issue-1')" 'git push --force origin feature/issue-1' "$SPAN_WT"
assert_same_as_top "force-op (#17089): git reset --hard in the reported shape asks like the bare command (mode all)" \
    "$(span_repro 'git reset --hard')" 'git reset --hard' "$SPAN_WT"
assert_same_as_top "force-op (#17089): a CLOSED unquoted heredoc's \$( git reset --hard ) asks like the bare command (mode all)" \
    "$(span_closed 'git reset --hard')" 'git reset --hard' "$SPAN_WT"
assert_span "force-op (#17089): the quoted control carrying a force push allows" \
    allow '' "$(span_quoted 'git push --force origin feature/issue-1')" "$SPAN_WT"

# Protected mode: own-branch force ops pass through, exactly as the bare
# command does -- the span pass starts from the hook cwd when the outer
# command has no cd.
assert_both_allow "force-op (#17089): protected mode lets an own-branch force push in the reported shape through like the bare command" \
    "$(span_repro 'git push --force origin feature/issue-1')" 'git push --force origin feature/issue-1' "$SPAN_WT" LOOM_FORCE_SCOPE=protected
assert_both_allow "force-op (#17089): protected mode lets an own-branch reset in the reported shape through like the bare command" \
    "$(span_repro 'git reset --hard origin/feature/issue-1')" 'git reset --hard origin/feature/issue-1' "$SPAN_WT" LOOM_FORCE_SCOPE=protected

# ...but a span runs wherever the OUTER command had got to, which the span
# pass cannot see: behind any cd word its cwd is unknown, and protected mode
# asks rather than judging a stale one (the #15169 rule the rm span pass uses).
assert_span "force-op (#17089): protected mode asks unknown-cwd for a span reset behind an outer cd" \
    ask '^force-op:unknown-cwd$' "cd /tmp${NL}$(span_repro 'git reset --hard')" "$SPAN_WT" LOOM_FORCE_SCOPE=protected
assert_span "force-op (#17089): protected mode asks unknown-cwd for a span BARE force push behind an outer cd" \
    ask '^force-op:unknown-cwd$' "cd /tmp${NL}$(span_repro 'git push --force')" "$SPAN_WT" LOOM_FORCE_SCOPE=protected
assert_span "force-op (#17089): mode all asks force-op:all for a span reset behind an outer cd" \
    ask '^force-op:all$' "cd /tmp${NL}$(span_repro 'git reset --hard')" "$SPAN_WT" LOOM_FORCE_SCOPE=all

echo ""
echo -e "${YELLOW}--- Stash-scope scan reads the span text (#17089) ---${NC}"

# MAIN checkout: a raw stash pop asks.
assert_same_as_top "stash-scope (#17089): \$( git stash pop ) in the reported shape asks like the bare command (main checkout)" \
    "$(span_repro 'git stash pop')" 'git stash pop' "$SPAN_REPO"
assert_span "stash-scope (#17089): the quoted control carrying a stash pop allows (main checkout)" \
    allow '' "$(span_quoted 'git stash pop')" "$SPAN_REPO"

# Two managed worktrees: a pop asks, a create denies with the per-issue
# replacement.
SPAN2_REPO=$(make_wt_repo_two_linked)
SPAN2_WT="$SPAN2_REPO/.loom/worktrees/issue-1"
assert_same_as_top "stash-scope (#17089): \$( git stash pop ) in the reported shape asks like the bare command (two worktrees)" \
    "$(span_repro 'git stash pop')" 'git stash pop' "$SPAN2_WT"
assert_same_as_top "stash-scope (#17089): \$( git stash ) in the reported shape denies create-redirect like the bare command (two worktrees)" \
    "$(span_repro 'git stash')" 'git stash' "$SPAN2_WT"
assert_same_as_top "stash-scope (#17089): a CLOSED unquoted heredoc's \$( git stash ) denies create-redirect like the bare command" \
    "$(span_closed 'git stash')" 'git stash' "$SPAN2_WT"
assert_span "stash-scope (#17089): the quoted control carrying a stash create allows (two worktrees)" \
    allow '' "$(span_quoted 'git stash')" "$SPAN2_WT"

# Same precision as the bare scan (#7363): a grep's own quoted search pattern
# inside a span is inert search text.
assert_span "stash-scope (#17089 x #7363): a grep's quoted pattern naming a stash pop inside a span allows" \
    allow '' "cat <<EOF${NL}${DS} grep -c \"run git stash pop; then\" notes.md )${NL}EOF" "$SPAN2_WT"

# A span stash op behind an outer cd: scope unknown, a recovery asks.
assert_span "stash-scope (#17089): a span stash pop behind an outer cd asks unknown-cwd" \
    ask '^stash-scope:unknown-cwd$' "cd /tmp${NL}$(span_repro 'git stash pop')" "$SPAN_WT"

echo ""
echo -e "${YELLOW}--- The cwd/variable trackers keep reading the masked buffer (#17089, AC3) ---${NC}"
# `x=$(( a << b ))` is an arithmetic shift, not a heredoc; the quoted heredoc
# after it is inert. Real bash (measured in a throwaway linked worktree) runs
# only the last line, from the worktree, and writes <main>/pwned.txt -- so
# the write must DENY with the target named. Show the tracker the quoted
# body and it follows the inert `cd /tmp`, judges `../../../pwned.txt` from
# /tmp, and ALLOWS the write into the main checkout.
SPAN3_REPO=$(make_wt_repo_linked)
SPAN3_WT="$SPAN3_REPO/.loom/worktrees/issue-1"
SPAN_AC3="x=\$(( a << b ))${NL}cat <<'EOF'${NL}cd /tmp${NL}EOF${NL}cp /tmp/loom-17089-src.txt ../../../pwned.txt"
SPAN_OUT=$(span_decide "$SPAN_AC3" "$SPAN3_WT")
SPAN_AC3_REASON=$(sed -n '3,$p' <<< "$SPAN_OUT")
TOTAL=$((TOTAL + 1))
if [[ "$(sed -n 1p <<< "$SPAN_OUT")" == "deny" && "$SPAN_AC3_REASON" == *"/pwned.txt"* \
    && "$SPAN_AC3_REASON" == *'main repository checkout'* ]]; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: write-confinement (#17089, AC3): a relative write after an arithmetic-shift false opener and an inert quoted 'cd /tmp' still denies, target named"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: write-confinement (#17089, AC3): a relative write after an arithmetic-shift false opener and an inert quoted 'cd /tmp' still denies, target named"
    echo "       Command: $SPAN_AC3"
    sed 's/^/       /' <<< "$SPAN_OUT"
fi
# Control: the same write without the false opener line.
assert_span "write-confinement (#17089, AC3 control): the same write with no false opener denies" \
    deny '^worktree-write-confinement$' "cat <<'EOF'${NL}cd /tmp${NL}EOF${NL}cp /tmp/loom-17089-src.txt ../../../pwned.txt" "$SPAN3_WT"

rm -rf "$SPAN_REPO" "$SPAN2_REPO" "$SPAN3_REPO" "$SPAN_DL_DIR" "$SPAN_SEL_DIR"

echo ""

# =========================================================================

print_summary
