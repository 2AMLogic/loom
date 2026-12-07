#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — heredoc openers
# whose body reaches a shell through a coprocess or an output process
# substitution (#17098).
#
# interpreter_opener_kind() names the interpreter fed by a heredoc from the
# command word of each `;`/`&`/`|` segment of the opener line. Two shell-fed
# shapes kept that word from being the interpreter:
#
#   coproc bash <<'EOF'        -- the command word read as `coproc`
#   cat <<'EOF' > >(bash)      -- the command word read as `cat`; the shell
#                                 that consumes the body sits inside the
#                                 `>(...)` process-substitution operand
#
# Both answered "not interpreter-fed", so mask_heredoc_bodies_selective()
# blanked the quoted body as inert data and the worktree-write-confinement
# scan never saw a write inside it. A Judge review of PR #17091 measured the
# same verdict on the merge base and the PR head, so the two shapes are filed
# here, apart from the grouping-punctuation fix.
#
# The confinement rows run from the cwd of a `.loom-managed` linked worktree
# and name the main checkout that owns it. The last block covers the
# catastrophic tier, which blanks inert bodies through the same classifier
# and reads the RAW command -- so it is there that the quoting constructs of
# an opener line (comments, ANSI-C words, backtick substitutions, a `$(...)`
# inside double quotes) are observable; the ask-tier copy the confinement
# scan reads has already been through the comment stripper and the literal
# masking, which do not model them. The operand ends where bash ends it, so
# the rows carry the constructs that can hide its `)`.
#
# Every deny row matches the REASON, not only the verdict: a line carrying an
# unterminated quote can be denied by some other check, which would hide a
# classifier that had stopped answering "shell". The shell text is data
# throughout: the shared harness serializes each fixture to hook JSON, and
# nothing runs it.
#
# Grouping punctuation (`coproc NAME { bash; }`, #17067), other reserved-word
# and function headers (#17090) and consumers after the delimiter line
# (#17061) are separate issues with their own acceptance cases.
#
# Usage: ./tests/hooks/test-guard-destructive-coproc-procsub-opener.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- Coprocess / process-substitution heredoc openers in the write-confinement tier (#17098) ---${NC}"
# =========================================================================

CPROC_REPO=$(make_wt_repo_linked)
CPROC_DIR="$CPROC_REPO/.loom/worktrees/issue-1"
CPROC_MAIN_FILE="$CPROC_REPO/b"
CPROC_MAIN_FILE_RE=$(printf '%s' "$CPROC_MAIN_FILE" | sed 's/[][\.*^$+?(){}|/]/\\&/g')
CPROC_WT_FILE="$CPROC_DIR/b"

# A write inside the body, confined: the deny of this tier, by name.
deny_confined() { # <description> <command>
    assert_deny_reason_matches "$1" "$2" 'worktree-isolation bypass' "$CPROC_DIR"
}

# -------------------------------------------------------------------------
# Control: the direct shell-fed heredoc (#5351) denies from the same cwd.
deny_confined "write-confinement (#17098 control): a write inside a direct 'bash <<EOF ... EOF' body into the main checkout denies" \
    "bash <<'EOF'
cp /tmp/a $CPROC_MAIN_FILE
EOF"

# -------------------------------------------------------------------------
# (1) COPROCESS OPENER. `coproc bash <<'EOF'` runs bash as a coprocess with
#     the heredoc as its stdin, so the body is shell code exactly as in the
#     control above.
deny_confined "write-confinement (#17098): a write inside a 'coproc bash <<EOF ... EOF' body into the main checkout denies" \
    "coproc bash <<'EOF'
cp /tmp/a $CPROC_MAIN_FILE
EOF"

assert_deny_reason_matches "write-confinement (#17098): the 'coproc bash <<EOF' deny names the main-checkout destination" \
    "coproc bash <<'EOF'
cp /tmp/a $CPROC_MAIN_FILE
EOF" "Bash-tool write to '$CPROC_MAIN_FILE_RE'" "$CPROC_DIR"

deny_confined "write-confinement (#17098): 'coproc sh -s <<EOF ... EOF' body write into the main checkout denies" \
    "coproc sh -s <<'EOF'
cp /tmp/a $CPROC_MAIN_FILE
EOF"

