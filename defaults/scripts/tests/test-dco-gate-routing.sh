#!/usr/bin/env bash
# test-dco-gate-routing.sh - Regression test for issue #16732.
#
# Builder's PR handoff and Doctor's fix pass route a PR to `loom:operator`
# only when the base branch's required check is a DCO gate on EVIDENCE — a run
# of that required context served by the DCO App, or one that failed on a commit
# with no `Signed-off-by:` trailer while naming the sign-off — never on a name
# like `signoff`. In the chip-design repos `signoff` is the GitHub Actions job
# that re-runs DRC / LVS, and it passes commits with no trailer; routing on the
# name parked every changes-requested PR there on `loom:operator` with Judge's
# finding unfixed (2AMLogic/gf180-buck#313).
#
# Runs the decision block shipped in defaults/docs/commit-signoff.md against
# the issue's two fixtures in their real API shapes (gf180-buck: required
# `signoff` passed at 11a4ab8, no trailer -> proceed; safehouse: required
# `sign-off check` failed at 4edf5ac on step "Verify Signed-off-by on every
# commit" -> operator), plus every other row the guide's evidence table
# promises. The forge read is replaced by a `gh` function that serves fixture
# files and runs the block's own `--jq` program over them. Hermetic: file
# reads, jq, one temp dir. No `set -o pipefail` on purpose (#7790).
#
# Usage:
#   ./.loom/scripts/tests/test-dco-gate-routing.sh

set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"

# Subjects ship into an installed repo too: resolve the installed copy first,
# falling back to the defaults/ source tree (#6194).
if [[ -d "$REPO_ROOT/.claude/commands/loom" ]]; then
    ROLE_DIR="$REPO_ROOT/.claude/commands/loom"
else
    ROLE_DIR="$REPO_ROOT/defaults/.claude/commands/loom"
fi
if [[ -d "$REPO_ROOT/.loom/docs" ]]; then
    DOCS="$REPO_ROOT/.loom/docs"
else
    DOCS="$REPO_ROOT/defaults/docs"
fi
if [[ -d "$REPO_ROOT/.agents/skills" ]]; then
    SKILLS="$REPO_ROOT/.agents/skills"
else
    SKILLS="$REPO_ROOT/defaults/.agents/skills"
fi

GUIDE="$DOCS/commit-signoff.md"
DOCTOR="$ROLE_DIR/doctor.md"
BUILDER_PR="$ROLE_DIR/builder-pr.md"
DOCTOR_SKILL="$SKILLS/loom-doctor/SKILL.md"
BUILDER_PR_SKILL="$SKILLS/loom-builder-pr/SKILL.md"

source "$SCRIPT_DIR/lib/assert.sh"

command -v jq >/dev/null || { echo "jq required" >&2; exit 1; }
for f in "$GUIDE" "$DOCTOR" "$BUILDER_PR"; do
    [[ -f "$f" ]] || { echo "missing $f" >&2; exit 1; }
done

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
FX="$TMP/fx"

# Extract the one decision block: the bash fence under "### Decision block".
awk '
    /^### Decision block/ { in_sec = 1 }
    in_sec && /^## / { exit }
    in_sec && /^```bash/ { in_blk = 1; next }
    in_sec && in_blk && /^```$/ { exit }
    in_sec && in_blk { print }
' "$GUIDE" > "$TMP/dco-gate.sh"
[[ -s "$TMP/dco-gate.sh" ]] || { echo "could not extract the decision block from $GUIDE" >&2; exit 1; }

