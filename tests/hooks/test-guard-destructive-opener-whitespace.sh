#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — a quoted heredoc
# whose opener line carries an assignment-only segment before an operator.
#
# Sibling of test-guard-destructive-core.sh, which owns the #5198/#5205/#5226
# interpreter-opener rows this bug sits next to. Shared fixtures, assertions and
# the GUARD path live in tests/hooks/lib/guard-destructive-harness.sh exactly as
# they do there.
#
# Usage: ./tests/hooks/test-guard-destructive-opener-whitespace.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- A quoted heredoc after an assignment-only segment (#17068) ---${NC}"
# =========================================================================
# `T=/tmp/x && cat > /tmp/a.sh <<'EOF' ... EOF` writes an inert body to a
# file: the quoted delimiter makes every body line literal, and `cat` is not an
# interpreter. mask_heredoc_bodies_selective() blanks the body before the
# catastrophic scan (#5181/#5198) and the write-confinement scan (#5351) read
# it -- but only when interpreter_opener_kind() says the opener is not
# interpreter-fed.
#
# It answered "unresolvable" for this opener. interpreter_opener_kind() splits
# the line on `;`/`&`/`|` and each segment on whitespace. The first segment,
# `T=/tmp/x `, kept its trailing space, so the split ended with an EMPTY token;
# the assignment walk stepped onto it, the command-word basename of "" is "",
# and the fail-closed tail (#5226: a word that resolves to no name) fired. The
# body stayed visible and every scan read it as live code: a false DENY at the
# write-confinement tier on `mkdir -p "$X/y"`, and at the catastrophic tier on
# prose quoting `gh api ... -f body=@path` -- the #5181 false positive, back for
# this opener shape. Without the space before `&&` the segment is one token,
# the walk runs off its end, and the body is masked.
#
# The fix drops a segment's trailing whitespace before the split, next to the
# leading strip that was already there. An assignment-only segment then has no
# command word at all and is skipped, exactly like its no-space spelling.
#
# Every row is pinned through the guard's VERDICT (#16469): the helper names
# are this guard's internals. NOTHING IN THIS SUITE EXECUTES; every command is
# a string handed to the guard as JSON.
WT17068_REPO=$(make_wt_repo_linked)
WT17068_DIR="$WT17068_REPO/.loom/worktrees/issue-1"
TAB17068=$'\t'
GH17068='gh api repos/o/r/issues/1/comments -f body=@/tmp/review.md'

# --- The two reported false DENYs, in the fixture they were found in --------
assert_allow_in_worktree "opener whitespace (#17068): (a) 'T=x && cat > file <<EOF' with an unexpanded-variable mkdir in the inert body allows" \
    "T=/tmp/loom-17068-nt && cat > /tmp/loom-17068-a.sh <<'EOF'
mkdir -p \"\$X/y\"
EOF" "$WT17068_DIR"
assert_allow_in_worktree "opener whitespace (#17068): (b) the same opener carrying the #5181 phrase as inert prose allows" \
    "T=/tmp/loom-17068-nt && cat > /tmp/loom-17068-b.sh <<'EOF'
Example of the anti-pattern:
$GH17068
EOF" "$WT17068_DIR"

# --- Controls: the spellings that already allowed keep allowing ------------
assert_allow_in_worktree "opener whitespace (#17068 control): (a) WITHOUT the leading assignment allows" \
    "cat > /tmp/loom-17068-a.sh <<'EOF'
mkdir -p \"\$X/y\"
EOF" "$WT17068_DIR"
assert_allow_in_worktree "opener whitespace (#17068 control): (b) WITHOUT the leading assignment allows" \
    "cat > /tmp/loom-17068-b.sh <<'EOF'
Example of the anti-pattern:
$GH17068
EOF" "$WT17068_DIR"
assert_allow_in_worktree "opener whitespace (#17068 control): (a) with NO space before '&&' allows" \
    "T=/tmp/loom-17068-nt&& cat > /tmp/loom-17068-a.sh <<'EOF'
mkdir -p \"\$X/y\"
EOF" "$WT17068_DIR"

# --- The same cause under sibling spellings: one empty token, any operator,
# any whitespace run, and a wrapper-only segment just like an assignment-only
# one -----------------------------------------------------------------------
assert_allow_in_worktree "opener whitespace (#17068): (a) with a TAB before '&&' allows" \
    "T=/tmp/loom-17068-nt${TAB17068}&& cat > /tmp/loom-17068-a.sh <<'EOF'
mkdir -p \"\$X/y\"
EOF" "$WT17068_DIR"
assert_allow_in_worktree "opener whitespace (#17068): (a) with ';' as the operator allows" \
    "T=/tmp/loom-17068-nt ; cat > /tmp/loom-17068-a.sh <<'EOF'
mkdir -p \"\$X/y\"
EOF" "$WT17068_DIR"
assert_allow_in_worktree "opener whitespace (#17068): (a) behind a wrapper-only segment ('env &&') allows" \
    "env && cat > /tmp/loom-17068-a.sh <<'EOF'
mkdir -p \"\$X/y\"
EOF" "$WT17068_DIR"
# Other write idioms in the same inert body: data to `cat`, never executed.
assert_allow_in_worktree "opener whitespace (#17068): (a) with a '>' redirect to an unexpanded variable in the body allows" \
    "T=/tmp/loom-17068-nt && cat > /tmp/loom-17068-a.sh <<'EOF'
echo hi > \"\$X/y\"
EOF" "$WT17068_DIR"
assert_allow_in_worktree "opener whitespace (#17068): (a) with a cp to an unexpanded variable in the body allows" \
    "T=/tmp/loom-17068-nt && cat > /tmp/loom-17068-a.sh <<'EOF'
