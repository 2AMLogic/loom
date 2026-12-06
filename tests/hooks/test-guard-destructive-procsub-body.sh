#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — a command-word
# write idiom as the FIRST command of a process substitution body, under
# worktree-write-confinement (#16913).
#
# Sibling of test-guard-destructive-dq-subst.sh (the double-quoted `$( … )`
# half of the same mechanism, #16823) and of
# test-guard-destructive-heredoc-subst.sh (#8035). Shared fixtures, assertions
# and the GUARD path live in tests/hooks/lib/guard-destructive-harness.sh
# exactly as they do there.
#
# Usage: ./tests/hooks/test-guard-destructive-procsub-body.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo ""
echo -e "${YELLOW}--- Process substitution body vs. write confinement (#16913) ---${NC}"
# =========================================================================
# BACKGROUND
#
# `<( cmd )` / `>( cmd )` runs `cmd` as a command of its own, yet in
# extract_write_targets() a write idiom that is the FIRST command of the body
# was invisible:
#
#   * the tee / sed -i / cp / mv / mkdir idioms are keyed on the COMMAND WORD
#     of a `;`/`&`/`|`-delimited segment, and `<(` / `)` is not a segment
#     boundary, so the segment's command word was `echo`, never `cp`;
#   * once an INNER separator follows, the default cut does make the NEXT
#     inner command its own segment -- so only the first one was never seen.
#
# Measured from a `.loom-managed` worktree: `echo <(cp /tmp/src.txt <main>/f)`
# ALLOWED while real bash wrote the file. extract_write_targets() now scans
# one more text, the INNER VIEW: the command with every process substitution
# body scanned as a subshell before its containing command, so
# the body's first command becomes the command word of its own segment and is
# judged exactly as the bare form is -- same cwd tracking, same same-command
# variable resolution.
#
# FIXTURE: a throwaway main checkout with a real linked worktree at
# <repo>/.loom/worktrees/issue-1 carrying the `.loom-managed` sentinel. PS_WT
# is the acting cwd for the deny assertions; PS_MAIN (the main checkout's own
# cwd, with a sibling managed worktree) is the acting cwd for the
# no-false-deny floor, because a phantom RELATIVE target would be cwd-joined
# into the checkout and denied there.
#
# NOTHING IN THIS SUITE EXECUTES. Every command is a string handed to the
# guard as JSON. Each assertion below takes a TEMPLATE: an unquoted bash word
# built from single-quoted segments (literal test data, `<(`, `"` and newlines
# included), with @MAIN@ and @WT@ standing in for the fixture paths.

PS_MAIN=$(make_wt_repo_linked)
PS_WT="$PS_MAIN/.loom/worktrees/issue-1"

# ps <template> — command text with @MAIN@ and @WT@ replaced by the fixture paths.
ps() {
    local t="$1"
    t="${t//@WT@/$PS_WT}"
    t="${t//@MAIN@/$PS_MAIN}"
    printf '%s' "$t"
}

# One template-taking wrapper per harness assertion. The command text is
# expanded in an assignment (no word splitting), so a template may span lines.
ps_deny_wt()    { local c; c=$(ps "$2"); assert_deny_in_worktree "$1" "$c" "$PS_WT"; }
ps_allow_wt()   { local c; c=$(ps "$2"); assert_allow_in_worktree "$1" "$c" "$PS_WT"; }
ps_deny_main()  { local c; c=$(ps "$2"); assert_deny "$1" "$c" "$PS_MAIN"; }
ps_allow_main() { local c; c=$(ps "$2"); assert_allow "$1" "$c" "$PS_MAIN"; }

# Read-only from both cwds: allowed with the worktree pin (the acting
# worktree), and from the main checkout cwd, where a phantom relative target
# would be denied.
ps_allow_both() {
    ps_allow_wt "$1 (worktree cwd)" "$2"
    ps_allow_main "$1 (main cwd)" "$2"
}

