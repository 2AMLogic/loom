#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — heredoc openers
# whose interpreter word carries a GLUED redirection operator (#17121).
#
# interpreter_opener_kind() names the interpreter a heredoc is fed to from the
# command word of each `;`/`&`/`|` segment of the opener line, split on
# whitespace. The shell ends a word at an unquoted `<` or `>` even when that
# operator is glued to the word in front of it, so the command word of
# `bash>&2 <<'EOF'`, `bash>x <<'EOF'`, `sh>/dev/null <<'EOF'` and
# `sudo>x bash <<'EOF'` is `bash`, `bash`, `sh` and `sudo`. Read whole, none
# of those tokens was a shell -- each resolved to an unknown but resolvable
# name -- so the quoted body was blanked as inert data and the
# worktree-write-confinement scan never saw a write inside it.
# _interp_basename() now ends the word at its first `<`/`>`, for the wrapper
# word and the interpreter word alike, and a word that starts with the
# operator is stepped over as a redirection.
#
# The confinement rows run from the cwd of a `.loom-managed` linked worktree
# and name the main checkout that owns it. Every deny row matches the REASON,
# not only the verdict: the deny of this tier, naming the main-checkout
# destination. The shell text is data throughout: the shared harness
# serializes each fixture to hook JSON, and nothing runs it.
#
# NOT HERE. Two rows of the issue's table, `cat <<'EOF' > >(bash>&2)` and
# `coproc bash>&2 <<'EOF'`, hide the interpreter behind a process substitution
# or the `coproc` reserved word before the glued operator does; the classifier
# resolves those shapes only with #17098, which owns them. A redirection that
# carries an IO number (`2>/dev/null bash <<'EOF'`) is stepped over by the same
# walk and now denies -- section (3b) pins that. What still hides the command
# word is a different set: the `;`/`&`/`|` segment split cuts `>|` and the `&`
# of `2>&1` in two (`>| out bash <<'EOF'`, `2>&1 bash <<'EOF'`, so the second
# segment's command word is `out` / `1`), and a `{var}>out` redirection.
# Section (3b) pins the first two as allows, so the boundary is fixed on both
# sides.
#
# Usage: ./tests/hooks/test-guard-destructive-glued-redirect-opener.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- Glued-redirection heredoc openers in the write-confinement tier (#17121) ---${NC}"
# =========================================================================

GLUE_REPO=$(make_wt_repo_linked)
GLUE_DIR="$GLUE_REPO/.loom/worktrees/issue-1"
GLUE_MAIN_FILE="$GLUE_REPO/b"
GLUE_MAIN_FILE_RE=$(printf '%s' "$GLUE_MAIN_FILE" | sed 's/[][\.*^$+?(){}|/]/\\&/g')
GLUE_WT_FILE="$GLUE_DIR/b"

# A write inside the body, confined: the deny of this tier, by name -- the
# reason names the main-checkout destination AND the tier.
deny_confined() { # <description> <command>
    assert_deny_reason_matches "$1" "$2" "Bash-tool write to '$GLUE_MAIN_FILE_RE'.*worktree-isolation bypass" "$GLUE_DIR"
}

# -------------------------------------------------------------------------
# Control: the direct shell-fed heredoc (#5351) denies from the same cwd.
deny_confined "write-confinement (#17121 control): a write inside a direct 'bash <<EOF ... EOF' body into the main checkout denies" \
    "bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

# -------------------------------------------------------------------------
# (1) THE ISSUE'S TABLE. The operator glued to the interpreter's own word,
#     and to a shell in pipe position.
deny_confined "write-confinement (#17121): a write inside a 'bash>&2 <<EOF ... EOF' body into the main checkout denies" \
    "bash>&2 <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): a write inside a 'bash>x <<EOF ... EOF' body into the main checkout denies (operator glued to a file target)" \
    "bash>x <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): a write inside a 'sh>/dev/null <<EOF ... EOF' body into the main checkout denies (the text after the last '/' is the target, not the word)" \
    "sh>/dev/null <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): a write inside a body piped to 'bash>&2' ('cat <<EOF | bash>&2') denies" \
    "cat <<'EOF' | bash>&2