deny_confined "write-confinement (#17098): 'coproc sudo bash <<EOF ... EOF' body write into the main checkout denies (wrapper still stripped)" \
    "coproc sudo bash <<'EOF'
cp /tmp/a $CPROC_MAIN_FILE
EOF"

deny_confined "write-confinement (#17098): 'coproc bash <<EOF ... EOF' with an UNQUOTED delimiter still denies" \
    "coproc bash <<EOF
cp /tmp/a $CPROC_MAIN_FILE
EOF"

deny_confined "write-confinement (#17098): an inert command before 'coproc bash <<EOF' still denies" \
    "true; coproc bash <<'EOF'
cp /tmp/a $CPROC_MAIN_FILE
EOF"

# The word is skipped behind a wrapper too: `time` prefixes a pipeline, and
# the coprocess is that pipeline.
deny_confined "write-confinement (#17098): 'time coproc bash <<EOF ... EOF' denies (skipped behind a wrapper)" \
    "time coproc bash <<'EOF'
cp /tmp/a $CPROC_MAIN_FILE
EOF"

# The word after `coproc` is a NAME only where bash allows one: in front of
# a compound command. `coproc cat <<EOF` is cat run as a coprocess (`cat` is
# the command word), so the same body line is data.
assert_allow "write-confinement (#17098 inert): the same write line inside a 'coproc cat <<EOF ... EOF' body stays data -> allow" \
    "coproc cat <<'EOF'
cp /tmp/a $CPROC_MAIN_FILE
EOF" "$CPROC_DIR"

# The reserved word, bare: bash runs a QUOTED "coproc" as a command lookup,
# so nothing consumes the body as code.
assert_allow "write-confinement (#17098 inert): a QUOTED \"coproc\" is a command lookup, not the reserved word -> allow" \
    "\"coproc\" bash <<'EOF'
cp /tmp/a $CPROC_MAIN_FILE
EOF" "$CPROC_DIR"

# The deny is about the destination: the same opener with a write inside the
# acting worktree allows, as the direct control does.
assert_allow "write-confinement (#17098): 'coproc bash <<EOF ... EOF' body write INSIDE the managed worktree allows" \
    "coproc bash <<'EOF'
cp /tmp/a $CPROC_WT_FILE
EOF" "$CPROC_DIR"

# -------------------------------------------------------------------------
# (2) OUTPUT PROCESS SUBSTITUTION. `cat <<'EOF' > >(bash)` hands the body to
#     cat and cat's stdout to bash's stdin, so the body is shell code.
deny_confined "write-confinement (#17098): a write inside a 'cat <<EOF > >(bash) ... EOF' body into the main checkout denies" \
    "cat <<'EOF' > >(bash)
cp /tmp/a $CPROC_MAIN_FILE
EOF"

assert_deny_reason_matches "write-confinement (#17098): the 'cat <<EOF > >(bash)' deny names the main-checkout destination" \
    "cat <<'EOF' > >(bash)
cp /tmp/a $CPROC_MAIN_FILE
EOF" "Bash-tool write to '$CPROC_MAIN_FILE_RE'" "$CPROC_DIR"

deny_confined "write-confinement (#17098): redirect-before-heredoc order ('cat > >(bash) <<EOF') denies" \
    "cat > >(bash) <<'EOF'
cp /tmp/a $CPROC_MAIN_FILE
EOF"

deny_confined "write-confinement (#17098): 'cat <<EOF | tee >(bash)' denies (the operand sits in a later segment)" \
    "cat <<'EOF' | tee >(bash)
cp /tmp/a $CPROC_MAIN_FILE
EOF"

deny_confined "write-confinement (#17098): 'cat <<EOF > >(sudo bash)' denies (wrapper inside the operand)" \
    "cat <<'EOF' > >(sudo bash)
cp /tmp/a $CPROC_MAIN_FILE
EOF"

deny_confined "write-confinement (#17098): 'cat <<EOF > >(tee /dev/null | bash)' denies (the shell is behind a pipe INSIDE the operand)" \
    "cat <<'EOF' > >(tee /dev/null | bash)
cp /tmp/a $CPROC_MAIN_FILE
EOF"

deny_confined "write-confinement (#17098): 'cat <<EOF > >(bash -s)' denies" \
    "cat <<'EOF' > >(bash -s)
cp /tmp/a $CPROC_MAIN_FILE
EOF"