# ps_deny_names <description> <template> <target-ERE> — from the worktree cwd
# the command is DENIED, and the deny names the write target: the reason
# matches  write to '<target-ERE>' resolves to the main repository checkout
ps_deny_names() {
    local c output reason
    c=$(ps "$2")
    TOTAL=$((TOTAL + 1))
    output=$(run_guard_in_worktree "$c" "$PS_WT") || true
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

# --- (a) the issue's reproduction lines, each denied with the target named --
ps_deny_names 'ps-body (a1): echo <(cp /tmp/src.txt <main>/evil.sh) (the issue repro) -> deny, target named' \
    'echo <(cp /tmp/src.txt @MAIN@/evil.sh)' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (a2): echo >(cp /tmp/src.txt <main>/evil.sh) -> deny, target named' \
    'echo >(cp /tmp/src.txt @MAIN@/evil.sh)' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (a3): echo <(mkdir -p <main>/evil-dir) -> deny, target named' \
    'echo <(mkdir -p @MAIN@/evil-dir)' "$PS_MAIN/evil-dir"
ps_deny_names 'ps-body (a4): X=<(cp /tmp/src.txt <main>/evil.sh); echo done -> deny, target named' \
    'X=<(cp /tmp/src.txt @MAIN@/evil.sh); echo done' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (a5): diff <(cp /tmp/src.txt <main>/evil.sh) <(echo x) -> deny, target named' \
    'diff <(cp /tmp/src.txt @MAIN@/evil.sh) <(echo x)' "$PS_MAIN/evil.sh"
# The control: an UNQUOTED `>` in the body was already seen by the first scan.
ps_deny_names 'ps-body (a6) control: echo <(cat > <main>/evil.sh) keeps denying, target named' \
    'echo <(cat > @MAIN@/evil.sh)' "$PS_MAIN/evil.sh"

# --- (b) the other command-word idioms, and the target quoted inside the body
# -- the everyday spelling ------------------------------------------------
ps_deny_names 'ps-body (b): cp with the destination quoted inside the body -> deny, target named' \
    'echo <(cp /tmp/src.txt "@MAIN@/evil.sh")' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (b): mv inside the body -> deny, target named' \
    'echo <(mv /tmp/src.txt "@MAIN@/evil.sh")' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (b): sed -i inside the body -> deny, target named' \
    'echo <(sed -i s/a/b/ "@MAIN@/evil.sh")' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (b): tee inside the body -> deny, target named' \
    'echo <(echo hi | tee "@MAIN@/evil.sh")' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (b): mkdir -m inside the body -> deny, target named' \
    'echo <(mkdir -m 0755 "@MAIN@/evil-dir")' "$PS_MAIN/evil-dir"
ps_deny_names 'ps-body (b): an append ">>" with a quoted target inside the body -> deny, target named' \
    'echo <(cat >> "@MAIN@/evil.sh")' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (b): the second of two bodies is judged too -> deny, target named' \
    'diff <(sort a) <(cp /tmp/src.txt "@MAIN@/evil.sh")' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (b) control: the bare forms still deny, target named' \
    'cp /tmp/src.txt "@MAIN@/evil.sh"' "$PS_MAIN/evil.sh"

# --- (c) read-only controls keep allowing --------------------------------
ps_allow_both 'ps-body (c) control: diff <(sort a) <(sort b)' \
    'diff <(sort a) <(sort b)'
ps_allow_both 'ps-body (c) control: echo >(grep x)' \
    'echo >(grep x)'
ps_allow_both 'ps-body (c): comm over two sorted streams' \
    'comm -23 <(sort a) <(sort b)'
ps_allow_both 'ps-body (c): a process substitution as stdin' \
    'cat < <(echo hi)'
ps_allow_both 'ps-body (c): a git query in the body' \
    'echo <(git rev-parse HEAD)'
ps_allow_both 'ps-body (c): two output substitutions in one echo' \
    'echo <(echo hi) >(echo bye)'
ps_allow_both 'ps-body (c): piped into an output substitution' \
    'echo x | >(tr a b)'
ps_allow_both 'ps-body (c): a read loop fed by a process substitution' \
    'while read -r line; do echo "$line"; done < <(printf "%s\n" a b)'
ps_allow_both 'ps-body (c): a redirect after the substitution still writes to /dev/null' \
    'echo <(sort a) > /dev/null'
ps_allow_both 'ps-body (c): stderr folded away inside the body' \
    'echo <(cat a 2>/dev/null)'
ps_allow_both 'ps-body (c): a gzip capture to /tmp' \
    'tar cf - . | >(gzip > /tmp/loom-16913-out.tgz)'
# From the MAIN checkout cwd this row is a pre-existing false positive of the
# FIRST scan, which judges the `>(wc` fragment of `tee >(wc -l)` as a tee
# operand (#13814's direction for `tee`): unchanged by this pass, so it is
# asserted only where that fragment lands inside the acting worktree.
ps_allow_wt 'ps-body (c): tee into an output substitution that counts lines -> allow' \
    'echo hi | tee >(wc -l)'
ps_allow_wt 'ps-body (c): tee into an output substitution, the real target inside the acting worktree -> allow' \
    'echo hi | tee >(wc -l) "@WT@/out.txt"'

# --- inert text: no live substitution. Asserted from the main checkout cwd,
# where a phantom relative target would be denied.
ps_allow_main 'ps-body floor: echo "<(cp … <main>/evil.sh)" is double-quoted data -> allow' \
    'echo "<(cp /tmp/src.txt "@MAIN@/evil.sh")"'
ps_allow_main 'ps-body floor: the same body single-quoted is data -> allow' \
    'echo '"'"'cp /tmp/src.txt "@MAIN@/evil.sh"'"'"''
ps_allow_main 'ps-body floor: a backslash-escaped <( is literal text -> allow' \
    'echo \<\(cp /tmp/src.txt "@MAIN@/evil.sh"\)'
ps_allow_main 'ps-body floor: a quoted target inside a quoted body is data -> allow' \
    'echo "cat > <main>/evil.sh"'
ps_allow_main 'ps-body floor: arithmetic `$(( 1 <(2) ))` is a comparison -> allow' \
    'echo $(( 1 <(2) ))'
ps_allow_main 'ps-body floor: a shift inside arithmetic -> allow' \
    'echo $(( 1 << 3 ))'
ps_allow_main 'ps-body floor: `${x:-(cmd)}` without the angle bracket is literal text -> allow' \
    'X=; echo ${X:-(cp /tmp/src.txt "@MAIN@/evil.sh")}'
ps_allow_main 'ps-body floor: a here-string is not a body opener -> allow' \
    'echo "a)b" <<< "(cp /tmp/src.txt "@MAIN@/evil.sh")"'
# The operators bash spells with the same two bytes are not openers either: a
# here-string, a read-write and an append redirect. (Their file names are the
# first scan's business, so these are asserted from the worktree cwd.)
ps_allow_wt 'ps-body floor: `<<<(…)` is a here-string -> allow' \
    'cat <<<(cp /tmp/src.txt "@MAIN@/evil.sh")'
ps_allow_wt 'ps-body floor: `<>(…)` is a read-write redirect -> allow' \
    'cat <>(cp /tmp/src.txt "@MAIN@/evil.sh")'
ps_allow_wt 'ps-body floor: `>>(…)` is an append redirect -> allow' \
    'echo hi >>(cp /tmp/src.txt "@MAIN@/evil.sh")'

# --- (d) containers --------------------------------------------------------
ps_deny_names 'ps-body (d): inside an UNQUOTED $( … ) -> deny, target named' \
    'echo $(echo <(cp /tmp/src.txt "@MAIN@/evil.sh"))' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (d): inside a double-quoted $( … ) -> deny, target named' \
    'echo "$(echo <(cp /tmp/src.txt "@MAIN@/evil.sh"))"' "$PS_MAIN/evil.sh"
# ...and inside the `$( … )` an UNQUOTED heredoc body expands: the outer
# shell runs that substitution while it builds the body.
ps_deny_names 'ps-body (d): inside a $( … ) of an unquoted heredoc body -> deny, target named' \
    'cat <<EOF
$(echo <(cp /tmp/src.txt "@MAIN@/evil.sh"))
EOF' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (d): inside backticks -> deny, target named' \
    'echo `echo <(cp /tmp/src.txt "@MAIN@/evil.sh")`' "$PS_MAIN/evil.sh"
# Inside UNQUOTED backticks the quotes are real quotes: bash runs no
# substitution there, so neither may the guard.
ps_allow_main 'ps-body (d): a quoted <( … ) inside unquoted backticks is data -> allow' \
    'echo `echo "<(cp /tmp/src.txt "@MAIN@/evil.sh")"`'
ps_deny_names 'ps-body (d): glued to an argument -> deny, target named' \
    'echo x<(cp /tmp/src.txt "@MAIN@/evil.sh")' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (d): glued to an fd digit (2>( … )) -> deny, target named' \
    'echo hi 2>(cp /tmp/src.txt "@MAIN@/evil.sh")' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (d): an assignment in front of a command -> deny, target named' \
    'X=<(cp /tmp/src.txt "@MAIN@/evil.sh") echo done' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (d): inside ${x:-…} -> deny, target named' \
    'X=; echo ${X:-<(cp /tmp/src.txt "@MAIN@/evil.sh")}' "$PS_MAIN/evil.sh"
# ...but not inside double quotes, where bash performs no substitution.
ps_allow_main 'ps-body (d): inside "${x:-…}" is double-quoted data -> allow' \
    'X=; echo "${X:-<(cp /tmp/src.txt "@MAIN@/evil.sh")}"'
ps_deny_names 'ps-body (d): a MULTI-LINE body -> deny, target named' \
    'diff <(cp /tmp/src.txt "@MAIN@/evil.sh"
) <(echo x)' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (d): a substitution nested in a substitution -> deny, target named' \
    'echo <(echo <(cp /tmp/src.txt "@MAIN@/evil.sh"))' "$PS_MAIN/evil.sh"
