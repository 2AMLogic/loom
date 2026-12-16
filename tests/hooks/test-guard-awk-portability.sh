#!/usr/bin/env bash
# test-guard-awk-portability.sh - static pin on the awk subset the guard uses.
#
# Every ubuntu CI leg runs gawk, so a shape only the one-true-awk (Apple's awk
# on macOS) rejects passes each gate here and then dies on the macos-latest
# leg of ci-daily -- where it does not merely fail a suite: the awk call exits
# before reading a line, the caller prints nothing, and the hook's silence
# reads as allow. Two such shapes reached main within a week (#16172):
#
#   - a newline in a -v value ("awk: newline in string"): the shell-word list
#     of resolve_primary_mutations(). Pinned at RUNTIME by
#     tests/hooks/test-guard-destructive-primary-checkout.sh, which shadows
#     `awk` with that one BSD rule and so is red on Linux against the old
#     guard.
#
#   - a bare `/` inside a bracket expression of a regex LITERAL
#     ("awk: nonterminated character class"): `/^[A-Za-z0-9_./+@%,:?~-]+.../`.
#     gawk and mawk forgive it; the one-true-awk's lexer ends the literal at
#     that `/`. This one took every rm-scope suite out on the macOS leg while
#     every guard suite stayed green on ubuntu.
#
# A lexer cannot be shadowed faithfully from PATH, so the second shape is
# pinned here on the SOURCE instead: scan the guard for regex literals in
# awk patterns and expressions. A bracket expression carrying an unescaped
# `/` fails the suite. Escaping it (`\/`) preserves the character set in
# gawk, mawk and the one-true-awk, so the
# repair is neutral on ubuntu. A shell comment that happens to spell the shape
# trips the check too; reword the comment rather than loosening this.
#
# Hermetic: no network, no forge. Reads the guard as text and never runs it,
# so it needs none of the guard harness.
#
# Usage: ./tests/hooks/test-guard-awk-portability.sh

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
GUARD="${LOOM_GUARD_OVERRIDE:-$REPO_ROOT/defaults/hooks/guard-destructive-generic.sh}"
# The installed copy consumers actually run; a tracked mirror in this repo.
MIRROR="$REPO_ROOT/.loom/hooks/guard-destructive-generic.sh"

RED='\033[0;31m'
GREEN='\033[0;32m'
NC='\033[0m'
PASS=0
FAIL=0

check() {   # <description> <expected> <actual>
  local desc="$1" expected="$2" actual="$3"
  if [[ "$expected" == "$actual" ]]; then
    echo -e "  ${GREEN}PASS${NC}: $desc"
    PASS=$((PASS + 1))
  else
    echo -e "  ${RED}FAIL${NC}: $desc (expected '$expected', got '$actual')"
    FAIL=$((FAIL + 1))
  fi
}

# A regex literal is a run of: an ordinary character that is neither `/` nor
# `\`, a backslash pair (`\/`, `\(`, `\\`...), or a COMPLETE earlier bracket
# expression (so only the bracket under test is entered). The defect is an
# OPEN bracket followed by a bare `/`. A leading `]` (after an optional
# negation) is a member, including in complete brackets before the bad one.
ITEM='(\[:[a-z]+:\]|[^]/\\]|\\.)'
CLASS_START='\[\^?]?'
# A rule can start on the same line as the shell's opening quote. Within
# awk, a literal can also be an operand, e.g. after =, return, ? or :.
KEYWORD='(^|[^[:alnum:]_])(return|print|printf|exit)'
INTRO="(^|['~(,!=?:;{]|&&|\|\||awk[[:space:]]+\"|$KEYWORD)[[:space:]]*/"
BODY='([^/\\[]|\\.|'"${CLASS_START}${ITEM}"'*\])*'
BAD_LITERAL="${INTRO}${BODY}${CLASS_START}${ITEM}*/"

# Keep grep's output (count or numbered lines). Only exit 1 means no match.
scan() {
    local format="$1" file="$2" status=0
    if [[ ! -f "$file" || ! -r "$file" ]]; then
        echo "expected a readable regular file: $file" >&2
        return 2
    fi
    LC_ALL=C grep -E "$format" "$BAD_LITERAL" "$file" || status=$?
    if (( status > 1 )); then
        echo "could not scan $file (grep exited $status)" >&2
        return "$status"
    fi
}