cp /tmp/a $GLUE_MAIN_FILE
EOF"

# The spaced forms of the same redirections keep their verdict.
deny_confined "write-confinement (#17121 control): 'bash 2>&1 <<EOF ... EOF' (spaced) still denies" \
    "bash 2>&1 <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121 control): 'bash 2>/dev/null <<EOF ... EOF' (spaced) still denies" \
    "bash 2>/dev/null <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

# -------------------------------------------------------------------------
# (2) THE SAME WORD RULE, other openers. Each was masked as inert before the
#     cut, for the reason the table rows were.
deny_confined "write-confinement (#17121): 'bash<<EOF ... EOF' (heredoc operator glued to the word) denies" \
    "bash<<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): '/bin/bash>&2 <<EOF ... EOF' denies (path-qualified word, #5205)" \
    "/bin/bash>&2 <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): '\"bash\">x <<EOF ... EOF' denies (quoted word, #5226)" \
    "\"bash\">x <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): '\\\\bash>x <<EOF ... EOF' denies (backslash-escaped word, #5226)" \
    "\\bash>x <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): 'sudo>x bash <<EOF ... EOF' denies (operator glued to the WRAPPER word)" \
    "sudo>x bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): 'env>x bash <<EOF ... EOF' denies (operator glued to the wrapper word)" \
    "env>x bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): 'cat <<EOF | sudo>x bash' denies (glued wrapper in pipe position)" \
    "cat <<'EOF' | sudo>x bash
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): 'cat <<EOF | sh>/dev/null' denies (glued word in pipe position)" \
    "cat <<'EOF' | sh>/dev/null
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): 'time bash>&2 <<EOF ... EOF' denies (spaced wrapper, glued interpreter)" \
    "time bash>&2 <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): 'timeout 5 bash>&2 <<EOF ... EOF' denies (wrapper with its operand)" \
    "timeout 5 bash>&2 <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): 'LC_ALL=C bash>&2 <<EOF ... EOF' denies (assignment prefix)" \
    "LC_ALL=C bash>&2 <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): 'exec bash>&2 <<EOF ... EOF' denies" \
    "exec bash>&2 <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): 'bash>&2 <<EOF ... EOF' with an UNQUOTED delimiter still denies" \
    "bash>&2 <<EOF
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): an inert command before 'bash>&2 <<EOF' still denies" \
    "true; bash>&2 <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

# -------------------------------------------------------------------------
# (3) A REDIRECTION AHEAD OF THE COMMAND WORD IS STEPPED OVER. A word that
#     starts with the operator is a redirection, not a command word, so the
#     walk resolves the word after it: bash reads the body in each of the
#     three deny rows. Failing closed on that empty word was the first
#     design and was rejected -- it denies the capture `R=$(cat <<'EOF' ...)`,
#     whose assignment strip leaves the heredoc operator itself in
#     command-word position (#8156) -- and the three allow rows pin what
#     stepping over it must preserve.
deny_confined "write-confinement (#17121): '>x bash <<EOF ... EOF' (a redirection ahead of the command word) denies" \
    ">x bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): '<<EOF bash' (the heredoc operator written ahead of the command word) denies" \
    "<<'EOF' bash
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): '>x \$SHELL <<EOF ... EOF' denies (the word after the redirection is unresolvable)" \
    ">x \$SHELL <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

assert_allow "write-confinement (#17121 inert): '>x cat <<EOF ... EOF' stays data -> allow (a redirection ahead of the word does not make a sink an interpreter)" \
    ">x cat <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121/#8156): a 'NAME=\$(cat <<EOF ... EOF)' capture stays data -> allow (the heredoc operator lands in command-word position, and is stepped over)" \
    "R=\$(cat <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF
)
echo done" "$GLUE_DIR"

assert_allow "write-confinement (#17121 inert): 'exec >/dev/null; cat <<EOF ... EOF' stays data -> allow (a bare redirection after a wrapper is stepped over)" \
    "exec >/dev/null; cat <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