# A quoted ")" before the write must not end the body early and leave the
# closer glued to the destination.
ps_deny_names 'ps-body (d): a quoted ")" earlier in the body -> deny, target named' \
    'echo <(echo "a)b"; cp /tmp/src.txt "@MAIN@/evil.sh")' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (d): a ")" inside ${x:-…} earlier in the body -> deny, target named' \
    'X=; echo <(echo ${X:-)}; cp /tmp/src.txt "@MAIN@/evil.sh")' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (d): arithmetic with a parenthesised term before the write -> deny, target named' \
    'echo <(echo $(( 1 + (2) )); cp /tmp/src.txt "@MAIN@/evil.sh")' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (d): in a subshell group -> deny, target named' \
    '( echo <(cp /tmp/src.txt "@MAIN@/evil.sh") )' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (d): in a for loop -> deny, target named' \
    'for f in a; do echo <(cp /tmp/src.txt "@MAIN@/evil.sh"); done' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (d): in a function body -> deny, target named' \
    'f() { echo <(cp /tmp/src.txt "@MAIN@/evil.sh"); }; f' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (d): a `case` pattern paren starts the arm, its cp is judged -> deny, target named' \
    'X=a; echo <(case $X in a) cp /tmp/src.txt "@MAIN@/evil.sh";; esac); echo done' "$PS_MAIN/evil.sh"
