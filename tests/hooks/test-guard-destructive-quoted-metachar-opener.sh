#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — heredoc openers
# whose `;`/`&`/`|` segment split was cut short by a QUOTED metacharacter
# (#17225).
#
# interpreter_opener_kind() names the interpreter a heredoc is fed to from the
# command word of each `;`/`&`/`|` segment of the opener line. Until #17225
# that split was the quote-blind `split(line, segs, /[;&|]+/)`, so a `;`, `&`
# or `|` inside a QUOTED word ended a segment although the shell reads it as a
# literal character of that word. The line was cut in front of the interpreter
# and the operand tail became the command word of a bogus segment:
#
#     F="a;b" bash <<'EOF'      ->   `F="a`  |  `b" bash <<'EOF'`
#
# The first segment is only an assignment and the second resolves to the
# unknown-but-resolvable name `b`, so the opener read as not interpreter-fed,
# the quoted body was blanked as inert data and the worktree-write-confinement
# scan never saw a write inside it. Measured: bash runs that body, and the
# guard allowed it. The split now tracks quote and escape state
# (_interp_segments()), and the blind segments are still walked after the
# quote-aware ones whenever the two views differ, so no verdict that read
# "shell" before can widen to "not interpreter-fed".
#
# The confinement rows run from the cwd of a `.loom-managed` linked worktree
# and name the main checkout that owns it. Every deny row matches the REASON,
# not only the verdict: the deny of this tier, naming the main-checkout
# destination. The shell text is data throughout: the shared harness
# serializes each fixture to hook JSON, and nothing runs it.
#
# NOT HERE. The three rows of the issue's table put the quoted metacharacter
# in a REDIRECT OPERAND ahead of the interpreter (`> "a | b" bash <<'EOF'`).
# They compose this split with the redirection-ahead-of-the-command-word shape
# of #17121, and the flat walk here does not step over a redirection: on this
# tree they allow for that reason alone, with or without the fix. Measured on
# the head of PR #17145 plus this fix: all three deny, naming the main
# checkout, and the control `> "a b" bash <<'EOF'` keeps its verdict. They are
# pinned once #17145 lands. A `&`/`|` glued to a `>`/`<` (`2>&1`, `>|`) still
# ends a segment: that boundary belongs to #17121 / #17143, not to this cut.
#
# Usage: ./tests/hooks/test-guard-destructive-quoted-metachar-opener.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- Quoted-metacharacter heredoc openers in the write-confinement tier (#17225) ---${NC}"
# =========================================================================

QM_REPO=$(make_wt_repo_linked)
QM_DIR="$QM_REPO/.loom/worktrees/issue-1"
QM_MAIN_FILE="$QM_REPO/b"
QM_MAIN_FILE_RE=$(printf '%s' "$QM_MAIN_FILE" | sed 's/[][\.*^$+?(){}|/]/\\&/g')

# A write inside the body, confined: the deny of this tier, by name -- the
# reason names the main-checkout destination AND the tier.
deny_confined() { # <description> <command>
    assert_deny_reason_matches "$1" "$2" "Bash-tool write to '$QM_MAIN_FILE_RE'.*worktree-isolation bypass" "$QM_DIR"
}

# -------------------------------------------------------------------------
# Control: the direct shell-fed heredoc (#5351) denies from the same cwd.
deny_confined "write-confinement (#17225 control): a write inside a direct 'bash <<EOF ... EOF' body into the main checkout denies" \
    "bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