# The same step between a wrapper and the interpreter it runs.
deny_confined "write-confinement (#17121): 'sudo >x bash <<EOF ... EOF' denies (a redirection between the wrapper and the interpreter)" \
    "sudo >x bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): 'timeout 5 >out bash <<EOF ... EOF' denies (a redirection after the wrapper's operand)" \
    "timeout 5 >out bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

# -------------------------------------------------------------------------
# (3b) AN IO-NUMBERED REDIRECTION IS STEPPED OVER TOO. `_is_redir()` matches
#      `^[0-9]*[<>]`, so `2>/dev/null bash <<'EOF'` resolves to `bash` and its
#      body is scanned: bash runs the body in each row below. Pinned so a later
#      refactor of the walk cannot revert the widening silently (judge, #17145).
deny_confined "write-confinement (#17121): '2>/dev/null bash <<EOF ... EOF' (IO-numbered redirection ahead of the command word) denies" \
    "2>/dev/null bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): '2>x sudo bash <<EOF ... EOF' (IO-numbered redirection ahead of a wrapper) denies" \
    "2>x sudo bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): '> out bash <<EOF ... EOF' (spaced redirection ahead of the shell) denies" \
    "> out bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): 'cat <<EOF | 2>/dev/null bash' (IO-numbered redirection in pipe position) denies" \
    "cat <<'EOF' | 2>/dev/null bash
cp /tmp/a $GLUE_MAIN_FILE
EOF"

# The shapes that still allow, for reasons outside this cut: the segment split
# cuts the word in two before the walk sees it. Pinned as the other side of
# the boundary; a change that closes them should flip these rows deliberately.
assert_allow "write-confinement (#17121 known gap): '>| out bash <<EOF' still allows (the segment split cuts '>|', the command word reads 'out')" \
    ">| out bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121 known gap): '2>&1 bash <<EOF' still allows (the segment split cuts the '&' of '2>&1', the command word reads '1')" \
    "2>&1 bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

# -------------------------------------------------------------------------
# (4) INERT TWINS. The operator glued to the word does not make an ordinary
#     sink an interpreter: the same write line stays data.
assert_allow "write-confinement (#17121 inert): the same write line inside a 'cat <<EOF ... EOF' body stays data -> allow" \
    "cat <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121 inert): 'cat>/tmp/file <<EOF ... EOF' (operator glued to the sink's own word) stays data -> allow" \
    "cat>/tmp/loom-test-$$-glue1.txt <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121 inert): 'cat <<EOF | tee>/tmp/file' (glued word on an inert pipe stage) stays data -> allow" \
    "cat <<'EOF' | tee>/tmp/loom-test-$$-glue2.log
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121 inert): 'echo bash>x <<EOF ... EOF' stays data -> allow (the shell name is an ARGUMENT, not the command word)" \
    "echo bash>x <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

# The cut reads the command word, never the redirect target. Before it, the
# basename of `cat>/tmp/bash` -- the text after the last `/` -- read `bash`,
# and this inert body was denied by accident.
assert_allow "write-confinement (#17121 inert): 'cat>/tmp/bash <<EOF ... EOF' stays data -> allow (the shell name is the redirect TARGET, not the command word)" \
    "cat>/tmp/bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

# The deny is about the destination: the same opener with a write inside the
# acting worktree allows, as the direct control does.
assert_allow "write-confinement (#17121): 'bash>&2 <<EOF ... EOF' body write INSIDE the managed worktree allows" \
    "bash>&2 <<'EOF'
cp /tmp/a $GLUE_WT_FILE
EOF" "$GLUE_DIR"

# -------------------------------------------------------------------------
# (4b) LITERAL angle brackets in a command word are not operators. Only an
#      unquoted, unescaped `<`/`>` ends the word, so these basenames survive
#      and a non-shell executable stays inert data (judge finding 1, #17145).
assert_allow "write-confinement (#17121): '\"reports>archive\"/reader <<EOF' (quoted '>' in a directory) keeps basename 'reader' -> allow" \
    "\"reports>archive\"/reader <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121): ''reports<archive'/reader <<EOF' (single-quoted '<' in a directory) keeps basename 'reader' -> allow" \
    "'reports<archive'/reader <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121): 'reports\\>archive/reader <<EOF' (escaped '>' in a directory) keeps basename 'reader' -> allow" \
    "reports\\>archive/reader <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121): '\"bash>report\" <<EOF' (a quoted '>' makes it an ordinary executable name, not bash) -> allow" \
    "\"bash>report\" <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