deny_confined "write-confinement (#17098): 'cat <<EOF > >(bash)' with an UNQUOTED delimiter still denies" \
    "cat <<EOF > >(bash)
cp /tmp/a $CPROC_MAIN_FILE
EOF"

deny_confined "write-confinement (#17098): an inert command before 'cat <<EOF > >(bash)' still denies" \
    "true; cat <<'EOF' > >(bash)
cp /tmp/a $CPROC_MAIN_FILE
EOF"

# Fail closed: a command word the guard cannot resolve inside the operand.
deny_confined "write-confinement (#17098): 'cat <<EOF > >(\$SHELL)' denies (unresolvable word inside the operand)" \
    "cat <<'EOF' > >(\$SHELL)
cp /tmp/a $CPROC_MAIN_FILE
EOF"

# The operand ends where bash ends it, not at the first `)`: a paren inside a
# \${...} expansion, inside a backtick substitution or inside a double-quoted
# word is text, and the `| bash` behind it still reads the body.
deny_confined "write-confinement (#17098): 'cat <<EOF > >(cat - \${v:-)} | bash)' denies (a paren inside \${...} does not close the operand)" \
    "cat <<'EOF' > >(cat - \${v:-)} | bash)
cp /tmp/a $CPROC_MAIN_FILE
EOF"

deny_confined "write-confinement (#17098): 'cat <<EOF > >(cat - \`echo a)\` | bash)' denies (a backtick substitution holding a paren does not close the operand)" \
    "cat <<'EOF' > >(cat - \`echo a)\` | bash)
cp /tmp/a $CPROC_MAIN_FILE
EOF"

deny_confined "write-confinement (#17098): 'cat <<EOF > >(cat - \"a)b\" | bash)' denies (a paren inside a double-quoted word does not close the operand)" \
    "cat <<'EOF' > >(cat - \"a)b\" | bash)
cp /tmp/a $CPROC_MAIN_FILE
EOF"

deny_confined "write-confinement (#17098): 'cat <<EOF > >(cat - \"a\\\"b\" | bash)' denies (an escaped double quote does not close the double-quoted word)" \
    "cat <<'EOF' > >(cat - \"a\\\"b\" | bash)
cp /tmp/a $CPROC_MAIN_FILE
EOF"

deny_confined "write-confinement (#17098): 'cat <<EOF > >(cat - a\\\"b | bash)' denies (an escaped double quote OUTSIDE quotes opens no span)" \
    "cat <<'EOF' > >(cat - a\\\"b | bash)
cp /tmp/a $CPROC_MAIN_FILE
EOF"

# Inert twins: the operand resolves to an ordinary sink, so nothing reads
# the body as code and the same write line stays data.
assert_allow "write-confinement (#17098 inert): the same write line inside a 'cat <<EOF > >(cat) ... EOF' body stays data -> allow" \
    "cat <<'EOF' > >(cat)
cp /tmp/a $CPROC_MAIN_FILE
EOF" "$CPROC_DIR"

# Nested operand: an operand that itself holds a process substitution must not
# clobber the walker's end offset (_PAREN_END is global; the recursive
# interpreter_opener_kind() call rewrites it). Hang guard first: the guard has
# to RETURN, so it runs under a timeout and a hang counts as a failure.
TOTAL=$((TOTAL + 1))
NEST_RC=0
make_input "cat <<EOF > >(tee >(cat))
hello
EOF" "$CPROC_DIR" | timeout 20 "$GUARD" >/dev/null 2>&1 || NEST_RC=$?
if [[ $NEST_RC -ne 124 ]]; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: nested operand 'cat <<EOF > >(tee >(cat))' returns (no hang)"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: nested operand 'cat <<EOF > >(tee >(cat))' hung (timeout rc=124)"
fi

assert_allow "write-confinement (#17098 inert): nested operand 'cat <<EOF > >(tee >(cat))' body stays data -> allow" \
    "cat <<'EOF' > >(tee >(cat))
cp /tmp/a $CPROC_MAIN_FILE
EOF" "$CPROC_DIR"

deny_confined "write-confinement (#17098): 'cat <<EOF > >(tee >(cat)) > >(bash)' denies (a nested operand does not hide the later shell)" \
    "cat <<'EOF' > >(tee >(cat)) > >(bash)