# The forge read, replaced: `gh api <url> --jq <program>` answers from a
# fixture file keyed by the url's route and runs the program over it. A route
# with no fixture file is a failed read (empty output, like `2>/dev/null`).
fixture_key() { # <url>
    local url="${1#repos/*/*/}" rest
    case "$url" in
        rules/branches/*) echo rules ;;
        branches/*/protection/required_status_checks) echo protection ;;
        commits\?sha=*) echo base ;;
        commits/*/check-runs*) rest="${url#commits/}"; echo "runs/${rest%%/*}" ;;
        commits/*) rest="${url#commits/}"; [[ "$rest" != */* ]] && echo "commits/$rest" ;;
        actions/jobs/*) echo "jobs/${url##*/}" ;;
        check-runs/*/annotations) rest="${url#check-runs/}"; echo "annotations/${rest%%/*}" ;;
    esac
}
export -f fixture_key
export FX
gh() {
    local url="" prog="" a key
    while (($#)); do
        a="$1"
        case "$a" in
            --jq) shift; prog="${1-}" ;;
            -*) ;;
            *) url="$a" ;;
        esac
        shift
    done
    key="$(fixture_key "$url")"
    [[ -n "$key" && -f "$FX/$key" ]] || return 1
    jq -r "${prog:-.}" "$FX/$key"
}
export -f gh

run_block() { (cd "$TMP" && BASE="${BASE:-main}" bash "$TMP/dco-gate.sh" 2>&1); }

# --- fixture builders (the real API shapes) ---
rule() { # <context>...: a ruleset requiring these contexts, all from GitHub Actions (integration 15368)
    jq -nc --args '$ARGS.positional | map({context:., integration_id:15368}) | [{type:"required_status_checks", parameters:{required_status_checks:.}}]' "$@"
}
commit() { # <sha> <parents> <message>
    jq -nc --arg sha "$1" --argjson n "$2" --arg m "$3" '{sha:$sha, parents:[range($n)|{}], commit:{message:$m}}'
}
runs() { # <name> <app-slug> <conclusion|-> <run-id>   ("-" = not concluded yet)
    jq -nc --arg name "$1" --arg app "$2" --arg c "$3" --argjson id "$4" \
        '{check_runs:[{name:$name, app:{slug:$app}, conclusion:(if $c=="-" then null else $c end), id:$id,
          details_url:("https://github.com/2AMLogic/x/actions/runs/1/job/" + ($id|tostring))}]}'
}
put() { # <route-key> <json> — a fixture must parse: a typo would otherwise read as a failed forge call
    jq -e . >/dev/null 2>&1 <<<"${2-}" || { echo "invalid fixture JSON for '$1': ${2-}" >&2; exit 1; }
    mkdir -p "$FX/$(dirname "$1")"; printf '%s\n' "${2-}" >"$FX/$1"
}
scenario() { rm -rf "$FX"; mkdir -p "$FX"; }

GF_HEAD=11a4ab8fdd271a69a925f8fb1148bfd09afda260
GF_HEAD_RUN=144514337380
GF_BASE1=69166f64f644083bd93a0eb5308636538c357753
GF_BASE2=b68e804d8ba1d3a0b899d7f27ed046a82a024e03
GF_BASE1_RUN=144164022787
GF_MSG="Check the docs staging helper introduced by the Loom resync"
GF_STEPS='{"steps":[{"name":"Run actions/checkout@v4","conclusion":"success"},{"name":"Re-run klt signoff and compare against the committed record","conclusion":"failure"}]}'
EXIT_ONE='[{"annotation_level":"warning","message":"Node.js 20 is deprecated."},{"annotation_level":"failure","message":"Process completed with exit code 1."}]'
SH_HEAD=4edf5ac6f331a7c73b6a5a1cb1b0acd121dfd73d
SH_RUN=142405022375
SH_MSG="feat(tts): speak an agent's reply as a voice message via a local [tts] engine"
SH_STEPS='{"steps":[{"name":"Set up job","conclusion":"success"},{"name":"Verify Signed-off-by on every commit","conclusion":"failure"}]}'
MERGE=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
SIGNED=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
UNSIGNED=cccccccccccccccccccccccccccccccccccccccc

verdict() { # <output> -> the token after DCO_GATE=
    local v
    v="$(grep -m1 '^DCO_GATE=' <<<"$1")"
    echo "${v#DCO_GATE=}" | cut -d' ' -f1
}

echo "The issue's two fixtures:"
scenario
put rules "$(rule signoff)"
put "commits/$GF_HEAD" "$(commit "$GF_HEAD" 1 "$GF_MSG")"
put "runs/$GF_HEAD" "$(runs signoff github-actions success "$GF_HEAD_RUN")"
put base '[]'
out="$(HEAD_SHA="$GF_HEAD" run_block)"
assert_eq proceed "$(verdict "$out")" "gf180-buck #313, Doctor time: required 'signoff' PASSED at a trailer-less head -> not routed"
case "$out" in *"passed on $GF_HEAD"*) pass "gf180-buck: the verdict cites the passing trailer-less commit" ;; *) fail "gf180-buck: verdict lacks the pass evidence: $out" ;; esac
[[ "$(grep -c '^DCO_GATE=' <<<"$out")" -eq 1 ]] && pass "the block prints exactly one DCO_GATE line" || fail "expected one DCO_GATE line: $out"

scenario
put rules "$(rule "sign-off check")"
put "commits/$SH_HEAD" "$(commit "$SH_HEAD" 1 "$SH_MSG")"
put "runs/$SH_HEAD" "$(runs "sign-off check" github-actions failure "$SH_RUN")"
put "jobs/$SH_RUN" "$SH_STEPS"
put "annotations/$SH_RUN" "$EXIT_ONE"
put base '[]'
out="$(HEAD_SHA="$SH_HEAD" run_block)"
assert_eq operator "$(verdict "$out")" "safehouse, Doctor time: required 'sign-off check' FAILED on a trailer-less commit -> routed"
case "$out" in *"failed on $SH_HEAD"*"Verify Signed-off-by"*) pass "safehouse: the verdict cites the failed commit and the step that names the trailer" ;; *) fail "safehouse: verdict lacks its evidence: $out" ;; esac

echo "Builder time (the PR's own checks have not run yet):"
scenario
put rules "$(rule signoff)"
put base "$(jq -nc --arg a "$GF_BASE1" --arg b "$GF_BASE2" '[$a,$b] | map({sha:., parents:[{}], commit:{message:"chore(loom): resync installed Loom"}})')"
put "runs/$GF_BASE1" "$(runs signoff github-actions success "$GF_BASE1_RUN")"
put "runs/$GF_BASE2" "$(runs signoff github-actions success 1)"
out="$(run_block)"
assert_eq proceed "$(verdict "$out")" "gf180-buck, Builder time: base history carries a trailer-less pass -> not routed"
case "$out" in *"passed on $GF_BASE1"*) pass "Builder time: the base branch's most recent trailer-less commit is the evidence" ;; *) fail "Builder time: expected the base pass: $out" ;; esac

scenario
put rules "$(rule "sign-off check")"
put "commits/$SH_HEAD" "$(commit "$SH_HEAD" 1 "$SH_MSG")"
put "runs/$SH_HEAD" "$(runs "sign-off check" github-actions - "$SH_RUN")"
put base '[]'
out="$(HEAD_SHA="$SH_HEAD" run_block)"
assert_eq proceed "$(verdict "$out")" "a required DCO job with no concluded run yet -> not routed (the failed run routes the next pass)"

echo "The rest of the evidence table:"
scenario
put rules "$(rule DCO)"
put "commits/$GF_HEAD" "$(commit "$GF_HEAD" 1 "An unsigned commit")"
put "runs/$GF_HEAD" "$(runs DCO dco failure 1)"
put base '[]'
out="$(HEAD_SHA="$GF_HEAD" run_block)"
assert_eq operator "$(verdict "$out")" "a required context served by the DCO App (app slug 'dco') -> routed"
case "$out" in *"DCO App"*) pass "the verdict names the DCO App" ;; *) fail "verdict lacks the DCO App evidence: $out" ;; esac

scenario
put rules "$(rule "sign-off check")"
put "commits/$SH_HEAD" "$(commit "$SH_HEAD" 1 "$SH_MSG")"
put "runs/$SH_HEAD" "$(runs "sign-off check" github-actions failure "$SH_RUN")"
put "jobs/$SH_RUN" '{"steps":[{"name":"DCO check","conclusion":"failure"}]}'
put "annotations/$SH_RUN" "$EXIT_ONE"
put base '[]'
out="$(HEAD_SHA="$SH_HEAD" run_block)"
assert_eq operator "$(verdict "$out")" "a failed step named for DCO, with annotations that say only 'exit code 1' -> routed"

scenario
put rules "$(rule signoff)"
put "commits/$GF_HEAD" "$(commit "$GF_HEAD" 1 "Add the comparator")"
put "runs/$GF_HEAD" "$(runs signoff github-actions failure "$GF_HEAD_RUN")"
put "jobs/$GF_HEAD_RUN" "$GF_STEPS"
put "annotations/$GF_HEAD_RUN" "$EXIT_ONE"
put base '[]'
out="$(HEAD_SHA="$GF_HEAD" run_block)"
assert_eq proceed "$(verdict "$out")" "a chip-design 'signoff' job failing on a step that never names the sign-off (DRC) -> not routed"
case "$out" in *"failed on $GF_HEAD without naming the sign-off"*) pass "the verdict records the failure it declined to read as DCO" ;; *) fail "verdict lacks the failure note: $out" ;; esac

scenario
put rules "$(rule signoff)"
put "commits/$GF_HEAD" "$(commit "$GF_HEAD" 1 "Add the comparator")"
put "runs/$GF_HEAD" "$(runs signoff github-actions failure "$GF_HEAD_RUN")"
put "jobs/$GF_HEAD_RUN" "$GF_STEPS"
put base "[$(commit "$GF_BASE1" 1 "chore(loom): resync installed Loom")]"
put "runs/$GF_BASE1" "$(runs signoff github-actions success "$GF_BASE1_RUN")"
out="$(HEAD_SHA="$GF_HEAD" run_block)"
assert_eq proceed "$(verdict "$out")" "a pass outranks a failure: the head's DRC failure does not route once a trailer-less commit passed"
case "$out" in *"passed on $GF_BASE1"*) pass "the pass on the base branch is the evidence" ;; *) fail "expected the base pass: $out" ;; esac

scenario
put rules "$(rule "sign-off check")"
put "commits/$SIGNED" "$(commit "$SIGNED" 1 $'Human work\n\nSigned-off-by: Human <h@example.com>')"
put base "$(jq -nc --arg m "$MERGE" --arg s "$SIGNED" --arg u "$UNSIGNED" \
    '[{sha:$m, parents:[{},{}], commit:{message:"Merge pull request #1"}}, {sha:$s, parents:[{}], commit:{message:"Signed work\n\nSigned-off-by: Human <h@example.com>"}}, {sha:$u, parents:[{}], commit:{message:"Agent work"}}]')"
put "runs/$MERGE" "$(runs "sign-off check" github-actions success 1)"
put "runs/$SIGNED" "$(runs "sign-off check" github-actions success 2)"
put "runs/$UNSIGNED" "$(runs "sign-off check" github-actions failure "$SH_RUN")"
put "jobs/$SH_RUN" "$SH_STEPS"
put "annotations/$SH_RUN" "$EXIT_ONE"
out="$(HEAD_SHA="$SIGNED" run_block)"
assert_eq operator "$(verdict "$out")" "a signed head and passing merge/signed commits are not sampled; the trailer-less failure still routes"
case "$out" in *"failed on $UNSIGNED"*) pass "only the trailer-less non-merge commit is read" ;; *) fail "sampled the wrong commit: $out" ;; esac

scenario
put rules "$(rule signoff)"
put "commits/$SIGNED" "$(commit "$SIGNED" 1 $'Human work\n\nSigned-off-by: Human <h@example.com>')"
put "runs/$SIGNED" "$(runs signoff github-actions success 3)"
put base "$(jq -nc --arg m "$MERGE" '[{sha:$m, parents:[{},{}], commit:{message:"Merge pull request #1"}}]')"
put "runs/$MERGE" "$(runs signoff github-actions success 4)"
out="$(HEAD_SHA="$SIGNED" run_block)"
assert_eq proceed "$(verdict "$out")" "a signed head and a merge-only history leave no trailer-less commit to read -> not routed"

echo "A name alone never routes:"
scenario
put rules "$(rule ci lint)"
put base '[]'
out="$(run_block)"
assert_eq proceed "$(verdict "$out")" "no required check named dco/sign-off -> not routed"
case "$out" in *"no required check on main is named"*) pass "the verdict says why" ;; *) fail "verdict lacks its reason: $out" ;; esac

scenario
put rules '[]'
put protection '{"strict":false,"contexts":["DCO"],"checks":[{"context":"DCO","app_id":12345}],"url":"https://api.github.com/repos/2AMLogic/x/branches/main/protection/required_status_checks"}'
put "commits/$GF_HEAD" "$(commit "$GF_HEAD" 1 "An unsigned commit")"
put "runs/$GF_HEAD" "$(runs DCO dco failure 5)"
put base '[]'
out="$(HEAD_SHA="$GF_HEAD" run_block)"
assert_eq operator "$(verdict "$out")" "classic branch protection (no ruleset) is read too -> routed"

scenario
put rules "$(rule signoff)"
put base '[]'
out="$(run_block)"
assert_eq proceed "$(verdict "$out")" "a required name with no trailer-less commit to read -> not routed"

echo "The rule is defined once:"
for pair in "$DOCTOR|$DOCTOR_SKILL" "$BUILDER_PR|$BUILDER_PR_SKILL"; do
    src="${pair%%|*}"; skill="${pair##*|}"
    name="$(basename "$src")"
    for f in "$src" "$skill"; do
        [[ -f "$f" ]] || { fail "$f missing"; continue; }
        if grep -q 'DCO_GATE=operator' "$f"; then pass "$(basename "$(dirname "$f")")/$(basename "$f"): names the DCO_GATE=operator verdict"
        else fail "$(basename "$f"): does not route on DCO_GATE=operator"; fi
        if grep -q 'commit-signoff.md' "$f"; then pass "$(basename "$f"): points at the shared guide"
        else fail "$(basename "$f"): does not reference commit-signoff.md"; fi
        if grep -q 'sign-?off' "$f"; then fail "$(basename "$f"): still carries the name-only match 'sign-?off'"
        else pass "$(basename "$f"): no name-only 'sign-?off' rule"; fi
        if grep -q 'dco_gate()' "$f"; then fail "$(basename "$f"): inlines its own copy of the decision block"
        else pass "$(basename "$f"): leaves the block to the guide"; fi
    done
    if [[ -f "$skill" ]]; then
        assert_eq "$(grep 'DCO_GATE' "$src")" "$(grep 'DCO_GATE' "$skill")" "$name skill carries the source prompt's DCO_GATE lines"
    fi
done
assert_eq 1 "$(grep -c '^dco_gate()' "$GUIDE")" "the guide defines the decision block exactly once"
grep -qF '(.parents | length) > 1' "$TMP/dco-gate.sh" && pass "the block skips merge commits" || fail "the block no longer skips merge commits"
grep -qF 'split("\n") | any(.[]; test("^signed-off-by:"; "i"))' "$TMP/dco-gate.sh" && pass "the block reads the trailer per message line" || fail "the block's trailer read changed"

echo "================================"
echo "Tests run:    $TESTS_RUN"
echo -e "Tests passed: ${GREEN}${TESTS_PASSED}${NC}"
if [[ $TESTS_FAILED -gt 0 ]]; then
    echo -e "Tests failed: ${RED}${TESTS_FAILED}${NC}"
    exit 1
fi
echo "All tests passed"
exit 0
