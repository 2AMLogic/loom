#!/usr/bin/env bash
# test-champion-epic-child-discovery.sh - Regression test for issue #10935
#
# THE FAILURE MODE THIS GUARDS AGAINST
#
# Champion's "epic looks complete, close?" check sized an epic from
# discover_epic_children, which (1) never read the `<!-- loom:parent #N -->`
# marker or the epic's park record, (2) turned a failed read into "no children"
# (`|| echo '[]'`), and (3) cut the task list at 40 refs silently. An open child
# was missed (sky130-sar-adc#23 / #103) and the epic was escalated with a bare
# loom:operator. This extracts the real function from champion-common.md and
# runs it against a stubbed `gh`.
#
# Hermetic: no forge/network.

set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
if [[ -d "$REPO_ROOT/.claude/commands/loom" ]]; then
    ROLE_DIR="$REPO_ROOT/.claude/commands/loom"
else
    ROLE_DIR="$REPO_ROOT/defaults/.claude/commands/loom"
fi
COMMON="$ROLE_DIR/champion-common.md"
EPIC="$ROLE_DIR/champion-epic.md"

RED='\033[0;31m'; GREEN='\033[0;32m'; NC='\033[0m'
TESTS_RUN=0; TESTS_FAILED=0
pass() { TESTS_RUN=$((TESTS_RUN + 1)); echo -e "  ${GREEN}PASS${NC}: $1"; }
fail() { TESTS_RUN=$((TESTS_RUN + 1)); TESTS_FAILED=$((TESTS_FAILED + 1)); echo -e "  ${RED}FAIL${NC}: $1"; }
eq() { if [[ "$2" == "$3" ]]; then pass "$1"; else fail "$1 (got '$2', want '$3')"; fi; }
check() { if grep -qF -- "$3" "$2"; then pass "$1"; else fail "$1 (missing: $3)"; fi; }

TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT

# Pull the function body out of the first bash block that defines it.
awk '/^discover_epic_children\(\) \{/{f=1} f{print} f&&/^\}/{exit}' "$COMMON" > "$TMP/fn.sh"
[[ -s "$TMP/fn.sh" ]] || { echo "FAIL: discover_epic_children not found in $COMMON"; exit 1; }