# bash does not expand the substitution when the `&&` list short-circuits;
# the guard judges an `&&` list flat, exactly as it does `false && cp …`.
ps_deny_wt 'ps-body (d) conservative: behind a false && the write is still denied' \
    'false && echo <(cp /tmp/src.txt "@MAIN@/evil.sh")'
# A substitution that begins a word of a conditional runs in bash too.
ps_deny_names 'ps-body (d): at the word start of a [[ ]] conditional -> deny, target named' \
    '[[ <(cp /tmp/src.txt "@MAIN@/evil.sh") == x ]]' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body (d): a heredoc opened later in the same command -> deny, target named' \
    'echo <(cp /tmp/src.txt "@MAIN@/evil.sh") <<EOF
data
EOF' "$PS_MAIN/evil.sh"
# A relative target from the MAIN checkout cwd (no worktree pin): the write
# lands in the checkout exactly as the bare form does.
ps_deny_main 'ps-body (d): a RELATIVE write in the body from the main checkout cwd -> deny' \
    'echo <(cp /tmp/src.txt evil.txt)'
ps_deny_main 'ps-body (d) control: the bare relative write from the main checkout cwd -> deny' \
    'cp /tmp/src.txt evil.txt'
# The cwd is threaded: the body is judged where bash runs it.
ps_deny_names 'ps-body (d): a relative write after a cd into the main checkout -> deny, target named' \
    'cd "@MAIN@" && echo <(cp /tmp/src.txt evil.sh)' "$PS_MAIN/evil.sh"
