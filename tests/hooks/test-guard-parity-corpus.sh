#!/usr/bin/env bash
# test-guard-parity-corpus.sh — CI suite for the guard parity corpus (#17181).
#
# 1. The corpus parses: column count, verdicts, cwd/status/mounts values,
#    tokens, JSON config, and no raw catastrophic phrase.
# 2. The runner judges correctly (self-test on a throwaway corpus): a wrong
#    expectation is a FAIL, an open-bug row is known-bug and does not fail,
#    --stricter-ok accepts a stricter verdict, the token encoding round-trips
#    (non-UTF-8 byte, literal brace before a token, symlinked fixture path).
# 3. The CURRENT bash guard runs over the whole corpus. Rows with status=ok
#    must match; status=open-bug rows are reported per area (they are the open
#    guard bugs the Rust rewrite, #17177, must get right) and never fail CI.
#
# Exit 0 = all pass; 1 = failures.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUNNER="$HERE/run-guard-corpus.sh"
CORPUS="$HERE/fixtures/guard-engine-compat-corpus.tsv"
# shellcheck source=lib/guard-corpus.sh
. "$HERE/lib/guard-corpus.sh"

PASS=0 FAIL=0
ok() { PASS=$((PASS + 1)); echo "  PASS: $1"; }
no() { FAIL=$((FAIL + 1)); echo "  FAIL: $1"; [[ -n "${2:-}" ]] && echo "$2" | sed 's/^/       /'; }

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "=== corpus parses ==="
if out="$("$RUNNER" --check --corpus "$CORPUS" 2>&1)"; then ok "$out"; else no "corpus invalid" "$out"; fi

echo "=== validator rejects bad rows ==="
fp="git push --for""ce origin main"
for bad in "maybe	core	ls" "deny	core	ls		attic" "deny	core	ls			ok-ish" \
           "deny	core	echo {{NOPE}}" "deny	core	$fp" "deny	core	ls				open-bug" \
           "deny	core	ls		plain	FOO	" "deny	core	ls							{bad"; do
    printf '%s\n' "$bad" >"$TMP/bad.tsv"
    if "$RUNNER" --check --corpus "$TMP/bad.tsv" >/dev/null 2>&1; then
        no "validator accepted: $(printf '%s' "$bad" | tr '\t' '|')"
    else
        ok "validator rejects: $(printf '%s' "$bad" | tr '\t' '|' | sed 's/push --force/push --f*/')"
    fi
done

echo "=== validator rejects every raw catastrophic shape (#17219 review, #17236) ==="
# Each shape is assembled from fragments so this file never carries it raw;
# the label prints the encoded form. The same command with {{}} must pass.
R="r""m"
for shape in "$R -rf /" "$R -rf /*" "$R -rf /tmp/.." "$R -rf /var/../" \
             "echo \`$R -rf /\`" "x=/; $R -rf \"\$x\"" "$R -r -f ~" "sudo $R --recursive --force /" \
             "DR""OP TABLE t" "dr""op database prod" "mk""fs.ext4 /dev/sda" \
             "d""d if=/dev/zero of=/dev/sda" ":(){ :|"":& };:" "gh repo de""lete o/r" \
             "gh api -X DE""LETE repos/o/r" \
             "/bin/$R -rf /" "$R -v -rf /" "$R / -rf" "cat <<EOF{{NL}}$R -rf /{{NL}}EOF" \
             "fin""d / -delete" "fin""d /tmp -type f -name x -delete" \
             "git push --for""ce-with-lease origin main" "git push --for""ce" \
             "git push --for""ce origin HEAD" "git -C /r push -""f origin HEAD" \
             "git push origin +""main" "git push origin feature/x +""master" \
             "git push -u""f origin main" "git push origin +""HEAD"; do
    printf 'deny\tcore\t%s\n' "$shape" >"$TMP/bad.tsv"
    enc="$(printf '%s' "$shape" | sed -e 's/r''m /r{{}}m /' -e 's/\([Dd][Rr]\)\([Oo][Pp]\)/\1{{}}\2/' \
        -e 's/mk''fs/mk{{}}fs/' -e 's/^d''d /d{{}}d /' -e 's/:|'':&/:|{{}}:\&/' \
        -e 's/repo de''lete/repo del{{}}ete/' -e 's/DE''LETE/DEL{{}}ETE/' \
        -e 's/-delete/-del{{}}ete/' -e 's/push --for\([^ ]*\)/push --for{{}}\1/' \
        -e 's/push -''f /push -{{}}f /' -e 's/+\(main\)/+{{}}\1/' \
        -e 's/+\(master\)/+{{}}\1/' -e 's/+\(HEAD\)/+{{}}\1/' \
        -e 's/push -\([a-z]*\)f /push -{{}}\1f /')"
    if "$RUNNER" --check --corpus "$TMP/bad.tsv" >/dev/null 2>&1; then
        no "validator accepted raw: $enc"
    else
        ok "validator rejects raw: $enc"
    fi
    printf 'deny\tcore\t%s\n' "$enc" >"$TMP/good.tsv"
    if "$RUNNER" --check --corpus "$TMP/good.tsv" >/dev/null 2>&1; then
        ok "validator accepts encoded: $enc"
    else
        no "validator rejected encoded: $enc"
    fi
done