# Stub gh. Scenario knobs (env): FAIL_LIST=1 (issue list fails), FAIL_VIEW=<n>
# (view of that issue fails), BIG_TASKLIST=1 (epic body has 120 task refs),
# BIG_PAGE=1 (full 500-row loom:epic-phase page), PHASE_FIXTURE=<json file>
# (`loom:epic-phase` rows [{number,state,body,title,labels}], served the way gh
# serves a real list: --label keeps only rows carrying that label, --json
# projects only the requested fields), WEAK_FIXTURE=<json file> (rows the
# `Epic #23` search may return, served the way GitHub's `in:` qualifier narrows
# a search: a row matches when its title or its body names the epic, whichever
# of the two the query asks for), GH_CALL_LOG=<file> (one line per call).
cat > "$TMP/gh" <<'STUB'
#!/usr/bin/env bash
args="$*"
[[ -n "${GH_CALL_LOG:-}" ]] && echo "$1" >> "$GH_CALL_LOG"
jqexpr=""; prev=""
for a in "$@"; do [[ "$prev" == "--jq" ]] && jqexpr="$a"; prev="$a"; done
emit() { if [[ -n "$jqexpr" ]]; then printf '%s' "$1" | jq -rc "$jqexpr"; else printf '%s' "$1"; fi; }
case "$1 $2" in
  "api repos/o/r/issues/23/sub_issues") echo "gh: Not Found (HTTP 404)" >&2; exit 1 ;;
  "issue list")
    [[ -n "${FAIL_LIST:-}" ]] && { echo "rate limited" >&2; exit 1; }
    label=""; fields=""; prev=""
    for a in "$@"; do
      [[ "$a" == --label=* ]] && label="${a#--label=}"
      [[ "$prev" == "--json" ]] && fields="$a"
      prev="$a"
    done
    case "$args" in
      *'loom:epic-phase'*)
        if [[ -n "${BIG_PAGE:-}" ]]; then   # full 500-row page; only the LAST row carries the marker
          emit "$(jq -nc '[range(499) | {number: (1000 + .), state: "CLOSED", body: "unrelated"}]
            + [{number: 9999, state: "OPEN", body: "<!-- loom:epic:23:phase:1 -->"}]')"
        elif [[ -n "${PHASE_FIXTURE:-}" ]]; then
          emit "$(jq -c --arg l "$label" --arg f "$fields" '
            [.[] | select($l == "" or (.labels | index($l)))
              | with_entries(select(.key as $k | ($f | split(",") | index($k)) != null))]' "$PHASE_FIXTURE")"
        else emit '[]'; fi ;;
      *'Epic #23'*)
        if [[ -n "${BIG_PAGE_D:-}" ]]; then emit "$(jq -nc '[range(200) | {number: (2000 + .), state: "CLOSED"}]')"
        elif [[ -n "${WEAK_FIXTURE:-}" ]]; then   # GitHub's `in:title,body` is a union; the epic number is a whole token, so #230 never matches #23
          scope=body; [[ " $args " == *' in:title'* ]] && scope="title,body"
          emit "$(jq -c --arg s "$scope" --arg f "$fields" '
            [.[] | select(
                ((($s | split(",") | index("title")) != null) and ((.title // "") | test("Epic #23([^0-9]|$)"))) or
                ((($s | split(",") | index("body"))  != null) and ((.body  // "") | test("Epic #23([^0-9]|$)"))))
              | with_entries(select(.key as $k | ($f | split(",") | index($k)) != null))]' "$WEAK_FIXTURE")"
        else emit '[]'; fi ;;
      *'loom:parent #23'*) emit '[{"number":103,"state":"OPEN","body":"x\n<!-- loom:parent #23 -->"},{"number":104,"state":"OPEN","body":"<!-- loom:parent #230 -->"}]' ;;
      *) emit '[]' ;;
    esac ;;
  "issue view")
    n="$3"
    if [[ "$n" == "23" ]]; then
      if [[ -n "${BIG_TASKLIST:-}" ]]; then
        body=""; for i in $(seq 200 320); do body="$body- [x] #$i\n"; done
        emit "{\"body\":\"$body\"}"
      else
        emit '{"body":"- [x] #24\n<!-- loom:park Blocked by: #50 by=curator at=2026-10-01T00:00:00Z -->\n| item | #99 |"}'
      fi
    else
      [[ "${FAIL_VIEW:-}" == "$n" ]] && { echo "boom" >&2; exit 1; }
      printf '%s' 'CLOSED'
    fi ;;
esac
STUB
chmod +x "$TMP/gh"

run() { # run <env assignments...> -> prints "open closed complete sources"
    env PATH="$TMP:$PATH" "$@" bash -c '
        source "$1"; discover_epic_children o/r 23
        echo "$EPIC_CHILD_STRONG_OPEN $EPIC_CHILD_STRONG_CLOSED $EPIC_CHILD_DISCOVERY_COMPLETE $EPIC_CHILD_SOURCES"
    ' _ "$TMP/fn.sh" 2>/dev/null
}

echo "Test 1: parent-marker child and park-record child are strong"
out="$(run X=1)"
read -r open closed complete srcs <<<"$out"
eq "open parent-marker child #103 counted (not #104 of epic #230)" "$open" "1"
eq "task-list #24 + park-record #50 counted closed" "$closed" "2"
eq "discovery complete" "$complete" "yes"
[[ "$srcs" == *parent-marker* ]] && pass "parent-marker listed as source" || fail "parent-marker not in sources ($srcs)"
[[ "$out" != *99* ]] && pass "table-cell #99 not promoted" || fail "table-cell ref promoted"

echo "Test 2: failed reads are not 'no children'"
read -r _ _ complete _ <<<"$(run FAIL_LIST=1)"
eq "failed issue-list read marks discovery incomplete" "$complete" "no"
read -r _ closed complete _ <<<"$(run FAIL_VIEW=24)"
eq "failed per-ref read marks discovery incomplete" "$complete" "no"

echo "Test 3: long task list is not truncated silently"
read -r _ _ complete _ <<<"$(run BIG_TASKLIST=1)"
eq ">100 task refs marks discovery incomplete" "$complete" "no"

echo "Test 3b: a full raw page trips the flag even when the marker filter leaves few rows"
read -r _ _ complete _ <<<"$(run BIG_PAGE=1)"
eq "full phase-marker page marks discovery incomplete" "$complete" "no"
read -r _ _ complete _ <<<"$(run BIG_PAGE_D=1)"
eq "full weak-reference page marks discovery incomplete" "$complete" "no"
read -r open _ complete _ <<<"$(run BIG_PAGE=1)"
eq "rows with no title key do not abort the marker filter (#9999 open, with parent-marker #103)" "$open" "2"

echo "Test 4: role docs wire the flag and the new routes"
check "0a refuses a completion candidate on incomplete discovery" "$EPIC" 'EPIC_CHILD_DISCOVERY_COMPLETE=no'
check "0c files a verification child under the epic" "$EPIC" 'create-issue.sh --parent "$EPIC_NUMBER" --label loom:triage'
check "0c routes judgement calls through operator-decision" "$EPIC" 'loom-daemon operator-decision apply "$EPIC_NUMBER"'
if grep -qF 'gh issue edit "$EPIC_NUMBER" --add-label "loom:operator"' "$EPIC"; then
    fail "0c still adds a bare loom:operator"
else pass "0c no longer adds a bare loom:operator"; fi
if grep -F "head -40" "$COMMON" | grep -vq '^\s*#'; then fail "silent head -40 cap remains"; else pass "no silent head -40 cap"; fi
check "0c assigns RESIDUE_KIND explicitly" "$EPIC" 'RESIDUE_KIND=judgement'
check "0c reads the verification child outcome" "$EPIC" 'VERIFY_STATE=$(gh issue list'
check "0c builds the decision JSON with jq --arg" "$EPIC" 'jq -n --arg n "$EPIC_NUMBER"'
check "0d table documents the new rows" "$EPIC" 'sky130-sar-adc#23 shape'
check "0d: an open child identified by title falls through Step 0.5 like a marker child" "$EPIC" 'carrying a phase marker or an `[Epic #N] Phase M` title'

echo "Test 5: an anchored \"[Epic #N] Phase M\" title identifies a phase child too (#15856)"
# Baseline (Test 1) is open=1 / closed=2: parent-marker #103, task-list #24 and
# park-record #50. `one` serves a single loom:epic-phase row through the stub
# and prints what that row ADDS: "<open> <closed>".
one() {
    printf '[%s]' "$1" > "$TMP/one.json"
    run PHASE_FIXTURE="$TMP/one.json" | { read -r open closed _; echo "$((open - 1)) $((closed - 2))"; }
}
eq "title-only child, closed, is strong-closed" \
   "$(one '{"number":300,"state":"CLOSED","title":"[Epic #23] Phase 1: alpha","body":"Part of #23 (Phase 1)","labels":["loom:epic-phase"]}')" "0 1"
eq "title-only child, open, is strong-open" \
   "$(one '{"number":301,"state":"OPEN","title":"[Epic #23] Phase 2: beta","body":"","labels":["loom:epic-phase"]}')" "1 0"
eq "a child with BOTH the title and the marker counts once" \
   "$(one '{"number":302,"state":"CLOSED","title":"[Epic #23] Phase 1: gamma","body":"<!-- loom:epic:23:phase:1 -->","labels":["loom:epic-phase"]}')" "0 1"
eq "a marker-only child is still counted" \
   "$(one '{"number":303,"state":"CLOSED","title":"no phase in this title","body":"<!-- loom:epic:23:phase:1 -->","labels":["loom:epic-phase"]}')" "0 1"
eq "the phase number is not scoped here: Phase 10 is a child of epic #23" \
   "$(one '{"number":307,"state":"CLOSED","title":"[Epic #23] Phase 10: ten","body":"","labels":["loom:epic-phase"]}')" "0 1"
eq "a longer parent number (#230) is not epic #23" \
   "$(one '{"number":304,"state":"CLOSED","title":"[Epic #230] Phase 1: other parent","body":"","labels":["loom:epic-phase"]}')" "0 0"
eq "a shorter parent number (#2) is not epic #23" \
   "$(one '{"number":305,"state":"CLOSED","title":"[Epic #2] Phase 1: prefix","body":"","labels":["loom:epic-phase"]}')" "0 0"
eq "a prose mention that is not at the title start" \
   "$(one '{"number":306,"state":"CLOSED","title":"Follow-up to [Epic #23] Phase 1","body":"","labels":["loom:epic-phase"]}')" "0 0"
eq "a title match WITHOUT the loom:epic-phase label" \
   "$(one '{"number":308,"state":"CLOSED","title":"[Epic #23] Phase 1: unlabeled","body":"","labels":["loom:triage"]}')" "0 0"
eq "a letter phase (B) stays marker-only" \
   "$(one '{"number":309,"state":"CLOSED","title":"[Epic #23] Phase B: letter","body":"","labels":["loom:epic-phase"]}')" "0 0"
eq "a letter-suffixed phase (1A) is not a digits-only phase" \
   "$(one '{"number":310,"state":"CLOSED","title":"[Epic #23] Phase 1A: suffix","body":"","labels":["loom:epic-phase"]}')" "0 0"
eq "no space between Phase and the number" \
   "$(one '{"number":311,"state":"CLOSED","title":"[Epic #23] Phase1: nospace","body":"","labels":["loom:epic-phase"]}')" "0 0"
eq "the prefix on a title's second line" \
   "$(one '{"number":312,"state":"CLOSED","title":"retitle:\n[Epic #23] Phase 1","body":"","labels":["loom:epic-phase"]}')" "0 0"
eq "a leading space before the prefix (the title form is exact, not trimmed)" \
   "$(one '{"number":313,"state":"CLOSED","title":" [Epic #23] Phase 1: leading space","body":"","labels":["loom:epic-phase"]}')" "0 0"

cat > "$TMP/phase.json" <<'FX'
[
 {"number":300,"state":"CLOSED","title":"[Epic #23] Phase 1: alpha","body":"Part of #23 (Phase 1)","labels":["loom:epic-phase"]},
 {"number":301,"state":"OPEN","title":"[Epic #23] Phase 2: beta","body":"","labels":["loom:epic-phase"]},
 {"number":302,"state":"CLOSED","title":"[Epic #23] Phase 1: gamma","body":"<!-- loom:epic:23:phase:1 -->","labels":["loom:epic-phase"]},
 {"number":303,"state":"CLOSED","title":"no phase in this title","body":"<!-- loom:epic:23:phase:1 -->","labels":["loom:epic-phase"]},
 {"number":304,"state":"CLOSED","title":"[Epic #230] Phase 1: other parent","body":"","labels":["loom:epic-phase"]},
 {"number":308,"state":"CLOSED","title":"[Epic #23] Phase 1: unlabeled","body":"","labels":["loom:triage"]}
]
FX
: > "$TMP/calls-baseline"; read -r b_open b_closed _ <<<"$(run GH_CALL_LOG="$TMP/calls-baseline")"
: > "$TMP/calls-title"; read -r open closed complete srcs <<<"$(run PHASE_FIXTURE="$TMP/phase.json" GH_CALL_LOG="$TMP/calls-title")"
eq "open: baseline + title-only #301" "$open" "$((b_open + 1))"
eq "closed: baseline + #300 (title), #302 (title + marker, once), #303 (marker)" "$closed" "$((b_closed + 3))"
eq "title matching leaves discovery complete" "$complete" "yes"
[[ "$srcs" == *phase-marker* ]] && pass "source (a) still reports as phase-marker, the token champion-epic-standdown.md carves out on" || fail "phase-marker missing from sources ($srcs)"
eq "title matching adds no API call" "$(grep -c . "$TMP/calls-title")" "$(grep -c . "$TMP/calls-baseline")"

echo "Test 6: an unlabelled \"[Epic #N] Phase M\" child is a weak reference, never a strong one (#15861)"
# Source (a) is a `loom:epic-phase` listing, so a titled child without the label
# can only be reached through source (d)'s search. The fixture mirrors
# kicad-tools#6441's three unlabelled titled children (#7856 open, #6836 and
# #6837 closed) with bodies that do not name the epic — the shape neither
# source (a) nor a body search can see. #24 is a strong child the search
# returns too; it must not be counted a second time.
run_weak() { # run_weak <env assignments...> -> "weak_open weak_closed strong_open strong_closed complete sources"
    env PATH="$TMP:$PATH" "$@" bash -c '
        source "$1"; discover_epic_children o/r 23
        echo "$EPIC_CHILD_WEAK_OPEN $EPIC_CHILD_WEAK_CLOSED $EPIC_CHILD_STRONG_OPEN $EPIC_CHILD_STRONG_CLOSED $EPIC_CHILD_DISCOVERY_COMPLETE $EPIC_CHILD_SOURCES"
    ' _ "$TMP/fn.sh" 2>/dev/null
}
cat > "$TMP/unlabeled.json" <<'FX'
[
  {"number":400,"state":"OPEN","title":"[Epic #23] Phase 5 measurement: coupled-trunk retention","body":"","labels":["loom:triage"]},
  {"number":401,"state":"CLOSED","title":"[Epic #23] Phase 2b: dual-row USB-C end","body":"","labels":[]},
  {"number":402,"state":"CLOSED","title":"[Epic #23] Phase 2c: extract engine-free package","body":"","labels":[]},
  {"number":24,"state":"CLOSED","title":"task-list child","body":"Part of Epic #23","labels":[]}
]
FX
read -r wopen wclosed sopen sclosed complete srcs <<<"$(run_weak WEAK_FIXTURE="$TMP/unlabeled.json")"
eq "unlabelled titled child, open: weak-open" "$wopen" "1"
eq "unlabelled titled children, closed: weak-closed" "$wclosed" "2"
eq "strong-open unchanged (an unlabelled title is not containment)" "$sopen" "1"
eq "strong-closed unchanged (the searched task-list child #24 is not double-counted)" "$sclosed" "2"
eq "finding an unlabelled titled child leaves discovery complete" "$complete" "yes"
[[ "$srcs" == *prose-reference* ]] && pass "listed under prose-reference" || fail "prose-reference missing from sources ($srcs)"
check "source (d) searches titles as well as bodies" "$COMMON" 'Epic #$num\" in:title,body'
check "0a: a completion candidate needs WEAK_OPEN == 0" "$EPIC" '`STRONG_CLOSED > 0` and `WEAK_OPEN == 0` (discovery complete)'
check "0a: an open weak reference downgrades a completion candidate to the operator ask" "$EPIC" 'but `WEAK_OPEN > 0`'
check "0c: the autonomous close requires WEAK_OPEN == 0" "$EPIC" '`STRONG_CLOSED > 0` and `WEAK_OPEN == 0` (0a'"'"'s completion candidate'
read -r _ _ _ _ complete _ <<<"$(run_weak WEAK_FIXTURE="$TMP/unlabeled.json" BIG_PAGE_D=1)"
eq "a full weak page still marks discovery incomplete" "$complete" "no"

echo
echo "Ran $TESTS_RUN, failed $TESTS_FAILED"
[[ "$TESTS_FAILED" -eq 0 ]]