ps_allow_wt 'ps-body (d): a relative write after a cd into the acting worktree -> allow' \
    'cd "@WT@" && echo <(cp /tmp/src.txt notes.txt)'

# --- heredocs --------------------------------------------------------------
# A live unquoted heredoc body earlier in the same command. Its prose carries
# an apostrophe, so a walker that read the body as shell code would lose the
# quote state and never reach the real write on the last line.
ps_deny_names 'ps-body: after a live unquoted heredoc body with an apostrophe -> deny, target named' \
    'cat > /tmp/loom-16913-a.md <<EOF
it'"'"'s $(date)
EOF
echo done && echo <(cp /tmp/src.txt "@MAIN@/evil.sh")' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body: after a quoted heredoc body with an apostrophe and a texted idiom -> deny, target named' \
    'cat > /tmp/loom-16913-doc.md <<'"'"'EOF'"'"'
it'"'"'s not live: echo <(cp /tmp/src.txt "@MAIN@/evil.sh")
EOF
echo <(cp /tmp/src.txt "@MAIN@/evil.sh")' "$PS_MAIN/evil.sh"
# A body fed to a real shell is live code (#5351).
ps_deny_names 'ps-body: a bash <<'"'"'EOF'"'"' body (quoted delimiter) carrying the substitution -> deny, target named' \
    'bash <<'"'"'EOF'"'"'
echo <(cp /tmp/src.txt "@MAIN@/evil.sh")
EOF' "$PS_MAIN/evil.sh"
ps_deny_names 'ps-body: a bash <<EOF body (unquoted delimiter) carrying the substitution -> deny, target named' \
    'bash <<EOF
echo <(cp /tmp/src.txt "@MAIN@/evil.sh")
EOF' "$PS_MAIN/evil.sh"
# A heredoc inside the body is text for its sink, not a command.
ps_allow_main 'ps-body floor: a heredoc body inside the substitution that merely TEXTS the target -> allow' \
    'diff <(cat <<EOF
@MAIN@/evil.sh
EOF
) a'
ps_allow_both 'ps-body floor: an unquoted heredoc inside the body, then a read-only sort -> allow' \
    'diff <(sort <<EOF
b
a
EOF
) a'
# Inert heredoc bodies that merely QUOTE the idiom (this repo's own
# recommended --body idiom): the pass must not read them as live code.
ps_allow_wt 'ps-body floor: a QUOTED heredoc body quoting the idiom inside --body "$(cat …)" -> allow' \
    'gh issue comment 1 --body "$(cat <<'"'"'EOF'"'"'
doc: echo <(cp /tmp/src.txt "@MAIN@/evil.sh")
EOF
)"'
# An UNQUOTED heredoc line stays visible because of its own live `$(…)`. The
# rest of that line is still data for the sink: only the `$(…)` is expanded.
ps_allow_main 'ps-body floor: a live unquoted heredoc line that merely TEXTS the idiom next to a $(…) -> allow' \
    'cat <<EOF
see $(date) and tee >(cp /tmp/src.txt "@MAIN@/evil.sh")
EOF'

# --- a same-command variable is resolved inside the body as it is in the
# bare form, because the body stays in source order. Without that these
# failed closed as unresolved variables -- a false positive on a legitimate
# write -- or resolved nothing at all.
ps_deny_names 'ps-body: a same-command assignment INTO the main checkout, written through the body -> deny, target named' \
    'D="@MAIN@"; echo <(cp /tmp/src.txt "$D/f.txt")' "$PS_MAIN/f.txt"
ps_deny_names 'ps-body: an exported assignment into main -> deny, target named' \
    'export D="@MAIN@"; echo <(cp /tmp/src.txt "$D/f.txt")' "$PS_MAIN/f.txt"