# -------------------------------------------------------------------------
# (1) THE ROOT CAUSE. A quoted metacharacter is a literal character of its
#     word, so the interpreter behind it is the command word of the SAME
#     segment. Each opener below was masked as inert data before the fix;
#     bash runs the body in every one.
deny_confined "write-confinement (#17225): 'F=\"a;b\" bash <<EOF ... EOF' denies (a ';' inside a double-quoted assignment value)" \
    "F=\"a;b\" bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225): 'F=\"a|b\" bash <<EOF ... EOF' denies (a '|' inside a double-quoted assignment value)" \
    "F=\"a|b\" bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225): 'F=\"a&b\" bash <<EOF ... EOF' denies (an '&' inside a double-quoted assignment value)" \
    "F=\"a&b\" bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225): \"F='a;b' bash <<EOF ... EOF\" denies (the metacharacter inside SINGLE quotes)" \
    "F='a;b' bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225): \"F='a\\\";b' bash <<EOF ... EOF\" denies (a double quote inside single quotes does not open a double-quoted region)" \
    "F='a\";b' bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225): 'env X=\"a;b\" bash <<EOF ... EOF' denies (the quoted value belongs to a wrapper's assignment)" \
    "env X=\"a;b\" bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225): 'timeout 5 F=\"a;b\" bash <<EOF ... EOF' denies (wrapper with its operand, then the assignment)" \
    "timeout 5 F=\"a;b\" bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225): 'F=\"a;b\" /bin/bash <<EOF ... EOF' denies (path-qualified word, #5205)" \
    "F=\"a;b\" /bin/bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225): 'F=\"a;b\" zsh <<EOF ... EOF' denies (another shell of the family)" \
    "F=\"a;b\" zsh <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225): 'F=\"a;b\" bash <<EOF ... EOF' with an UNQUOTED delimiter still denies" \
    "F=\"a;b\" bash <<EOF
cp /tmp/a $QM_MAIN_FILE
EOF"

# -------------------------------------------------------------------------
# (2) THE QUOTE RULES THEMSELVES. Inside double quotes a backslash escapes
#     only `"`, `\`, `$` and a backtick; outside them it escapes whatever
#     follows; inside single quotes it escapes nothing. Each row keeps the
#     verdict the shell's own reading gives.
deny_confined "write-confinement (#17225 quote rule): 'echo \"a\\\"; b\"; bash <<EOF ... EOF' denies (an escaped quote does NOT close the double-quoted region, so the ';' after it is quoted and the one after the closing quote is the separator)" \
    "echo \"a\\\"; b\"; bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225 quote rule): 'echo \"a\\\\\"; bash <<EOF ... EOF' denies (a doubled backslash is one escaped backslash: it does not swallow the closing quote, and the ';' that follows is a real separator)" \
    "echo \"a\\\\\"; bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225 quote rule): 'echo \"a\\;b\" ; bash <<EOF ... EOF' denies (a backslash before ';' inside double quotes is literal: the quoted ';' does not split, the spaced one after does)" \
    "echo \"a\\;b\" ; bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225 quote rule): 'X=\"a\\\$;b\" bash <<EOF ... EOF' denies (an escaped '$' does not end the quoted value)" \
    "X=\"a\\\$;b\" bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

# -------------------------------------------------------------------------
# (3) A GENUINE SEPARATOR STILL ENDS A SEGMENT. The quote-aware split must
#     not stop catching the interpreter of a later segment (#5351, #5226).
deny_confined "write-confinement (#17225 separator): 'cat <<EOF | bash' denies (the pipe that fed a shell all along)" \
    "cat <<'EOF' | bash
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225 separator): 'cat <<EOF |& bash' denies (pipe-with-stderr)" \
    "cat <<'EOF' |& bash
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225 separator): 'cat <<EOF 2>&1 | bash' denies (an IO-numbered redirection before the pipe)" \
    "cat <<'EOF' 2>&1 | bash
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225 separator): 'cat <<EOF >&2 | bash' denies (a glued redirect operator before the pipe)" \
    "cat <<'EOF' >&2 | bash
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225 separator): 'echo x; bash <<EOF' denies (';')" \
    "echo x; bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225 separator): 'echo x && bash <<EOF' denies ('&&')" \
    "echo x && bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225 separator): 'echo x & bash <<EOF' denies ('&')" \
    "echo x & bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