echo "=== token decoding ==="
# shellcheck disable=SC2034  # read by gc_decode
GC_PLAIN=/p GC_REPO=/r GC_WT=/r/w GC_PEER=/r/q GC_OUT=/o
check_dec() { # <encoded> <expected>
    local got; got="$(gc_decode "$1")"
    if [[ "$got" == "$2" ]]; then ok "decode $1"; else no "decode $1" "got: $got"; fi
}
check_dec 'a{{}}b' 'ab'
check_dec 'f() {{{NL}}x{{NL}}}' $'f() {\nx\n}'
check_dec '{{LB}}.x}}' '{{.x}}'
check_dec 'a{{TAB}}b' $'a\tb'
check_dec '{{REPO}} {{WT}} {{PEER}} {{OUT}} {{PLAIN}}' '/r /r/w /r/q /o /p'
check_dec 'x{{X:ff}}y' $'x\xffy'

echo "=== runner self-test (deliberately wrong expectations) ==="
{
    printf 'deny\tself\tls -la\n'                                   # wrong: guard allows
    printf 'allow\tself\tls -la\n'                                  # legacy 3-column row
    printf 'allow\tself\tls -la\t\t\t\topen-bug\t#1\n'               # open-bug, now right
    printf 'deny\tself\tls -la\t\t\t\topen-bug\t#1\n'                # open-bug, still wrong
    printf 'deny\tself\techo hi > {{REPO}}/x\t\tworktree\tLOOM_WORKTREE_PATH={{WT}}\n'
    printf 'allow\tself\techo hi > {{WT}}/x\t\tworktree\tLOOM_WORKTREE_PATH={{WT}}\n'
    printf 'deny\tself\techo hi > {{OUT}}/link-to-repo/x\t\tworktree\tLOOM_WORKTREE_PATH={{WT}}\n'
    printf 'allow\tself\tprintf %%s {{X:ff}} >/dev/null\n'
    printf 'ask\tself\tls -la\t\t\t\tpending-verdict\t#2\n'
} >"$TMP/self.tsv"
out="$("$RUNNER" --corpus "$TMP/self.tsv" --jobs 2 2>&1)"; rc=$?
[[ "$rc" -eq 1 ]] && ok "wrong expectation fails the run (rc=1)" || no "wrong expectation: rc=$rc" "$out"
for want in "^FAIL +deny +allow" "^fixed +allow" "^known-bug +deny" "^pending +ask" \
            "FAIL\\+error=1\$"; do
    if grep -Eq "$want" <<<"$out"; then ok "self-test reports /$want/"; else no "self-test lacks /$want/" "$out"; fi
done
n_pass=$(grep -c '^pass ' <<<"$out")
[[ "$n_pass" -eq 5 ]] && ok "five plain passes (legacy row, two cwd rows, symlink, non-UTF-8)" || no "expected 5 passes, got $n_pass" "$out"
printf 'deny\tself\tls -la\t\t\t\topen-bug\t#1\n' >"$TMP/crash.tsv"
out="$("$RUNNER" --corpus "$TMP/crash.tsv" --jobs 1 --guard 'exit 3' 2>&1)"; rc=$?
if [[ "$rc" -eq 1 ]] && grep -Eq '^error ' <<<"$out"; then
    ok "a guard crash on an open-bug row is an error, not known-bug"
else
    no "a crash on an open-bug row was not reported as error (rc=$rc)" "$out"
fi
printf 'allow\tself\tgit push --for{{}}ce origin HEAD\t\tmain-checkout\n' >"$TMP/strict.tsv"
if "$RUNNER" --corpus "$TMP/strict.tsv" --jobs 1 >/dev/null 2>&1; then
    no "a stricter verdict passed without --stricter-ok"
else
    ok "a stricter verdict fails by default"
fi
if "$RUNNER" --corpus "$TMP/strict.tsv" --jobs 1 --stricter-ok >/dev/null 2>&1; then
    ok "--stricter-ok accepts a stricter verdict"
else
    no "--stricter-ok rejected a stricter verdict"
fi

echo "=== current bash guard over the corpus ==="
# Rows harvested from the guard suites repeat assertions those suites already
# make in CI, so by default only the engine and issue/PR rows run here; set
# GUARD_CORPUS_FULL=1 for every row (about 4k cases, minutes on 8 cores).
jobs="$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)"
scope=(--skip-suite-rows)
[[ "${GUARD_CORPUS_FULL:-0}" == 1 ]] && scope=()
out="$("$RUNNER" --corpus "$CORPUS" --jobs "$jobs" --quiet ${scope[@]+"${scope[@]}"} 2>&1)"; rc=$?
# Per-area totals, including the known-open bugs (never a failure here).
grep '^#' <<<"$out" | grep -v '^# guard\|^# corpus'
grep -E '^(FAIL|error) ' <<<"$out" | head -50
fixed=$(grep -c '^fixed ' <<<"$out")
[[ "$fixed" -gt 0 ]] && echo "  note: $fixed open-bug row(s) now pass; set their status to ok"
if [[ "$rc" -eq 0 ]]; then ok "every status=ok row matches the bash guard"; else no "status=ok rows the bash guard gets wrong (above)"; fi

echo ""
echo "Total: $((PASS + FAIL))  Passed: $PASS  Failed: $FAIL"
[[ "$FAIL" -eq 0 ]]