# An assignment made INSIDE the body resolves for the inner view (`D=MAIN;
# cp … "$D/f"` is what the body becomes), but the verdict is already the first
# scan's: its default cut hands `cp … "$D/f.txt")` a segment of its own with
# the assignment left behind in the previous one, which fails closed as an
# unresolved variable. Either way the write is denied.
assert_deny_in_worktree 'ps-body: an assignment made INSIDE the body, before a write into main -> deny' \
    "$(ps 'echo <(D="@MAIN@"; cp /tmp/src.txt "$D/f.txt")')" "$PS_WT"
ps_allow_wt 'ps-body: a same-command assignment to /tmp, written through the body -> allow' \
    'D=/tmp/loom-16913-out; echo <(cp /tmp/src.txt "$D/f.txt")'
ps_allow_wt 'ps-body: an assignment in front of a command is resolved too -> allow' \
    'A=1 B=/tmp/loom-16913-out env true; echo <(cp /tmp/src.txt "$B/f.txt")'
ps_allow_main 'ps-body: a /tmp assignment and a tee through the body, from the main cwd -> allow' \
    'LOG=/tmp/loom-16913-x.log; echo <(make 2>&1 | tee "$LOG")'
# No assignment anywhere: the body fails closed exactly as the bare form does.
assert_deny_in_worktree 'ps-body: a variable with NO same-command assignment still fails closed' \
    "$(ps 'echo <(cp /tmp/src.txt "$LOOM_16913_UNSET/f.txt")')" "$PS_WT"
assert_deny_in_worktree 'ps-body control: the bare form fails closed on it too' \
    "$(ps 'cp /tmp/src.txt "$LOOM_16913_UNSET/f.txt"')" "$PS_WT"
# A TRAILING assignment must not resolve the body's variable.
assert_deny_in_worktree 'ps-body: trailing assignment after the body -> deny' \
    "$(ps 'echo <(cp /tmp/src.txt "$LOOM_16913_UNSET/evil.sh"); LOOM_16913_UNSET=/tmp/safe')" "$PS_WT"

# --- targets that are fine: inside the acting worktree, or out of tree
ps_allow_wt 'ps-body floor: a write INSIDE the acting worktree -> allow' \
    'echo <(cp /tmp/src.txt "@WT@/notes.txt")'
ps_allow_wt 'ps-body floor: mkdir inside the acting worktree -> allow' \
    'echo <(mkdir -p "@WT@/evil-dir")'
ps_allow_wt 'ps-body floor: a write to /tmp -> allow' \
    'echo <(cp /tmp/src.txt /tmp/loom-16913-notes.txt)'
ps_allow_wt 'ps-body floor: a write to /dev/null -> allow' \
    'echo <(cat > /dev/null)'
ps_allow_main 'ps-body floor: a write into a registered nested worktree -> allow' \
    'echo <(cp /tmp/src.txt "@WT@/notes.txt")'

# --- an unterminated body: bash rejects the input, and the view must not
# invent a statement from the rest of the text
ps_allow_main 'ps-body floor: an unterminated body leaves the text as it was -> allow' \
    'echo <(sort a'

# --- (e) a body is its own scope; the caller's words stay the caller's -----
# A `cd` inside the body never leaves it, and an argument after the
# substitution is still an argument of the outer command (never a command word).
ps_allow_wt 'ps-body (e1): cd inside the body does not move the caller write (worktree cwd)' \
    'cat <(cd "@MAIN@" && pwd) > snapshot.txt'
ps_allow_wt 'ps-body (e2): cd inside the body does not move a later mkdir (worktree cwd)' \
    'cat <(cd "@MAIN@" && pwd); mkdir reports'
ps_allow_wt 'ps-body (e3): outer words after the substitution are arguments, not a command (rg)' \
    "rg --ignore-file <(printf '%s\\n' vendor/) mkdir \"@MAIN@/README.md\""
ps_deny_names 'ps-body (e4) control: a write inside the body after a cd still denies' \
    'cat <(cd "@MAIN@" && cp /tmp/src.txt f.txt)' "$PS_MAIN/f.txt"