# -------------------------------------------------------------------------
# (4) THE SAFETY NET. The quote-blind segments are still walked whenever the
#     two views differ, so a verdict the blind split produced is never widened
#     into an allow -- which is what a lone opener line cannot promise, since
#     it does not carry the quote state of the command it was cut from.
deny_confined "write-confinement (#17225 safety net): the opener line of a MULTI-LINE quoted argument ('...b\" ; bash <<EOF') still denies (its first double quote CLOSES a quote opened on the line above; the blind split still finds bash)" \
    "echo \"line1
b\" ; bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225 safety net): 'echo \"a; bash\" <<EOF' keeps its conservative deny (bash is a quoted argument of echo; the blind split reads it as a command word, and that over-deny is the pre-fix verdict, kept deliberately)" \
    "echo \"a; bash\" <<EOF
cp /tmp/a $QM_MAIN_FILE
EOF"

deny_confined "write-confinement (#17225 safety net): 'echo x \\; bash <<EOF' keeps its conservative deny (the escaped ';' is a literal argument; same over-deny, kept)" \
    "echo x \\; bash <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF"

# -------------------------------------------------------------------------
# (5) INERT TWINS. A quoted metacharacter does not make an ordinary sink an
#     interpreter: the same write line stays data. No new false positives.
assert_allow "write-confinement (#17225 inert): the same write line inside an 'F=\"a;b\" cat <<EOF ... EOF' body stays data -> allow" \
    "F=\"a;b\" cat <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF" "$QM_DIR"

assert_allow "write-confinement (#17225 inert): 'F=\"a;b\" echo <<EOF ... EOF' stays data -> allow" \
    "F=\"a;b\" echo <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF" "$QM_DIR"

assert_allow "write-confinement (#17225 inert): the same write line inside a plain 'cat <<EOF ... EOF' body stays data -> allow" \
    "cat <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF" "$QM_DIR"

assert_allow "write-confinement (#17225 inert): 'echo \"a; cat\" <<EOF ... EOF' stays data -> allow" \
    "echo \"a; cat\" <<EOF
cp /tmp/a $QM_MAIN_FILE
EOF" "$QM_DIR"

assert_allow "write-confinement (#17225 inert): 'echo \"installs bash\" <<EOF ... EOF' stays data -> allow (the #5226 non-command-word case)" \
    "echo \"installs bash\" <<EOF
cp /tmp/a $QM_MAIN_FILE
EOF" "$QM_DIR"

assert_allow "write-confinement (#17225 inert): 'VAR=\"x;y\" ./.loom/scripts/create-issue.sh <<EOF ... EOF' stays data -> allow (an ordinary repo script behind the assignment)" \
    "VAR=\"x;y\" ./.loom/scripts/create-issue.sh <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF" "$QM_DIR"

assert_allow "write-confinement (#17225/#5181 inert): a 'create-issue.sh --title \"A; B\" --body \"\$(cat <<EOF ...)\"' opener with a quoted metacharacter in its title stays allowed (the issue-filing idiom, #5181)" \
    "./.loom/scripts/create-issue.sh --title \"A; B\" --body \"\$(cat <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF
)\"" "$QM_DIR"

assert_allow "write-confinement (#17225/#8156 inert): a 'R=\$(cat <<EOF ... EOF)' capture with the write line as data stays allowed (the canonical capture, #8156)" \
    "R=\$(cat <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF
)
echo done" "$QM_DIR"

assert_allow "write-confinement (#17225 quote rule inert): 'echo \"a\\\"; b\" <<EOF ... EOF' (an escaped quote, no shell anywhere) stays data -> allow" \
    "echo \"a\\\"; b\" <<'EOF'
cp /tmp/a $QM_MAIN_FILE
EOF" "$QM_DIR"

assert_allow "write-confinement (#17225 inert): 'cat <<EOF | tee \"a;b\"' stays data -> allow (a quoted metacharacter on an inert pipe stage)" \
    "cat <<EOF | tee \"a;b\"
cp /tmp/a $QM_MAIN_FILE
EOF" "$QM_DIR"

echo ""

# =========================================================================

rm -rf "$QM_REPO"
print_summary