cp /tmp/a $CPROC_MAIN_FILE
EOF"

assert_allow "write-confinement (#17098 inert): 'cat <<EOF | tee >(cat)' body stays data -> allow" \
    "cat <<'EOF' | tee >(cat)
cp /tmp/a $CPROC_MAIN_FILE
EOF" "$CPROC_DIR"

assert_allow "write-confinement (#17098 inert): 'cat <<EOF > >(tee /dev/null | cat)' body stays data -> allow" \
    "cat <<'EOF' > >(tee /dev/null | cat)
cp /tmp/a $CPROC_MAIN_FILE
EOF" "$CPROC_DIR"

# A quoted or commented mention of the operator is text, not an operand.
assert_allow "write-confinement (#17098 inert): '>(bash)' inside a double-quoted argument does not mark the opener shell-fed" \
    "echo \"run: cat > >(bash)\" <<'EOF'
cp /tmp/a $CPROC_MAIN_FILE
EOF" "$CPROC_DIR"

assert_allow "write-confinement (#17098 inert): '>(bash)' inside a single-quoted argument does not mark the opener shell-fed" \
    "grep '>(bash)' notes.md <<'EOF'
cp /tmp/a $CPROC_MAIN_FILE
EOF" "$CPROC_DIR"

assert_allow "write-confinement (#17098 inert): '>(bash)' inside a double-quoted argument with an escaped quote does not mark the opener shell-fed" \
    "echo \"run: cat > >(bash) \\\"now\\\"\" <<'EOF'
cp /tmp/a $CPROC_MAIN_FILE
EOF" "$CPROC_DIR"

assert_allow "write-confinement (#17098 inert): '>(bash)' after a comment word on the opener line does not mark the opener shell-fed" \
    "cat <<'EOF' # never run: cat <<'EOF2' > >(bash)
cp /tmp/a $CPROC_MAIN_FILE
EOF" "$CPROC_DIR"

# The redirect byte must not itself be glued to another one: `&<(bash)` is
# the NEXT command after a backgrounded opener (bash there reads the stdin
# of the shell, not the heredoc), not an operand of the opener.
assert_allow "write-confinement (#17098 inert): '&<(bash)' after the opener is its own command, not an operand -> allow" \
    "cat <<'EOF' &<(bash)
cp /tmp/a $CPROC_MAIN_FILE
EOF" "$CPROC_DIR"

assert_allow "write-confinement (#17098): 'cat <<EOF > >(bash)' body write INSIDE the managed worktree allows" \
    "cat <<'EOF' > >(bash)
cp /tmp/a $CPROC_WT_FILE
EOF" "$CPROC_DIR"

rm -rf "$CPROC_REPO"

# -------------------------------------------------------------------------
# The catastrophic tier reads the same answer. Its gh-api-rawfield check
# (#5198) blanks an inert heredoc body before looking for the live
# `gh api ... -f body=@path` invocation (#4523/#4601/#4685), and leaves an
# interpreter-fed one visible -- so a shell-fed body opened by either shape
# must keep denying exactly as `bash <<EOF` does there.
echo -e "${YELLOW}--- Same classifier, catastrophic tier (#5198) ---${NC}"

CPROC_PHRASE='gh api repos/o/r/issues/123/comments -f body=@/tmp/review.md'

# The deny of that check, by name. (The pattern cannot begin with `-f`:
# grep would read that as one of its own options.)
deny_rawfield() { # <description> <command>
    assert_deny_reason_matches "$1" "$2" 'gh api .*raw-field body=@<path>'
}

deny_rawfield "catastrophic (#17098/#5198): a live gh api -f body=@path invocation wrapped in 'coproc bash <<EOF ... EOF' denies" \
    "coproc bash <<'EOF'
$CPROC_PHRASE
EOF"

deny_rawfield "catastrophic (#17098/#5198): a live gh api -f body=@path invocation wrapped in 'cat <<EOF > >(bash) ... EOF' denies" \
    "cat <<'EOF' > >(bash)
$CPROC_PHRASE
EOF"

# Inert twins: the same phrase as data in a body nobody executes.
assert_allow "catastrophic (#17098/#5198 inert): the phrase quoted inside a 'coproc cat <<EOF ... EOF' body stays allowed" \
    "coproc cat <<'EOF'
$CPROC_PHRASE
EOF"