cp /tmp/a \"\$X/y\"
EOF" "$WT17068_DIR"

# --- Narrows, never widens: only the opener's classification changes --------
# A plain unexpanded-variable write outside any heredoc is the intended
# fail-closed DENY (#4921) and must not move.
assert_deny_in_worktree "opener whitespace (#17068 control): a plain 'mkdir -p \"\$X/y\"' outside any heredoc still denies" \
    "mkdir -p \"\$X/y\"" "$WT17068_DIR"
# Skipping the assignment-only segment must not skip the REST of the line: the
# segment that owns the heredoc is still classified, so a shell opener behind
# it keeps its body visible to the write-confinement scan (#5351).
assert_deny_in_worktree "opener whitespace (#17068): 'T=x && bash <<EOF' with a main-checkout write in the body still denies" \
    "T=/tmp/loom-17068-nt && bash <<'EOF'
echo x > $WT17068_REPO/defaults/hooks/f.sh
EOF" "$WT17068_DIR"

# Same property at the catastrophic tier. The REASON is pinned, so a deny
# arriving from some other tier cannot stand in for the body being visible.
GH17068_PATTERN='gh api \.\.\. -f/--raw-field body=@<path>'
assert_deny_reason_matches "opener whitespace (#17068): 'T=x && bash <<EOF' carrying the phrase still denies" \
    "T=/tmp/loom-17068-nt && bash <<'EOF'
$GH17068
EOF" "$GH17068_PATTERN"
assert_deny_reason_matches "opener whitespace (#17068): 'T=x && \"\$SHELL\" <<EOF' carrying the phrase still denies" \
    "T=/tmp/loom-17068-nt && \"\$SHELL\" <<'EOF'
$GH17068
EOF" "$GH17068_PATTERN"
assert_deny_reason_matches "opener whitespace (#17068): 'T=x && \${INTERP} <<EOF' carrying the phrase still denies" \
    "T=/tmp/loom-17068-nt && \${INTERP} <<'EOF'
$GH17068
EOF" "$GH17068_PATTERN"
assert_deny_reason_matches "opener whitespace (#17068): 'T=x && \$(which bash) <<EOF' carrying the phrase still denies" \
    "T=/tmp/loom-17068-nt && \$(which bash) <<'EOF'
$GH17068
EOF" "$GH17068_PATTERN"
# A structured token in a later segment is still reported, not dropped along
# with the assignment-only one.
assert_deny_reason_matches "opener whitespace (#17068): 'T=x && python3 <<EOF' carrying the phrase still denies" \
    "T=/tmp/loom-17068-nt && python3 <<'EOF'
$GH17068
EOF" "$GH17068_PATTERN"

# --- The fail-closed tail itself (#5226) is untouched: a command word that
# resolves to no name keeps the body visible, with or without a prefix ------
assert_deny_reason_matches "opener whitespace (#17068, #5226 tail): '\$SHELL <<EOF' carrying the phrase still denies" \
    "\$SHELL <<'EOF'
$GH17068
EOF" "$GH17068_PATTERN"
assert_deny_reason_matches "opener whitespace (#17068, #5226 tail): '\${INTERP} <<EOF' carrying the phrase still denies" \
    "\${INTERP} <<'EOF'
$GH17068
EOF" "$GH17068_PATTERN"
assert_deny_reason_matches "opener whitespace (#17068, #5226 tail): '\$(which bash) <<EOF' carrying the phrase still denies" \
    "\$(which bash) <<'EOF'
$GH17068
EOF" "$GH17068_PATTERN"

# --- Executable openers behind an assignment-only segment keep their body
# visible (Judge P1): a grouped shell and a shell inside an assignment's
# command substitution are shell-fed, so the trimmed prefix must not hide them.
for GRP17068 in '{ bash' '( bash'; do
    assert_deny_in_worktree "opener whitespace (#17068, P1): 'T=x && $GRP17068 <<EOF' with a main-checkout write in the body denies" \
        "T=/tmp/loom-17068-nt && $GRP17068 <<'EOF'
echo x > $WT17068_REPO/defaults/hooks/f.sh
EOF" "$WT17068_DIR"
    assert_deny_reason_matches "opener whitespace (#17068, P1): 'T=x && $GRP17068 <<EOF' carrying the phrase denies" \
        "T=/tmp/loom-17068-nt && $GRP17068 <<'EOF'
$GH17068
EOF" "$GH17068_PATTERN"
done
assert_deny_in_worktree "opener whitespace (#17068, P1): 'T=x && V=\$(bash <<EOF' with a main-checkout write in the body denies" \
    "T=/tmp/loom-17068-nt && V=\$(bash <<'EOF'
echo x > $WT17068_REPO/defaults/hooks/f.sh
EOF
)" "$WT17068_DIR"
assert_deny_reason_matches "opener whitespace (#17068, P1): 'T=x && V=\$(bash <<EOF' carrying the phrase denies" \
    "T=/tmp/loom-17068-nt && V=\$(bash <<'EOF'
$GH17068
EOF
)" "$GH17068_PATTERN"

# A CLOSED substitution before a data command stays maskable (parity corpus
# #16919): the paren balance is read over the whole segment, not one token.
assert_allow_in_worktree "opener whitespace (#17068, P1 control): 'T=x && R=\$(bash --version) cat <<EOF' with an inert variable write in the body allows" \
    "T=/tmp/loom-17068-nt && R=\$(bash --version) cat <<'EOF'
echo x > \$UNSET_17068/f.sh
EOF" "$WT17068_DIR"

rm -rf "$WT17068_REPO"

echo ""

# =========================================================================

print_summary
