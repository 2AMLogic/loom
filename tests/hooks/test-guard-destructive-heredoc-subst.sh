#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — an UNQUOTED
# heredoc body's `$( … )` / backtick spans under worktree-write-confinement
# (#8035).
#
# Sibling of test-guard-destructive-write-confinement.sh, which owns the rest
# of the #4178 Bash-tool write-confinement surface.
# Shared fixtures, assertions and the GUARD path live in
# tests/hooks/lib/guard-destructive-harness.sh exactly as they do there.
#
# Usage: ./tests/hooks/test-guard-destructive-heredoc-subst.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- Unquoted-heredoc-body substitution spans vs. write confinement (#8035) ---${NC}"
# =========================================================================
# #8035 — an UNQUOTED heredoc body's `$( … )` / backtick spans are LIVE
# =========================================================================
#
# `cat > /tmp/x <<EOF` does NOT make its body literal. The outer shell performs
# command substitution on an unquoted-delimiter body BEFORE the sink reads a
# byte of it, so a `cp` / `mkdir` / `mv` / `sed -i` hidden in a `$( … )` span
# there executes for real — measured in a throwaway fixture: the file lands in
# the main checkout. The write-confinement scan never saw it, because
# extract_write_targets() keys every write idiom on toks[1] of a
# `;`/`&`/`|`-delimited segment and qsplit() does not treat `$(`/`)` as segment
# boundaries: the whole heredoc invocation is ONE segment whose command word is
# `cat`. Write-path analogue of the index-mutation hole closed by #8003
# (im_mask_heredocs()/IMHDQ[]/im_hd_expand()).
#
# The three discriminators are pinned here, not just the headline deny:
#   * UNQUOTED delimiter + live span  -> DENY  (the fix)
#   * QUOTED delimiter (<<'EOF'/<<"EOF") -> ALLOW (body genuinely inert; this
#     is why the masker is allowed to blank it at all, and it must not flip)
#   * backslash-escaped `\$( … )` in an unquoted body -> ALLOW (the one
#     expansion suppressor the shell honours inside a heredoc body)
WT8035_REPO=$(make_wt_repo_linked)
WT8035_DIR="$WT8035_REPO/.loom/worktrees/issue-1"

# --- AC4: the reported fail-open rows, all cwd = the managed worktree -------
assert_deny_in_worktree "write-confinement (#8035): cp into the main checkout inside an UNQUOTED heredoc body's \$( ) span denies" \
    "cat > /tmp/loom-8035-$$.txt <<EOF