ps_deny_names 'ps-body (e5) control: the outer write after the substitution still denies' \
    'cat <(echo x) > "@MAIN@/out.txt"' "$PS_MAIN/out.txt"

ps_allow_wt 'a literal case argument in a filter leaves the search pattern attached to rg' \
    'rg --ignore-file <(grep case ignore-patterns) mkdir "@MAIN@/README.md"'
ps_allow_wt 'a literal case argument after cd leaves the outer redirection in the worktree' \
    'cat <(cd "@MAIN@" && printf "%s\n" case study) > snapshot.txt'
ps_allow_wt 'a case arm after cd leaves the outer redirection in the worktree' \
    'cat <(cd "@MAIN@" && case a in a) pwd;; esac) > snapshot.txt'
ps_allow_wt 'nested case statements and alternative patterns preserve the outer search arguments' \
    'rg --ignore-file <(case x in (a|x) case y in y) printf vendor/;; esac;; *) :;; esac) mkdir "@MAIN@/README.md"'
ps_allow_wt 'an esac argument in an arm preserves the case statement across arms' \
    'cat <(cd "@MAIN@" && case x in y) printf esac;; x) pwd;; esac) > snapshot.txt'
ps_allow_wt 'an assignment in a child leaves the caller variable available for redirection' \
    'D="@WT@"; cat <(D=/tmp; printf "%s\n" "$D") > "$D/vars.txt"'
ps_allow_wt 'an assignment in a child leaves the caller variable available for a later command' \
    'D="@WT@"; cat <(D=/tmp; pwd); mkdir "$D/reports"'
ps_allow_wt 'a sibling substitution inherits the caller variable' \
    'D="@WT@"; diff <(D=/tmp; pwd) <(mkdir "$D/reports")'

ps_allow_wt 'a multi-source copy keeps its worktree destination after a substitution' \
    'cp "@MAIN@/a" "@MAIN@/b" <(printf C) "@WT@/out/"'
ps_allow_wt 'a target-directory copy keeps its final process substitution source' \
    'cp -t "@WT@/out-t" "@MAIN@/a" <(printf C)'
ps_allow_wt 'a nested copy keeps its destination after two process substitution sources' \
    'cat <(cp "@MAIN@/a" "@MAIN@/b" <(printf C) <(printf D) "@WT@/out/")'
ps_deny_names 'a copy checks its explicit target directory with a final descriptor source' \
    'cp -t "@MAIN@/out-t" "@MAIN@/a" <(printf C)' "$PS_MAIN/out-t"
ps_deny_names 'a nested copy checks its positional destination after a descriptor source' \
    'cat <(cp "@WT@/a" <(printf C) "@MAIN@/out/")' "$PS_MAIN/out"
ps_allow_wt 'an option-like backup suffix leaves the explicit target directory in effect' \
    'cat <(cp -S -t --target-directory="@WT@/out" <(printf C) "@MAIN@/b")'
ps_allow_wt 'after the option terminator a target-directory flag is an ordinary source' \
    'cat <(cp "--" -t "@MAIN@/a" <(printf C) "@WT@/out/")'

rm -rf "$PS_MAIN"

echo ""
echo -e "${YELLOW}--- Span passes stay additive: the first scan is unchanged (#16913) ---${NC}"

# The inner view is an EXTRA text. Nothing here edits qsplit(), so a `;` /
# `|` / `&&` / newline OUTSIDE any process substitution keeps splitting, and
# an inner command that FOLLOWS an inner separator is still surfaced by the
# default cut exactly as before.
WT_KEEP=$(make_wt_repo)
assert_deny 'ps-body additive: a separator outside any substitution still splits (control)' \
    "echo x; cp /tmp/src.txt $WT_KEEP/defaults/hooks/f.sh" "$WT_KEEP"
assert_deny 'ps-body additive: an inner command after an inner separator is still seen (control)' \
    "echo <(echo x; cp /tmp/src.txt \"$WT_KEEP/defaults/hooks/f.sh\"; echo done)" "$WT_KEEP"
rm -rf "$WT_KEEP"

echo ""

# =========================================================================

print_summary