deny_confined "write-confinement (#17121): '\"bash\">x <<EOF' (a real operator after the closing quote) still denies" \
    "\"bash\">x <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

# -------------------------------------------------------------------------
# (4c) A standalone redirect consumes its operand: spacing preserves the
#      verdict (judge finding 2, #17145). `> bash cat` runs cat, writing a
#      file named bash, exactly as `>bash cat` does.
assert_allow "write-confinement (#17121): '> bash cat <<EOF' (spaced operand is a file name, command is cat) -> allow" \
    "> bash cat <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121): '>bash cat <<EOF' (glued twin of the spaced form) -> allow" \
    ">bash cat <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121): 'cat &> bash <<EOF' (spaced operand after the command) -> allow" \
    "cat &> bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121): 'sudo > x cat <<EOF' (spaced redirect after a wrapper) -> allow" \
    "sudo > bash cat <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

deny_confined "write-confinement (#17121): '> x bash <<EOF' (operand consumed, the next word is the shell) denies" \
    "> x bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): 'sudo > x bash <<EOF' (spaced redirect after a wrapper, then the shell) denies" \
    "sudo > x bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

# (4d) A quoted/escaped operand with a blank is ONE word (judge finding, #17145):
#      `> "notes bash" cat` writes a file named `notes bash`; the command is cat.
assert_allow "write-confinement (#17121): '> \"notes bash\" cat <<EOF' (spaced quoted operand) -> allow" \
    "> \"notes bash\" cat <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121): '>\"notes bash\" cat <<EOF' (attached quoted operand) -> allow" \
    ">\"notes bash\" cat <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121): 'env > \"notes bash\" cat <<EOF' (wrapper path) -> allow" \
    "env > \"notes bash\" cat <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121): '> notes\\ bash cat <<EOF' (escaped blank) -> allow" \
    "> notes\\ bash cat <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

deny_confined "write-confinement (#17121): '> \"notes x\" bash <<EOF' (quoted operand consumed, then the shell) denies" \
    "> \"notes x\" bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): 'env >\"notes x\" bash <<EOF' (wrapper, attached, then the shell) denies" \
    "env >\"notes x\" bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

# (4e) A wrapper's own glued operator, and an escaped blank followed by a
#      second blank (judge findings, #17145). `env> bash cat` runs cat and
#      writes a file named bash; `> log\\  grep bash` is the file `log ` then
#      the command grep, whose pattern is bash.
assert_allow "write-confinement (#17121): 'env> bash cat <<EOF' (glued operator on a wrapper, spaced operand) -> allow" \
    "env> bash cat <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121): 'command env> bash cat <<EOF' (two wrappers) -> allow" \
    "command env> bash cat <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121): 'env>bash cat <<EOF' (glued operand) -> allow" \
    "env>bash cat <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121): '> log\\  grep bash <<EOF' (escaped blank, then a second blank ends the word) -> allow" \
    "> log\\  grep bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121): '>log\\  grep bash <<EOF' (attached) -> allow" \
    ">log\\  grep bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121): 'env > log\\  grep bash <<EOF' (wrapper path) -> allow" \
    "env > log\\  grep bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

assert_allow "write-confinement (#17121): '> \"log \" grep bash <<EOF' (quoted equivalent) -> allow" \
    "> \"log \"  grep bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF" "$GLUE_DIR"

deny_confined "write-confinement (#17121): 'env> x bash <<EOF' (wrapper operand consumed, then the shell) denies" \
    "env> x bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): 'env>\"a b\" bash <<EOF' (glued quoted operand, then the shell) denies" \
    "env>\"a b\" bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

deny_confined "write-confinement (#17121): '> log\\ bash <<EOF' (single escaped blank stays in the word, then the shell) denies" \
    "> log\\ x bash <<'EOF'
cp /tmp/a $GLUE_MAIN_FILE
EOF"