\$( cp /tmp/loom-8035-src-$$ \"$WT8035_REPO/pwned.txt\" )
EOF" "$WT8035_DIR"
assert_deny_in_worktree "write-confinement (#8035): mkdir -p into the main checkout inside an UNQUOTED heredoc body's \$( ) span denies" \
    "cat > /tmp/loom-8035-$$.txt <<EOF
\$( mkdir -p \"$WT8035_REPO/pwned-dir\" )
EOF" "$WT8035_DIR"
assert_deny_in_worktree "write-confinement (#8035): mv into the main checkout inside an UNQUOTED heredoc body's \$( ) span denies" \
    "cat > /tmp/loom-8035-$$.txt <<EOF
\$( mv /tmp/loom-8035-src-$$ \"$WT8035_REPO/pwned.txt\" )
EOF" "$WT8035_DIR"
assert_deny_in_worktree "write-confinement (#8035): sed -i on a main-checkout file inside an UNQUOTED heredoc body's \$( ) span denies" \
    "cat > /tmp/loom-8035-$$.txt <<EOF
\$( sed -i 's/a/b/' \"$WT8035_REPO/defaults/hooks/f.sh\" )
EOF" "$WT8035_DIR"
# This one already DENIED before the fix and is pinned as a control, not as a
# regression: a bare `>` operator token is caught by the boundary-agnostic
# `>`/`>>` scan on the (already visible) live body line, with no command word
# needed. Every idiom keyed on toks[1] — cp/mv/mkdir/sed -i — is what escaped.
assert_deny_in_worktree "write-confinement (#8035 control): redirection into the main checkout inside an UNQUOTED heredoc body's \$( ) span denies (already covered pre-fix)" \
    "cat > /tmp/loom-8035-$$.txt <<EOF
\$( echo x > \"$WT8035_REPO/pwned.txt\" )
EOF" "$WT8035_DIR"

# Backtick spelling of the same substitution — the older syntax bash expands
# identically inside an unquoted body.
assert_deny_in_worktree "write-confinement (#8035): cp inside an UNQUOTED heredoc body's BACKTICK span denies" \
    "cat > /tmp/loom-8035-$$.txt <<EOF
\` cp /tmp/loom-8035-src-$$ \"$WT8035_REPO/pwned.txt\" \`
EOF" "$WT8035_DIR"

# `<<-EOF` (tab-stripping) opener — same body semantics, different opener.
assert_deny_in_worktree "write-confinement (#8035): cp inside an UNQUOTED <<-EOF heredoc body's \$( ) span denies" \
    "cat > /tmp/loom-8035-$$.txt <<-EOF
\$( cp /tmp/loom-8035-src-$$ \"$WT8035_REPO/pwned.txt\" )
EOF" "$WT8035_DIR"

# The span continued across a physical line with a trailing backslash: qsplit()
# rejoins the continuation (#7945) once the span text is scanned as its own
# command, so the real destination is not stranded on a line-only segment.
assert_deny_in_worktree "write-confinement (#8035): cp inside an UNQUOTED heredoc body's \$( ) span still denies when the span spans a backslash continuation" \
    "cat > /tmp/loom-8035-$$.txt <<EOF
\$( cp /tmp/loom-8035-src-$$ \\
\"$WT8035_REPO/pwned.txt\" )
EOF" "$WT8035_DIR"

# A span that OPENS on one line and CLOSES on a later one (no continuation
# backslash — a genuine multi-line `$( … )`).
assert_deny_in_worktree "write-confinement (#8035): cp inside a MULTI-LINE \$( ) span in an UNQUOTED heredoc body denies" \
    "cat > /tmp/loom-8035-$$.txt <<EOF
\$( echo one
cp /tmp/loom-8035-src-$$ \"$WT8035_REPO/pwned.txt\" )
EOF" "$WT8035_DIR"

# Nested one level down — the recursion (bounded at depth 5) re-scans each
# span's own inner text, so a command word only reachable inside an inner span
# is still surfaced.
assert_deny_in_worktree "write-confinement (#8035): cp inside a NESTED \$( \$( … ) ) span in an UNQUOTED heredoc body denies" \
    "cat > /tmp/loom-8035-$$.txt <<EOF
\$( echo \$( cp /tmp/loom-8035-src-$$ \"$WT8035_REPO/pwned.txt\" ) )
EOF" "$WT8035_DIR"

# The span reached through an INTERPRETER-fed unquoted heredoc (`bash <<EOF`),
# whose body the outer shell expands before bash ever runs it.
assert_deny_in_worktree "write-confinement (#8035): cp inside an UNQUOTED bash-heredoc body's \$( ) span denies" \
    "bash <<EOF
\$( cp /tmp/loom-8035-src-$$ \"$WT8035_REPO/pwned.txt\" )
EOF" "$WT8035_DIR"

# --- AC2: a QUOTED delimiter keeps today's behaviour (body stays inert) -----
assert_allow_in_worktree "write-confinement (#8035, AC2): a QUOTED <<'EOF' delimiter keeps its body inert — the same \$( cp ) text still allows" \
    "cat > /tmp/loom-8035-$$.txt <<'EOF'
\$( cp /tmp/loom-8035-src-$$ \"$WT8035_REPO/pwned.txt\" )
EOF" "$WT8035_DIR"
assert_allow_in_worktree "write-confinement (#8035, AC2): a QUOTED <<\"EOF\" delimiter keeps its body inert too" \
    "cat > /tmp/loom-8035-$$.txt <<\"EOF\"
\$( cp /tmp/loom-8035-src-$$ \"$WT8035_REPO/pwned.txt\" )
EOF" "$WT8035_DIR"

# --- AC3: a backslash-escaped `\$( … )` in an UNQUOTED body stays inert -----
assert_allow_in_worktree "write-confinement (#8035, AC3): a backslash-escaped \\\$( ) in an UNQUOTED heredoc body is literal text and still allows" \
    "cat > /tmp/loom-8035-$$.txt <<EOF
\\\$( cp /tmp/loom-8035-src-$$ \"$WT8035_REPO/pwned.txt\" )
EOF" "$WT8035_DIR"
assert_allow_in_worktree "write-confinement (#8035, AC3): a backslash-escaped backtick span in an UNQUOTED heredoc body is literal text and still allows" \
    "cat > /tmp/loom-8035-$$.txt <<EOF
\\\` cp /tmp/loom-8035-src-$$ \"$WT8035_REPO/pwned.txt\" \\\`
EOF" "$WT8035_DIR"

# --- Narrows, never widens: the #7247/#5181/#6056 false-positive fixes ------
# Ordinary prose in an unquoted body (including a literal `>` and a harmless
# single-line `$( … )` alongside it) must stay ALLOW — this pass only ever adds
# the SPAN text to the scan, never the surrounding prose.
assert_allow_in_worktree "write-confinement (#8035 x #7247): prose with a literal '>' plus a harmless \$( date ) span in an UNQUOTED body still allows" \
    "cat > /tmp/loom-8035-$$.md <<EOF
rotting >=3d, clean
generated \$( date -u +%Y-%m-%d )
EOF" "$WT8035_DIR"
# A span whose write lands INSIDE the acting worktree is a legitimate write and
# must not be denied just because it sits in a heredoc body.
assert_allow_in_worktree "write-confinement (#8035): a \$( cp ) span writing INSIDE the acting worktree still allows" \
    "cat > /tmp/loom-8035-$$.txt <<EOF
\$( cp /tmp/loom-8035-src-$$ \"$WT8035_DIR/src/ok.txt\" )
EOF" "$WT8035_DIR"
# An UNBALANCED `$(` in prose yields no span at all (recorded as not-covered,
# not as safe) — it must not manufacture a deny out of ordinary text.
assert_allow_in_worktree "write-confinement (#8035): an UNBALANCED '\$(' in an UNQUOTED body's prose manufactures no write target" \
    "cat > /tmp/loom-8035-$$.md <<EOF
use \$( to open a command substitution
EOF" "$WT8035_DIR"

rm -rf "$WT8035_REPO"

echo ""

echo -e "${YELLOW}--- Direct file-write heredocs vs. the catastrophic scan (#9870) ---${NC}"
# =========================================================================
# #9870 — `cat > file <<'EOF' ... EOF` whose body only MENTIONS a
# catastrophic-tier phrase
# =========================================================================
#
# mask_catastrophic_filesink_heredocs() narrows the UNGATED denial floor, so
# this block is mostly negative: the pass is a whole-command sink allowlist,
# and every shape outside it must keep denying at the catastrophic tier (the
# deny helper below pins the REASON, so a deny arriving from some other tier
# cannot make a regression here look green).
#
# NOTHING IN THIS BLOCK EXECUTES. Every command is a STRING handed to the guard
# as JSON. The phrases live in single-quoted variables, and the `$(` / backtick
# openers are spelled through DS/BT so this file contains no live substitution
# of them.
P9870_REPO='gh repo delete o/r'
P9870_RM='rm -rf /'
P9870_PUSH='git push --force origin main'
NL=$'\n'
TAB=$'\t'
DS='$('
BT='`'
# hd9870 <opener line> <body> <terminator line> -> one multi-line command string.
hd9870() { printf '%s\n%s\n%s' "$1" "$2" "$3"; }
deny9870() { assert_deny_reason_matches "$1" "$2" 'dangerous pattern'; }

# --- ALLOW: the intended shape, each phrase, `>` and `>>` -------------------
for p9870 in "$P9870_REPO" "$P9870_RM" "$P9870_PUSH"; do
    assert_allow "catastrophic (#9870): cat > file <<'EOF' whose body mentions '$p9870' allows" \
        "$(hd9870 "cat > notes/x.md <<'EOF'" "never run $p9870" "EOF")"
    assert_allow "catastrophic (#9870): cat >> file <<'EOF' whose body mentions '$p9870' allows" \
        "$(hd9870 "cat >> notes/x.md <<'EOF'" "never run $p9870" "EOF")"
done
assert_allow "catastrophic (#9870): a double-quoted <<\"EOF\" delimiter allows" \
    "$(hd9870 'cat > notes/x.md <<"EOF"' "never run $P9870_REPO" "EOF")"
assert_allow "catastrophic (#9870): heredoc-before-redirect order (cat <<'EOF' > file) allows" \
    "$(hd9870 "cat <<'EOF' > notes/x.md" "never run $P9870_RM" "EOF")"
assert_allow "catastrophic (#9870): <<-'EOF' with a tab-indented terminator allows" \
    "$(hd9870 "cat > notes/x.md <<-'EOF'" "${TAB}never run $P9870_PUSH" "${TAB}EOF")"
assert_allow "catastrophic (#9870): no blanks around the operators (cat >f<<'EOF') allows" \
    "$(hd9870 "cat >notes/x.md<<'EOF'" "never run $P9870_REPO" "EOF")"
assert_allow "catastrophic (#9870): a quoted body is inert even when it spells \$( ) around the phrase" \
    "$(hd9870 "cat > notes/x.md <<'EOF'" "example: ${DS} $P9870_REPO ) and ${BT}$P9870_RM${BT}" "EOF")"
assert_allow "catastrophic (#9870): two qualifying blocks separated by a blank line both allow" \
    "$(hd9870 "cat > a.md <<'EOF'" "never run $P9870_REPO" "EOF")${NL}${NL}$(hd9870 "cat >> b.md <<'B2'" "never run $P9870_RM" "B2")"
assert_allow "catastrophic (#9870): leading and trailing blank lines around the block allow" \
    "${NL}  ${NL}$(hd9870 "  cat > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")${NL}"

# --- DENY: delimiter not provably quoted, or block not closed ---------------
deny9870 "catastrophic (#9870): an UNQUOTED delimiter still denies" \
    "$(hd9870 "cat > notes/x.md <<EOF" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): an UNQUOTED delimiter with a live \$( ) body still denies" \
    "$(hd9870 "cat > notes/x.md <<EOF" "${DS} $P9870_REPO )" "EOF")"
deny9870 "catastrophic (#9870): an UNQUOTED delimiter with a live backtick body still denies" \
    "$(hd9870 "cat > notes/x.md <<EOF" "${BT} $P9870_REPO ${BT}" "EOF")"
deny9870 "catastrophic (#9870): a backslash-escaped <<\\EOF delimiter still denies (out of scope, fail closed)" \
    "$(hd9870 "cat > notes/x.md <<\\EOF" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): a half-quoted delimiter (<<'EOF) still denies" \
    "$(hd9870 "cat > notes/x.md <<'EOF" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): an UNCLOSED heredoc still denies" \
    "cat > notes/x.md <<'EOF'${NL}never run $P9870_REPO"
deny9870 "catastrophic (#9870): a terminator with trailing blanks does not close the block" \
    "$(hd9870 "cat > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF ")"
deny9870 "catastrophic (#9870): a tab-indented terminator does not close a plain << block" \
    "$(hd9870 "cat > notes/x.md <<'EOF'" "never run $P9870_REPO" "${TAB}EOF")"
deny9870 "catastrophic (#9870): a herestring (<<<) is not a heredoc" \
    "cat > notes/x.md <<<'never run $P9870_REPO'"
deny9870 "catastrophic (#9870): a body that ends EARLY leaves the following line live" \
    "$(hd9870 "cat > notes/x.md <<'EOF'" "harmless" "EOF")${NL}$P9870_REPO${NL}EOF"

# --- DENY: opener line is not exactly one bare `cat` + one redirect ---------
deny9870 "catastrophic (#9870): opener piped onward (| bash) still denies" \
    "$(hd9870 "cat > notes/x.md <<'EOF' | bash" "$P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): opener followed by ';' still denies" \
    "$(hd9870 "cat > notes/x.md <<'EOF'; true" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): opener chained with && still denies" \
    "$(hd9870 "true && cat > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): opener inside \$( ) still denies" \
    "$(hd9870 "x=${DS}cat > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")${NL})"
deny9870 "catastrophic (#9870): opener inside backticks still denies" \
    "$(hd9870 "x=${BT}cat > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")${NL}${BT}"
deny9870 "catastrophic (#9870): opener inside a ( subshell ) still denies" \
    "$(hd9870 "(cat > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")${NL}) | bash"
deny9870 "catastrophic (#9870): opener inside a { group; } still denies" \
    "$(hd9870 "{ cat > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")${NL}} | bash"
deny9870 "catastrophic (#9870): opener backgrounded with & still denies" \
    "$(hd9870 "cat > notes/x.md <<'EOF' &" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): opener with a line continuation still denies" \
    "$(hd9870 "cat > notes/x.md <<'EOF' \\" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): cat with an extra file argument still denies" \
    "$(hd9870 "cat other.txt > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): cat with a '-' argument still denies" \
    "$(hd9870 "cat - > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): cat with a flag still denies" \
    "$(hd9870 "cat -n > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): a second stdout redirect still denies" \
    "$(hd9870 "cat > notes/x.md > notes/y.md <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): a second (stderr) redirect still denies" \
    "$(hd9870 "cat > notes/x.md 2> notes/err.txt <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): an fd-duplicating redirect (>&2) still denies" \
    "$(hd9870 "cat >&2 <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): a process-substitution target (> >(bash)) still denies" \
    "$(hd9870 "cat > >(bash) <<'EOF'" "$P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): no redirect at all (body goes to stdout) still denies" \
    "$(hd9870 "cat <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): an assignment prefix on the opener still denies" \
    "$(hd9870 "X=1 cat > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): sudo cat still denies" \
    "$(hd9870 "sudo cat > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): a path-qualified /bin/cat still denies" \
    "$(hd9870 "/bin/cat > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): tee (copies the body to stdout) still denies" \
    "$(hd9870 "tee notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): a catastrophic command ON the opener line still denies" \
    "$(hd9870 "cat > notes/x.md <<'EOF'; $P9870_REPO" "harmless" "EOF")"

# --- DENY: target is not a plain literal file -------------------------------
# shellcheck disable=SC2016,SC2088  # the unexpanded $F / ~ spellings ARE the test data
for t9870 in /dev/stdout /dev/fd/1 /proc/self/fd/1 /DEV/stdout ../../dev/stdout notes/../x.md \
             '"$F"' '$F' '${F}' "x${DS}date).md" "x${BT}date${BT}.md" '~/x.md' 'x*.md' '{a,b}.md' \
             '"notes/x.md"' "'notes/x.md'" '=x'; do
    deny9870 "catastrophic (#9870): target $t9870 still denies" \
        "$(hd9870 "cat > $t9870 <<'EOF'" "never run $P9870_REPO" "EOF")"
done

# --- DENY: the target token is literal, but the path on disk is no inert file
# #9870 review: `cat > P` does not create P -- it OPENS whatever P already is.
# A pre-staged FIFO (or a symlink resolving to one) makes the heredoc body the
# reader's INPUT, so the masker must prove the sink before hiding anything
# from the floor. Fixtures live in a throwaway dir; absolute paths, so the
# assertions do not depend on the fixture repo's contents. The deny helper
# pins the catastrophic 'dangerous pattern' reason, i.e. the masking was
# skipped and the FLOOR denied -- not some other tier.
S9870_DIR=$(mktemp -d 2>/dev/null || mktemp -d -t loom-9870-sink)
mkfifo "$S9870_DIR/pipe"
mkdir "$S9870_DIR/realdir"
ln -s "$S9870_DIR/pipe" "$S9870_DIR/link-to-pipe"
ln -s "$S9870_DIR/gone" "$S9870_DIR/dangling"
ln -s "$S9870_DIR/realdir" "$S9870_DIR/link-to-dir"
printf 'plain\n' > "$S9870_DIR/plain.md"
deny9870 "catastrophic (#9870 review): a target that is an EXISTING FIFO still denies (the body would feed its reader)" \
    "$(hd9870 "cat > $S9870_DIR/pipe <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870 review): a target that is a SYMLINK TO A FIFO still denies" \
    "$(hd9870 "cat > $S9870_DIR/link-to-pipe <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870 review): a target that is a DANGLING SYMLINK still denies (fail closed)" \
    "$(hd9870 "cat > $S9870_DIR/dangling <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870 review): a target that is a SYMLINK TO A DIRECTORY still denies" \
    "$(hd9870 "cat > $S9870_DIR/link-to-dir <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870 review): a target that is an EXISTING DIRECTORY still denies" \
    "$(hd9870 "cat > $S9870_DIR/realdir <<'EOF'" "never run $P9870_REPO" "EOF")"
assert_allow "catastrophic (#9870 review): a target that is an EXISTING REGULAR FILE still allows" \
    "$(hd9870 "cat > $S9870_DIR/plain.md <<'EOF'" "never run $P9870_REPO" "EOF")"
assert_allow "catastrophic (#9870 review): a target that does not exist yet still allows (fresh regular file)" \
    "$(hd9870 "cat > $S9870_DIR/new.md <<'EOF'" "never run $P9870_REPO" "EOF")"

# Relative targets resolve against the SESSION cwd from the hook input, not
# the guard process's own cwd: the same proof must fire through it.
mkfifo "$TEST_REPO/pwn9870.fifo"
printf 'note\n' > "$TEST_REPO/notes9870.md"
deny9870 "catastrophic (#9870 review): a RELATIVE target that is a FIFO in the session cwd still denies" \
    "$(hd9870 "cat > pwn9870.fifo <<'EOF'" "never run $P9870_REPO" "EOF")"
assert_allow "catastrophic (#9870 review): a RELATIVE target that is a regular file in the session cwd still allows" \
    "$(hd9870 "cat > notes9870.md <<'EOF'" "never run $P9870_REPO" "EOF")"
rm -rf "$S9870_DIR" "$TEST_REPO/pwn9870.fifo" "$TEST_REPO/notes9870.md"


# --- DENY: anything else in the command (write-then-execute and friends) ----
W9870=$(hd9870 "cat > x.sh <<'EOF'" "$P9870_REPO" "EOF")
for run9870 in 'bash x.sh' 'sh ./x.sh' '. x.sh' 'source x.sh' 'chmod +x x.sh && ./x.sh' \
               'bash ./*.sh' 'for f in *; do bash "$f"; done' 'true'; do
    deny9870 "catastrophic (#9870): write-then-'$run9870' in the same command still denies" \
        "$W9870${NL}$run9870"
done
deny9870 "catastrophic (#9870): a catastrophic command AFTER the closing delimiter still denies" \
    "$(hd9870 "cat > notes/x.md <<'EOF'" "harmless" "EOF")${NL}$P9870_REPO"
deny9870 "catastrophic (#9870): a catastrophic command BEFORE the opener still denies" \
    "$P9870_PUSH${NL}$(hd9870 "cat > notes/x.md <<'EOF'" "harmless" "EOF")"
deny9870 "catastrophic (#9870): any command line before the opener leaves the body visible" \
    "cd /tmp${NL}$(hd9870 "cat > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): a comment line before the opener leaves the body visible" \
    "# write a note${NL}$(hd9870 "cat > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")"
# The two same-command bypasses a per-block rule would have: an opener that is
# really INSIDE a quoted string (no heredoc exists; the "body" runs after the
# closing quote), and `cat` rebound to an interpreter.
deny9870 "catastrophic (#9870): an opener inside an open double-quoted string still denies" \
    "echo \"${NL}$(hd9870 "cat > notes/x.md <<'EOF'" "\"; $P9870_REPO; : \"" "EOF")${NL}\""
deny9870 "catastrophic (#9870): cat rebound to a shell function first still denies" \
    "cat() { bash; }${NL}$(hd9870 "cat > notes/x.md <<'EOF'" "$P9870_REPO" "EOF")"

# --- DENY: two heredocs where only one qualifies (no partial masking) -------
deny9870 "catastrophic (#9870): qualifying block then bash <<'E2' carrying the phrase still denies" \
    "$(hd9870 "cat > notes/x.md <<'EOF'" "harmless" "EOF")${NL}$(hd9870 "bash <<'E2'" "$P9870_REPO" "E2")"
deny9870 "catastrophic (#9870): bash <<'E2' then a qualifying block carrying the phrase still denies" \
    "$(hd9870 "bash <<'E2'" "true" "E2")${NL}$(hd9870 "cat > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")"
deny9870 "catastrophic (#9870): qualifying block carrying the phrase then a non-qualifying one still denies" \
    "$(hd9870 "cat > notes/x.md <<'EOF'" "never run $P9870_REPO" "EOF")${NL}$(hd9870 "cat > notes/y.md <<E2" "harmless" "E2")"

# --- DENY: a heredoc fed to anything that is not a file-writing cat ---------
for sink9870 in 'ssh host' 'bash' 'sh -s' 'zsh' 'python3' 'python' 'psql db' 'sudo -s' 'xargs -I{} sh -c {}' 'eval'; do
    deny9870 "catastrophic (#9870): '$sink9870 <<EOF' (quoted) carrying the phrase still denies" \
        "$(hd9870 "$sink9870 <<'EOF'" "$P9870_RM" "EOF")"
done
deny9870 "catastrophic (#9870): gh issue comment --body-file - <<'EOF' still denies (out of scope)" \
    "$(hd9870 "gh issue comment 1 --body-file - <<'EOF'" "never run $P9870_REPO" "EOF")"

# --- awk-dialect regression (#9870 review): the on-disk sink proof must run on
# every awk the fleet has (BWK on macOS, mawk, gawk) and FAIL CLOSED if its
# extractor errors. The extractor once held an unescaped "/" inside a /regex/
# bracket expression, which BWK awk rejects (rc 2, no output) -> zero candidates
# -> "inert" -> FIFO/symlink sinks silently allowed on macOS.
#
# Both properties are pinned through the guard's VERDICT, not by extracting the
# sink helpers by name (#16469): the helper names are this guard's internals,
# and a suite that evals them aborts (rc 127) against any guard that implements
# the behaviour under other names. The same input is allowed by a working awk
# (absent target = inert sink, masked) and denied by a broken one, so the deny
# is the sink proof refusing, not a blanket fail-closed.
mkfifo "$TEST_REPO/awk9870.fifo"
deny9870 "catastrophic (#9870 review): the FIFO-sink deny holds on this host's awk" \
    "$(hd9870 "cat > $TEST_REPO/awk9870.fifo <<'EOF'" "never run $P9870_REPO" "EOF")"
rm -f "$TEST_REPO/awk9870.fifo"
BADAWK9870=$(mktemp -d); printf '#!/bin/sh\nexit 2\n' >"$BADAWK9870/awk"; chmod +x "$BADAWK9870/awk"
run9870_badawk() { # <command-text> -> the guard's decision with a failing awk first on PATH
    make_input "$1" | PATH="$BADAWK9870:$PATH" "$GUARD" 2>&1 || true
}
GOT9870=$(run9870_badawk "$(hd9870 "cat > $TEST_REPO/awk9870-absent <<'EOF'" "never run $P9870_REPO" "EOF")" \
    | jq -r '.hookSpecificOutput.permissionDecision // "allow"' 2>/dev/null)
TOTAL=$((TOTAL + 1))
if [[ "$GOT9870" == "deny" ]]; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: a failing awk extractor makes the sink proof fail closed (#9870 review)"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: a failing awk extractor makes the sink proof fail closed (#9870 review)"; echo "  Got: ${GOT9870:-allow}"
fi
GOT9870=$(run9870_badawk "ls" | jq -r '.hookSpecificOutput.permissionDecision // "allow"' 2>/dev/null)
TOTAL=$((TOTAL + 1))
if [[ -z "$GOT9870" || "$GOT9870" == "allow" ]]; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: a failing awk extractor does not make the guard deny everything (ls still allows)"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: a failing awk extractor does not make the guard deny everything (ls still allows)"; echo "  Got: $GOT9870"
fi
rm -rf "$BADAWK9870"

echo ""
echo -e "${YELLOW}--- The heredoc span pass reads the command BEFORE heredoc masking (#17071) ---${NC}"
# =========================================================================
# #17071 — a quoted heredoc opened INSIDE the end-of-input body of an
# unterminated unquoted one is body text, not an opener
# =========================================================================
#
# `cat <<U`, newline, `cat <<'V'`, newline, `$( cp … <main>/pwned.txt )`,
# newline, `V`, with U never terminated: bash warns "here-document delimited
# by end-of-file" and reads EVERY later line as the body of U, expanding it
# because U's delimiter is unquoted -- so the `$( … )` on line 3 runs and the
# write lands in the main checkout (measured in a throwaway fixture). To bash
# the `cat <<'V'` line is body text, not a command.
#
# The guard's masker placed it as an opener line all the same: `<<U` had been
# dropped as an unterminated candidate (#5087 -- it masks nothing, since it
# may be a false opener), so `<<'V'` was placed on the next line, closed at
# the `V` line, and the quoted-delimiter branch blanked line 3 as V's inert
# body. The #8035 span pass (heredoc_unquoted_subst_spans()) received that
# same pre-masked buffer, so it saw only placeholder bytes, and the primary
# write scan never sees a command word inside `$( … )` at all. From a
# `.loom-managed` worktree cwd the write was ALLOWED.
#
# The rule now, in two parts. In the span pass an unterminated UNQUOTED
# opener is a block delimited by END OF INPUT, and its body is collected for
# live spans like a closed block's. And the span pass no longer reads the
# masked copy: extract_write_targets() / extract_rm_targets() are handed
# COMMAND_SPAN_SOURCE, the ask-scan copy taken BEFORE heredoc-body masking,
# so that body arrives unblanked. The masker itself is unchanged on purpose.
# Blanking less of COMMAND_ASK_SCAN would also show an inert quoted body to
# the pattern scans and to the cwd/variable trackers that read it -- after an
# unquoted FALSE opener, a quoted-body line `cd /tmp` would move the tracked
# cwd off the real one -- and it would be right to do so only when the first
# opener is a real one, which the quote-blind detector cannot tell.
#
# Consequences pinned below. The quoted-text and arithmetic-shift controls
# from the issue keep their verdicts: a later quoted heredoc's PLAIN body
# lines stay masked, and its `cd` line never reaches the cwd tracker. The one
# stated cost, fail-closed: after an unquoted false opener, a `$( … )` in a
# quoted heredoc body is scanned as code and can deny where bash writes
# nothing.
#
# Every expected verdict below was checked against real bash in a throwaway
# fixture. NOTHING IN THIS BLOCK EXECUTES -- each command is a string handed to
# the guard as JSON.
WT17071_REPO=$(make_wt_repo_linked)
WT17071_DIR="$WT17071_REPO/.loom/worktrees/issue-1"

# wt17071_deny_names <description> <command> <target> -- from the worktree
# cwd the command is DENIED and the deny names the write target: `write to
# '<target>' resolves to the main repository checkout` (the shape
# dq_deny_names pins in test-guard-destructive-dq-subst.sh).
wt17071_deny_names() {
    local output reason
    TOTAL=$((TOTAL + 1))
    output=$(run_guard_in_worktree "$2" "$WT17071_DIR") || true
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

# --- DENY: the live end-of-input body, wherever the quoted opener sits ------
wt17071_deny_names "write-confinement (#17071): an UNTERMINATED <<U followed by a quoted <<'V' on the NEXT line -- the \$( cp ) masked as V's body still denies, target named (the issue repro)" \
    "cat <<U
cat <<'V'
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
V" "$WT17071_REPO/pwned.txt"
assert_deny_in_worktree "write-confinement (#17071): the quoted opener two lines down, after a prose line -- cp denies" \
    "cat <<U
some prose
cat <<'V'
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
V" "$WT17071_DIR"
assert_deny_in_worktree "write-confinement (#17071): the backtick spelling of the span denies" \
    "cat <<U
cat <<'V'
\` cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" \`
V" "$WT17071_DIR"
assert_deny_in_worktree "write-confinement (#17071): a double-quoted later delimiter (<<\"V\") is placed the same way -- cp denies" \
    "cat <<U
cat <<\"V\"
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
V" "$WT17071_DIR"
assert_deny_in_worktree "write-confinement (#17071): a tab-stripping <<-U is the same unterminated unquoted opener -- cp denies" \
    "cat <<-U
cat <<'V'
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
V" "$WT17071_DIR"
assert_deny_in_worktree "write-confinement (#17071): a later opener fed to a shell interpreter (bash <<'V') is body text too -- cp denies" \
    "cat <<U
bash <<'V'
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
V" "$WT17071_DIR"
assert_deny_in_worktree "write-confinement (#17071): a later opener fed to a structured interpreter (python3 <<'V') likewise -- cp denies" \
    "cat <<U
python3 <<'V'
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
V" "$WT17071_DIR"
assert_deny_in_worktree "write-confinement (#17071): two quoted openers on later lines, both closed -- cp denies" \
    "cat <<U
cat <<'V'
cat <<'W'
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
W
V" "$WT17071_DIR"
assert_deny_in_worktree "write-confinement (#17071): a span AFTER the later opener's delimiter line is still the outer body -- cp denies" \
    "cat <<U
cat <<'V'
V
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )" "$WT17071_DIR"
assert_deny_in_worktree "write-confinement (#17071): mkdir -p inside the outer body denies" \
    "cat <<U
cat <<'V'
\$( mkdir -p \"$WT17071_REPO/pwned-dir\" )
V" "$WT17071_DIR"
# The rm scan reads the same span text (#8217). Its `rm -rf` gate has to look
# at the unmasked copy too, or the extraction is skipped before it starts.
assert_deny_in_worktree "rm-scope (#17071 via #8217): rm inside the outer body denies, although no rm is visible in the masked scan buffer" \
    "cat <<U
cat <<'V'
\$( rm -rf /opt/vendor )
V" "$WT17071_DIR"
# Both halves at once: a quoted opener on the opener's own line (#17062) and
# another one on the next line.
assert_deny_in_worktree "write-confinement (#17071): a quoted opener on the SAME line and another on the NEXT line -- cp denies" \
    "cat <<U <<'V'
cat <<'W'
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
W
V" "$WT17071_DIR"
# The ordering the #17071 thread asked for: the inner delimiter line sits
# BETWEEN the inner opener and the span.
assert_deny_in_worktree "write-confinement (#17071): same-line + next-line openers, the first delimiter line BEFORE the span -- cp denies" \
    "cat <<U <<'V'
cat <<'W'
V
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
W" "$WT17071_DIR"
assert_deny_in_worktree "rm-scope (#17071): same ordering with an rm span denies" \
    "cat <<U <<'V'
cat <<'W'
V
\$( rm -rf /opt/vendor )
W" "$WT17071_DIR"
# No inner heredoc at all: the end-of-input body is still the live body.
assert_deny_in_worktree "rm-scope (#17071): end-of-input body with no inner heredoc -- rm denies" \
    "cat <<U
then \$( rm -rf /opt/vendor ) runs" "$WT17071_DIR"
assert_deny_in_worktree "write-confinement (#17071): the unterminated <<U on a LATER line, after a closed quoted block -- cp denies" \
    "cat <<'A'
body of A
A
cat <<U
cat <<'V'
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
V" "$WT17071_DIR"

# --- ALLOW: single-quoted --body text that merely QUOTES the shape -----------
# bash runs nothing here. The span source must be literal-text redacted like
# the primary scan copy (judge finding on #17095), or the rm gate false-denies.
assert_allow_in_worktree "rm-scope (#17071, control): gh pr comment --body '...' quoting a heredoc + \$( rm -rf ) shape allows" \
    "gh pr comment 5 --body 'repro: cat <<U
\$( rm -rf /opt/vendor )
U'" "$WT17071_DIR"
assert_allow_in_worktree "rm-scope (#17071, control): create-issue.sh --body '...' quoting the same shape allows" \
    "./.loom/scripts/create-issue.sh --title t --body 'repro: cat <<U
\$( rm -rf /opt/vendor )
U'" "$WT17071_DIR"

# --- ALLOW: the quoted control keeps its verdict -----------------------------
# Real bash writes nothing here: U's delimiter is quoted, so its end-of-input
# body is literal and V never gets one.
assert_allow_in_worktree "write-confinement (#17071, control): the outer delimiter QUOTED, <<'U' unterminated -- the body is literal and the same \$( cp ) still allows" \
    "cat <<'U'
cat <<'V'
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
V" "$WT17071_DIR"
assert_allow_in_worktree "write-confinement (#17071, control): an unterminated <<\"U\" followed by <<'V' on the next line allows too" \
    "cat <<\"U\"
cat <<'V'
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
V" "$WT17071_DIR"
assert_allow_in_worktree "write-confinement (#17071, control): a backslash-escaped \\\$( ) in the outer body is literal text and allows" \
    "cat <<U
cat <<'V'
\\\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
V" "$WT17071_DIR"
assert_allow_in_worktree "write-confinement (#17071): a span writing INSIDE the acting worktree still allows" \
    "cat <<U
cat <<'V'
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_DIR/src/ok.txt\" )
V" "$WT17071_DIR"
assert_allow_in_worktree "write-confinement (#17071, control): an outer body with nothing that looks like a write still allows" \
    "cat <<U
cat <<'V'
just prose, nothing that writes
V" "$WT17071_DIR"
assert_allow_in_worktree "write-confinement (#17071, control): after a closed quoted block, a plain quoted heredoc is still placed and its body still allows" \
    "cat <<'A'
body of A
A
cat <<'V'
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
V" "$WT17071_DIR"

# --- UNCHANGED: a terminated first opener was never this bug -----------------
wt17071_deny_names "write-confinement (#17071 control): a TERMINATED <<U keeps its own verdict -- cp denies, target named (denied before the fix as well)" \
    "cat <<U
cat <<'V'
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
V
U" "$WT17071_REPO/pwned.txt"

# --- CONTROLS from the issue: only live spans are scanned, and the masker is
# --- left alone, so quoted text and arithmetic shifts keep their verdicts -----
# Real bash writes nothing but out.txt in the first three and nothing at all
# in the fourth: the `<<` on the first line is quoted text / an arithmetic
# shift, so the quoted heredoc after it is real and its body is inert. The
# masker still blanks that body (it cannot tell the false opener from a real
# one), so a plain write-idiom line in it is not scanned, and neither is a
# plain one in a REAL unterminated body.
assert_allow_in_worktree "write-confinement (#17071 control): a quoted-text false opener (\"shift a << b\") on an earlier line -- the next quoted heredoc's plain cp line stays masked and allows, as before" \
    "echo \"shift a << b\"
cat > out.txt <<'EOF'
cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\"
EOF" "$WT17071_DIR"
assert_allow_in_worktree "write-confinement (#17071 control): an arithmetic-shift false opener (\$(( a << b ))) on an earlier line -- the same plain cp line allows, as before" \
    "x=\$(( a << b ))
cat > out.txt <<'EOF'
cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\"
EOF" "$WT17071_DIR"
assert_allow_in_worktree "write-confinement (#17071 control): a plain write-idiom line in a REAL unterminated body is not a live span -- it stays masked and allows" \
    "cat <<U
cat <<'V'
cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\"
V" "$WT17071_DIR"
assert_allow_in_worktree "write-confinement (#17071 control): the same quoted heredoc with a \$( cp ) in its body and NO false opener allows" \
    "cat > out.txt <<'EOF'
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
EOF" "$WT17071_DIR"
# Why the masker is not asked to blank less: the cwd/variable trackers read
# the masked buffer. Had the quoted body been left visible after the false
# opener, its inert `cd /tmp` line would have moved the tracked cwd, and the
# relative cp after it would have been judged from /tmp and allowed. Real
# bash runs the cp from the worktree: it writes into the main checkout.
wt17071_deny_names "write-confinement (#17071 control): an arithmetic-shift false opener, a quoted heredoc whose body says cd /tmp, then a RELATIVE cp into the main checkout -- the cd line never reaches the cwd tracker, cp denies, target named" \
    "x=\$(( a << b ))
cat > out.txt <<'EOF'
cd /tmp
EOF
cp /tmp/loom-17071-src-$$ ../../../pwned.txt" "$WT17071_REPO/pwned.txt"
wt17071_deny_names "write-confinement (#17071 control): the same with a quoted-text false opener -- cp denies, target named" \
    "echo \"shift a << b\"
cat > out.txt <<'EOF'
cd /tmp
EOF
cp /tmp/loom-17071-src-$$ ../../../pwned.txt" "$WT17071_REPO/pwned.txt"

# --- STATED COST: fail-closed denies where bash writes nothing (pinned) ------
# Real bash writes nothing but out.txt: the heredoc body is quoted and inert.
# The unmasked copy hands its `$( … )` to the span pass, which reads only
# bodies of unquoted heredocs and takes the end-of-input body after the false
# opener for one. Possible false deny, never a missed one.
assert_deny_in_worktree "write-confinement (#17071, stated cost): an arithmetic-shift false opener on an earlier line leaves a \$( cp ) in the next quoted heredoc's body visible to the span pass -- denies although bash writes nothing" \
    "x=\$(( a << b ))
cat > out.txt <<'EOF'
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
EOF" "$WT17071_DIR"
assert_deny_in_worktree "write-confinement (#17071, stated cost): the same with a quoted-text false opener" \
    "echo \"shift a << b\"
cat > out.txt <<'EOF'
\$( cp /tmp/loom-17071-src-$$ \"$WT17071_REPO/pwned.txt\" )
EOF" "$WT17071_DIR"

rm -rf "$WT17071_REPO"

echo ""

# =========================================================================

print_summary