# BWK awk checks the sum of formal parameters and supplied arguments at call
# time. More than 50 formals fails even with no supplied arguments. The macOS
# dq-subst suite exercises real calls, including the nine-argument eval path.
overlong_declarations() {
    awk '
        /^[[:blank:]]*function[[:blank:]]+[[:alnum:]_]+[[:blank:]]*\(/ {
            name = $2
            sub(/\(.*/, "", name)
            sub(/^[^(]*\(/, "")
            commas = 0
            do {
                sub(/#.*/, "")
                closed = sub(/\).*/, "")
                commas += gsub(/,/, "")
            } while (!closed && (getline > 0))
            if (commas >= 50) print name, commas + 1
        }
    ' "$1"
}

echo ""
echo -e "=== Testing guard-destructive.sh awk portability (static) ==="
echo ""

# The shape must be found where it exists: a fixture carrying exactly the two
# guards that reached main, so a later edit to the pattern cannot make this
# suite agree with a regression it was written to catch (#15512's device).
FIXTURE="$(mktemp -d 2>/dev/null || mktemp -d -t loom-awk-portability)"
trap 'rm -rf "$FIXTURE"' EXIT
cat >"$FIXTURE/fixture.awk" <<'EOF'
                    if (seg ~ /^[A-Za-z0-9_./+@%,:?~-]+[ \t]*\(\)[ \t]*[\{(]/) lead++
                    sub(/^function[ \t]+[A-Za-z0-9_./+@%,:?~-]+([ \t]*\(\))?[ \t]*[\{(][ \t]*/, "", seg)
EOF
count=$(scan -c "$FIXTURE/fixture.awk")
check "the pattern finds the bracketed-/ literal that broke the macOS leg (#16172)" \
    "2" "$count"
# One form per line, each rejected by the one-true-awk on its own (Judge, #16297),
# so each line must match by itself.
cat >"$FIXTURE/forms.awk" <<'EOF'
    $0 ~ /[/ab]/
    $0 ~ /[^/ab]/
    $0 ~ /[[:alpha:]/]/
    match($0, /[a/b]/)
    split($0, a, /[a/b]/)
    /^[/]/ { n++ }
    in_build && /^[ \t]*[/]/ { n++ }
    /^[/]/ || $1 == "x" { n++ }
    ! /^[/]/ { n++ }
    awk '/[a/b]/ { print }'
    awk "/[a/b]/ { print }"
    { x = /[a/b]/ }
    function f() { return /[a/b]/ }
    { x = $1 ? /[a/b]/ : 0 }
    { x = $1 ? 0 : /[a/b]/ }
    $0 ~ /[]a/b]/
    $0 ~ /[^]a/b]/
    $0 ~ /[]a][b/c]/
EOF
count=$(scan -c "$FIXTURE/forms.awk")
check "the pattern finds every unsafe literal in the shell and awk forms" "18" "$count"
cat >"$FIXTURE/fixed.awk" <<'EOF'
                    if (seg ~ /^[A-Za-z0-9_.\/+@%,:?~-]+[ \t]*\(\)[ \t]*[\{(]/) lead++
                    sub(/^function[ \t]+[A-Za-z0-9_.\/+@%,:?~-]+([ \t]*\(\))?[ \t]*[\{(][ \t]*/, "", seg)
                    if (x ~ /a[0-9]+\/b/) y++
                    if (x ~ /^\/usr\/local\//) z++
                    if ($0 ~ /[\/ab]/) y++
                    if ($0 ~ /[^\/ab]/) y++
                    if ($0 ~ /[[:alpha:]\/]/) y++
                    if (match($0, /[a\/b]/)) y++
                    n = split($0, a, /[a\/b]/)
                    if ($0 ~ /[[:alpha:]]\/x/) y++
    /^[ \t]*[\/]/ { n++ }
    in_build && /^[ \t]*target-dir[ \t]*=/ {
    awk '/[a\/b]/ { print }'
    awk "/[a\/b]/ { print }"
    { x = /[a\/b]/ }
    function f() { return /[a\/b]/ }
    { x = $1 ? /[a\/b]/ : /[c\/d]/ }
    $0 ~ /[]a\/b]/
    $0 ~ /[^]a\/b]/
    $0 ~ /[]a][b\/c]/
    $0 ~ /[]a]/
    { print "/[a/b]" }
EOF
count=$(scan -c "$FIXTURE/fixed.awk")
check "and accepts the escaped form, a bracket that closes before the slash, escaped slashes outside brackets, and a pattern-position rule" \
    "0" "$count"

# Include a wrapped parameter list and commas in a comment and function body.
awk 'BEGIN {
    for (n = 50; n <= 51; n++) {
        printf "function f%d(p1", n
        for (i = 2; i <= n; i++) printf ",%sp%d", (i == 2 ? " # comment,\n  " : " "), i
        print ") { f(a,b) }"
    }
}' > "$FIXTURE/arity.awk"
hits=$(overlong_declarations "$FIXTURE/arity.awk")
check "only a declaration over 50 formal parameters is reported" "f51 51" "$hits"

for file in "$GUARD" "$MIRROR"; do
    hits=$(overlong_declarations "$file")
    check "${file#"$REPO_ROOT"/}: awk declarations fit the 50-formal-parameter limit" "" "$hits"
    hits=$(scan -n "$file")
    if [[ -z "$hits" ]]; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: ${file#"$REPO_ROOT"/}: no regex literal carries a bare / inside a bracket expression"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: ${file#"$REPO_ROOT"/}: a regex literal carries a bare / inside a bracket expression -- the one-true-awk (macOS) ends the literal there"
        echo "$hits" | sed 's/^/       /' | cut -c1-160
    fi
done

echo ""
echo "========================================="
echo -e "Results: ${PASS} passed, ${FAIL} failed"
echo "========================================="
[[ "$FAIL" -eq 0 ]] || exit 1