# -------------------------------------------------------------------------
# (5) A STRUCTURED interpreter's word is cut the same way. `python3>/dev/null`
#     read as `null` before -- an ordinary inert sink -- so its body skipped
#     the write-marker check (#16442) altogether. It is `python3` now, and a
#     body that opens a file for writing is judged as that check judges
#     `python3 - <<EOF`: against the cwd, so it denies from the main
#     checkout and a comparison-only body still allows from the worktree
#     (#6353).
assert_deny_reason_matches "write-confinement (#17121/#16442): 'python3>/dev/null <<EOF ... EOF' with a file-writing body denies from the main checkout (the word is python3, so the write-marker check applies)" \
    "python3>/dev/null <<'EOF'
with open('/tmp/loom-test-$$-glue4.txt', 'w') as f:
    f.write('x')
EOF" 'interpreter heredoc .*performs a file write' "$GLUE_REPO"

assert_allow "write-confinement (#17121/#6353): 'python3>/dev/null <<EOF ... EOF' with a '>' comparison and no write allows from the worktree cwd" \
    "python3>/dev/null <<'EOF'
if len(a) > 20:
    print(\"many\")
EOF" "$GLUE_DIR"

rm -rf "$GLUE_REPO"

# -------------------------------------------------------------------------
# The catastrophic tier reads the same answer. Its gh-api-rawfield check
# (#5198) blanks an inert heredoc body before looking for the live
# `gh api ... -f body=@path` invocation (#4523/#4601/#4685), and leaves an
# interpreter-fed one visible -- so a shell-fed body opened with a glued
# operator must keep denying exactly as `bash <<EOF` does there.
echo -e "${YELLOW}--- Same classifier, catastrophic tier (#5198) ---${NC}"

GLUE_PHRASE='gh api repos/o/r/issues/123/comments -f body=@/tmp/review.md'

# The deny of that check, by name. (The pattern cannot begin with `-f`:
# grep would read that as one of its own options.)
deny_rawfield() { # <description> <command>
    assert_deny_reason_matches "$1" "$2" 'gh api .*raw-field body=@<path>'
}

deny_rawfield "catastrophic (#17121/#5198 control): a live gh api -f body=@path invocation wrapped in 'bash <<EOF ... EOF' denies" \
    "bash <<'EOF'
$GLUE_PHRASE
EOF"

deny_rawfield "catastrophic (#17121/#5198): a live gh api -f body=@path invocation wrapped in 'bash>&2 <<EOF ... EOF' denies" \
    "bash>&2 <<'EOF'
$GLUE_PHRASE
EOF"

deny_rawfield "catastrophic (#17121/#5198): the invocation wrapped in 'bash>x <<EOF ... EOF' denies" \
    "bash>x <<'EOF'
$GLUE_PHRASE
EOF"

deny_rawfield "catastrophic (#17121/#5198): the invocation wrapped in 'sh>/dev/null <<EOF ... EOF' denies" \
    "sh>/dev/null <<'EOF'
$GLUE_PHRASE
EOF"

deny_rawfield "catastrophic (#17121/#5198): the invocation wrapped in 'cat <<EOF | bash>&2' denies" \
    "cat <<'EOF' | bash>&2
$GLUE_PHRASE
EOF"

deny_rawfield "catastrophic (#17121/#5198): the invocation wrapped in 'sudo>x bash <<EOF ... EOF' denies" \
    "sudo>x bash <<'EOF'
$GLUE_PHRASE
EOF"

# Inert twins: the same phrase as data in a body nobody executes.
assert_allow "catastrophic (#17121/#5198 inert): the phrase quoted inside a 'cat>/tmp/file <<EOF ... EOF' body stays allowed" \
    "cat>/tmp/loom-test-$$-glue3.txt <<'EOF'
$GLUE_PHRASE
EOF"

assert_allow "catastrophic (#17121/#5198 inert): the phrase quoted inside a 'cat>/tmp/bash <<EOF ... EOF' body stays allowed (the shell name is the redirect target)" \
    "cat>/tmp/bash <<'EOF'
$GLUE_PHRASE
EOF"

echo ""

# =========================================================================

print_summary