assert_allow "catastrophic (#17098/#5198 inert): the phrase quoted inside a 'cat <<EOF > >(cat) ... EOF' body stays allowed" \
    "cat <<'EOF' > >(cat)
$CPROC_PHRASE
EOF"

# An operator that bash reads as a COMMENT is not an operand. This tier
# scans the raw command, so only here does the opener line still carry the
# comment the ask-tier copy has already stripped.
assert_allow "catastrophic (#17098/#5198 inert): '>(bash)' after a comment word on the opener line stays allowed" \
    "cat <<'EOF' # never run: cat <<'EOF2' > >(bash)
$CPROC_PHRASE
EOF"

# A quoted "coproc" is a command lookup, not the reserved word: bash finds
# no such command and the body is never read as code.
assert_allow "catastrophic (#17098/#5198 inert): a live-looking phrase inside a QUOTED \"coproc\" bash <<EOF body stays allowed" \
    "\"coproc\" bash <<'EOF'
$CPROC_PHRASE
EOF"

# An operator inside a double-quoted \$(...) belongs to that substitution,
# which never reads the heredoc body.
assert_allow "catastrophic (#17098/#5198 inert): an operator INSIDE a double-quoted \$(...) belongs to that substitution, not the opener -> allows" \
    "cat <<'EOF' \"\$(echo x > >(bash))\"
$CPROC_PHRASE
EOF"

# --- the quote state ahead of the operator is bash's own -------------------

# In an ANSI-C quoted word (\$'...') a backslash escapes the quote, so the
# span closes where bash closes it and the operator behind it is live.
deny_rawfield "catastrophic (#17098): an ANSI-C quoted word (\$'a\\'b') before '>(bash)' does not hide the operator" \
    "cat - \$'a\\'b' <<'EOF' > >(bash)
$CPROC_PHRASE
EOF"

# A backslash-escaped double quote opens no span: bash reads a\"b as one
# word, and the operator behind it is live.
deny_rawfield "catastrophic (#17098): an escaped double quote (a\\\"b) before '>(bash)' does not open a quoted span" \
    "cat - a\\\"b <<'EOF' > >(bash)
$CPROC_PHRASE
EOF"

# A backtick substitution is opaque: a `#` inside it is not a comment on the
# opener line, and the operator behind it is live.
deny_rawfield "catastrophic (#17098): a # inside a backtick substitution before '>(bash)' is not a comment" \
    "cat <<'EOF' \`echo #\` > >(bash)
$CPROC_PHRASE
EOF"

# Inside double quotes a \$(...) is skipped whole, and so is a backtick
# substitution: each can carry quotes of its own, and the double-quoted word
# closes where bash closes it.
deny_rawfield "catastrophic (#17098): a single quote nested inside \"\$(...)\" does not leave the operator quoted" \
    "cat - \"\$(echo 'a\"b')\" > >(bash) <<'EOF'
$CPROC_PHRASE
EOF"

deny_rawfield "catastrophic (#17098): a double quote inside a backtick substitution inside a double-quoted word does not leave the operator quoted" \
    "cat - \"\`echo 'a\"b'\`\" > >(bash) <<'EOF'
$CPROC_PHRASE
EOF"

# --- the same rules inside the operand ------------------------------------

# Its `)` is the one bash pairs with the opening paren, so a paren hidden
# behind an ANSI-C quoted word, a backtick substitution or a double-quoted
# \$(...) does not end it.
deny_rawfield "catastrophic (#17098): an ANSI-C quoted word holding a paren inside '>(cat - ... | bash)' does not close the operand" \
    "cat <<'EOF' > >(cat - \$'a\\'b)' | bash)
$CPROC_PHRASE
EOF"

deny_rawfield "catastrophic (#17098): a double quote nested inside \"\$(...)\" inside the operand does not close the operand" \
    "cat <<'EOF' > >(cat - \"\$(echo 'a\"b')\" | bash)
$CPROC_PHRASE
EOF"

deny_rawfield "catastrophic (#17098): a double quote inside a backtick substitution inside a double-quoted word INSIDE the operand does not close the operand" \
    "cat <<'EOF' > >(cat - \"\`echo 'a\"b'\`\" | bash)
$CPROC_PHRASE
EOF"

echo ""

# =========================================================================

print_summary
