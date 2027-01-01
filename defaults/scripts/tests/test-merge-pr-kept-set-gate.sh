#!/usr/bin/env bash
# test-merge-pr-kept-set-gate.sh - Tests for merge-pr.sh's protected-file
# (kept-set) gate wiring (#17672): _admit_kept_set_hold, _check_kept_set and
# _record_merge_decision.
#
# `loom-daemon merge-pr kept-set` decides (Rust, loom-daemon/src/merge_pr/
# kept_set.rs, with its own unit tests). This suite pins what merge-pr.sh does
# with each answer, against a fake native binary (LOOM_DAEMON_BIN) and fake
# forge writes. Every case runs the gate and then "the merge".
#
#   OK                                    -> merges, decision recorded after
#   HELD, exit 10                         -> exit 10, never merges
#   UNREADABLE, exit 5                    -> exit 5, never merges
#   HEAD-MOVED, exit 3                    -> exit 3, never merges
#   anything else, incl. an older daemon  -> exit 1, never merges, roll hint
#   --dry-run                             -> writes nothing, merges nothing
#   --release-hold                        -> waits for the release just posted
#
# Usage: ./.loom/scripts/tests/test-merge-pr-kept-set-gate.sh

# shellcheck disable=SC2034
set -euo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MERGE_PR_SRC="$(cd "$TEST_DIR/.." && pwd)/merge-pr.sh"

# shellcheck source=../lib/forge-helpers.sh
source "$TEST_DIR/../lib/forge-helpers.sh"

TESTS_RUN=0; TESTS_PASSED=0; TESTS_FAILED=0
ok()   { TESTS_RUN=$((TESTS_RUN + 1)); TESTS_PASSED=$((TESTS_PASSED + 1)); echo "  PASS: $1"; }
fail() { TESTS_RUN=$((TESTS_RUN + 1)); TESTS_FAILED=$((TESTS_FAILED + 1)); echo "  FAIL: $1"; [[ -z "${2:-}" ]] || echo "    $2"; }
assert_eq() { if [[ "$1" == "$2" ]]; then ok "$3"; else fail "$3" "expected '$1' got '$2'"; fi; }
assert_contains() { if grep -qF -- "$2" <<<"$1"; then ok "$3"; else fail "$3" "missing '$2' in: $1"; fi; }
assert_not_contains() { if grep -qF -- "$2" <<<"$1"; then fail "$3" "unexpected '$2' in: $1"; else ok "$3"; fi; }

WORK="$(mktemp -d "${TMPDIR:-/tmp}/test-merge-pr-kept-set.XXXXXX")"
trap 'rm -rf "$WORK" 2>/dev/null || true' EXIT

FUNCS="$WORK/funcs.sh"
for fn in _admit_kept_set_hold _check_kept_set _is_checked_base _defer_changed_pr _record_merge_decision; do
    awk -v fn="$fn" '$0 == fn "() {" { on=1 } on { print } on && /^}$/ { exit }' "$MERGE_PR_SRC" > "$WORK/$fn"
    [[ -s "$WORK/$fn" ]] || { echo "FATAL: could not extract $fn" >&2; exit 2; }
    cat "$WORK/$fn" >> "$FUNCS"
done

info()    { echo "INFO: $*"; }
warning() { echo "WARN: $*"; }
error()   { echo "ERROR: $*" >&2; exit 1; }
error_head_moved() { echo "MOVED: $1 stale=$2 now=$3" >&2; exit 3; }
_mp_daemon_roll_hint() { echo "ROLL-HINT $1"; }
forge_gh_comment_rl_safe() { [[ ! -e "$WORK/comment-fails" ]] || return 75; printf '%s\n' "$3" >> "$WORK/comments"; }
forge_gh_remove_label_rl_safe() { printf '%s\n' "$3" >> "$WORK/unlabeled"; }
# shellcheck disable=SC1090
source "$FUNCS"

echo "Testing where merge-pr.sh calls the gate..."
# A call at the top level, never the definition: the name, then nothing or a comment.
line_of() { awk -v want="$1" '$0 == want || index($0, want "  #") == 1 { print NR; exit }' "$MERGE_PR_SRC"; }
before() {
    local a b; a="$(line_of "$1")"; b="$(line_of "$2")"
    if [[ -n "$a" && -n "$b" && "$a" -lt "$b" ]]; then ok "$3"; else fail "$3" "'$1' at ${a:-none}, '$2' at ${b:-none}"; fi
}
before "_admit_kept_set_hold" '_run_review_signal_guards || _REVIEW_SIGNAL_GUARDS_RC=$?' "the gate's own hold is recognised before the contradiction guard"
before "_apply_champion_hold_release" "_check_kept_set" "an operator release is posted before the gate reads it"
before "_check_kept_set" "_record_merge_decision || true" "the decision is recorded after the gate"
gate="$(line_of "_check_kept_set")"
for route in 'forge_merge_pr "$REPO_NWO"' 'merge-pr merge-exec'; do
    first="$(awk -v want="$route" 'index($0, want) && $0 !~ /^[[:space:]]*#/ { print NR; exit }' "$MERGE_PR_SRC")"
    if [[ -n "$gate" && -n "$first" && "$gate" -lt "$first" ]]; then ok "the gate runs before '$route'"; else fail "the gate runs before '$route'" "gate=$gate route=$first"; fi
done

# The merge-precondition block is the shell fallback: a daemon that carries the
# verb (_MP_RC=0) skips it whole, so a gate call inside it never runs. Run the
# script's own top-level dispatch, with every step stubbed, on each path.
DISPATCH="$WORK/dispatch.sh"
awk '/^# #17672: a --dry-run exits inside the block below/ { on=1 }
     on { print }
     on && $0 == "_check_kept_set" { ok=1; exit }
     END { if (!ok) exit 99 }' "$MERGE_PR_SRC" > "$DISPATCH" || { echo "FATAL: could not extract the gate's call site" >&2; exit 2; }
block_end="$(line_of "unset _MP_RC _MP_WRITE_CLAIMED")"
call="$(awk '$0 == "_check_kept_set" { print NR }' "$MERGE_PR_SRC")"
if [[ -n "$block_end" && "$call" =~ ^[0-9]+$ && "$call" -gt "$block_end" ]]; then ok "the one real-run gate call is after the block _MP_RC guards"
else fail "the one real-run gate call is after the block _MP_RC guards" "call=${call:-none} block ends=${block_end:-none}"; fi
dispatch() { # <what _run_merge_precondition returns> <DRY_RUN>
    (
        DRY_RUN="$2"; PR_HEAD_SHA=deadbeef; EXPECTED_HEAD_SHA=""; REPO_NWO=o/r; PR_NUMBER=7
        PR_BRANCH=b; REPO_ROOT=/repo; REPO_MERGE_METHOD=squash; CLEANUP_WORKTREE=false; GH=gh
        rc_wanted="$1"
        _check_kept_set() { echo "GATE $MERGE_PRECONDITION_SHA"; }
        # As the real wrapper: a resolved --dry-run exits from inside it.
        _run_merge_precondition() {
            [[ "$rc_wanted" -eq 0 ]] || return "$rc_wanted"
            [[ "$DRY_RUN" != true ]] || exit 0
            MERGE_PRECONDITION_SHA=deadbeef
        }
        forge_get_pr_nocache() { echo '{"head":{"sha":"deadbeef"}}'; }
        _check_expected_head() { :; }; _check_required_checks() { :; }; _apply_champion_hold_release() { :; }
        # shellcheck disable=SC1090
        source "$DISPATCH"
    ) 2>&1
}
for rc in 0 1 2; do
    for dry in false true; do
        assert_eq 1 "$(dispatch "$rc" "$dry" | grep -c '^GATE deadbeef$' || true)" "_MP_RC=$rc dry-run=$dry -> the gate is asked once"
    done
done

make_stub() {
    local path="$WORK/daemon-$1"
    {
        echo '#!/usr/bin/env bash'
        echo "printf '%s\n' \"\$*\" >> '$WORK/argv'"
        case "$1" in
            ok)        echo "printf 'LOOM-KEPT-SET-OK settles=false base=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa ref=main\n<!-- loom:merge-decision head=deadbeef kept-set=none -->\nMerged.\n'" ;;
            settles)   echo "printf 'LOOM-KEPT-SET-OK settles=true base=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa ref=main\n<!-- loom:merge-decision head=deadbeef kept-set=two-runtimes -->\n'" ;;
            bare)      echo "echo 'LOOM-KEPT-SET-OK settles=false base=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa ref=main'" ;;
            held)      echo "printf 'LOOM-KEPT-SET-HELD\nMerge held: PR #7 changes protected files.\n'; exit 10" ;;
            unreadable) echo "printf 'LOOM-KEPT-SET-UNREADABLE\nHTTP 502\n'; exit 5" ;;
            unrecorded) echo "printf 'LOOM-KEPT-SET-HELD\nMerge held: PR #7. The hold could not be recorded on the PR: HTTP 403.\n'; exit 10" ;;
        moved)     echo "printf 'LOOM-KEPT-SET-HEAD-MOVED cafef00d\nhead moved\n'; exit 3" ;;
            old)       echo "echo \"error: unrecognized subcommand 'kept-set'\" >&2; exit 2" ;;
            incomplete) echo "echo 'LOOM-KEPT-SET-OK settles=false'" ;;
            own_error) echo "echo LOOM-KEPT-SET-OWN-HOLD; exit 1" ;;
            silent)    echo "exit 0" ;;
            held_rc0)  echo "printf 'LOOM-KEPT-SET-HELD\n'" ;;
            own)       echo "echo LOOM-KEPT-SET-OWN-HOLD" ;;
            other)     echo "echo LOOM-KEPT-SET-OTHER-HOLD; exit 1" ;;
        esac
    } > "$path"
    chmod +x "$path"
    printf '%s' "$path"
}

PR_NUMBER=7; REPO_NWO=o/r; REPO_ROOT=/repo; MERGE_PRECONDITION_SHA=deadbeef
DRY_RUN=false; RELEASE_HOLD=false; PR_LABELS="loom:pr"
LAST_OUT=""; LAST_RC=0
run_gate() {
    rm -f "$WORK/merged" "$WORK/argv" "$WORK/comments" "$WORK/unlabeled" "$WORK/reads"
    set +e
    LAST_OUT="$( (_KEPT_SET_DECISION=""; _KEPT_SET_SETTLES=false
        _check_kept_set
        [[ "$DRY_RUN" != true ]] || exit 0
        : > "$WORK/merged"
        _record_merge_decision) 2>&1)"; LAST_RC=$?
    set -e
}
assert_not_merged() { if [[ -e "$WORK/merged" ]]; then fail "$1 -> never merged"; else ok "$1 -> never merged"; fi; }
assert_merged()     { if [[ -e "$WORK/merged" ]]; then ok "$1 -> merged"; else fail "$1 -> merged" "$LAST_OUT"; fi; }
written() { cat "$WORK/$1" 2>/dev/null || true; }

# One PR, as the read before the gate and the one after the merge see it. A
# case overrides a field with $CHANGE, from read number $CHANGE_AT on.
GH=gh; CHANGE=.; CHANGE_AT=1
PR_JSON='{"merged":true,"head":{"sha":"deadbeef"},"base":{"ref":"main","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"labels":[{"name":"loom:pr"}],"body":"Closes #1"}'
forge_get_pr_nocache() {
    echo read >> "$WORK/reads"
    if [[ "$(grep -c . "$WORK/reads")" -ge "$CHANGE_AT" ]]; then jq "$CHANGE" <<<"$PR_JSON"; else echo "$PR_JSON"; fi
}

echo "Testing the verdicts..."
LOOM_DAEMON_BIN="$(make_stub ok)" run_gate
assert_eq 0 "$LAST_RC" "admitted -> passes"
assert_merged "admitted"
assert_contains "$(written argv)" "merge-pr kept-set --pr 7 --repo o/r --head-sha deadbeef --repo-root /repo" "the daemon is asked about the SHA being merged"
assert_contains "$(written argv)" "--own-hold-admitted" "an initially clear PR still checks for an independent park"
assert_not_contains "$(written argv)" "--dry-run" "a real run lets the daemon record a hold"
assert_contains "$(written comments)" "<!-- loom:merge-decision head=deadbeef kept-set=none -->" "every merge records its decision"
assert_not_contains "$(written comments)" "LOOM-KEPT-SET-OK" "the sentinel stays off the PR"
assert_eq "" "$(written unlabeled)" "no hold to end -> no label write"

LOOM_DAEMON_BIN="$(make_stub settles)" run_gate
assert_merged "the gate's own hold, now satisfied"
assert_eq "loom:blocked" "$(written unlabeled)" "the gate's hold label is removed after the merge"

LOOM_DAEMON_BIN="$(make_stub bare)" run_gate
assert_merged "admitted with no decision text"
assert_eq "" "$(written comments)" "the sentinel is never posted as the decision"
assert_contains "$LAST_OUT" "merge decision was NOT recorded" "a missing decision text is reported"

for case in held:10 unrecorded:5 unreadable:5 moved:3 old:1 silent:1 held_rc0:1 incomplete:1; do
    mode="${case%:*}"
    LOOM_DAEMON_BIN="$(make_stub "$mode")" run_gate
    assert_eq "${case#*:}" "$LAST_RC" "$mode -> exit ${case#*:}"
    assert_not_merged "$mode"
    assert_eq "" "$(written comments)$(written unlabeled)" "$mode -> merge-pr.sh writes nothing itself"
    case "$mode" in
        held)       assert_contains "$LAST_OUT" "LOOM-KEPT-SET-HELD pr=7" "the held sentinel names the PR"
                    assert_contains "$LAST_OUT" "changes protected files" "the refusal says why" ;;
        unrecorded) assert_contains "$LAST_OUT" "LOOM-KEPT-SET-UNRECORDED pr=7" "an unrecorded hold is not reported as held" ;;
        unreadable) assert_contains "$LAST_OUT" "LOOM-KEPT-SET-UNREADABLE pr=7" "the unreadable sentinel names the PR" ;;
        moved)      assert_contains "$LAST_OUT" "stale=deadbeef now=cafef00d" "both heads are named" ;;
        *)          assert_contains "$LAST_OUT" "first ships in 0.20.202. ROLL-HINT merge-pr" "$mode -> names the release and the daemon roll" ;;
    esac
done
LOOM_DAEMON_BIN="$WORK/no-such-daemon" run_gate
assert_eq 1 "$LAST_RC" "no daemon at all -> refused"
assert_not_merged "no daemon"

echo "Testing a PR that changes around the gate..."
for change in '.labels += [{"name":"loom:frozen"}]' '.labels = [{"name":"loom:changes-requested"}]' '.base.ref = "other"' '.base.sha = "bbbb"' '{}' 'empty'; do
    CHANGE="$change"
    LOOM_DAEMON_BIN="$(make_stub ok)" run_gate
    assert_eq 5 "$LAST_RC" "changed before the gate ($change) -> exit 5"
    assert_not_merged "changed before the gate ($change)"
done
CHANGE='.labels += [{"name":"loom:blocked"}]'
LOOM_DAEMON_BIN="$(make_stub ok)" run_gate
assert_merged "loom:blocked alone is left to the gate's ownership check"
# Reads: before the gate, the merge confirmation, then the hold check.
CHANGE_AT=3; CHANGE='.body += "\n<!-- loom:park by=human -->"'
LOOM_DAEMON_BIN="$(make_stub settles)" run_gate
assert_contains "$(written comments)" "kept-set=two-runtimes" "a park added after the merge -> the decision is still recorded"
assert_eq "" "$(written unlabeled)" "a park added after the merge -> its label stays"
assert_contains "$LAST_OUT" "Keeping loom:blocked" "the kept label is reported"
CHANGE=.; CHANGE_AT=1

# forge_merge_pr compares this digest before every request.
same="$(forge_merge_state <<<"$PR_JSON")"
assert_eq "$same" "$(jq '.labels |= reverse | .updated_at = "now" | .merged = false' <<<"$PR_JSON" | forge_merge_state)" "unrelated fields leave the merge state alone"
for change in '.body = "x"' '.labels = []' '.base.ref = "other"' '.base.sha = "bbbb"'; do
    if [[ "$(jq "$change" <<<"$PR_JSON" | forge_merge_state)" != "$same" ]]; then ok "$change changes the merge state"; else fail "$change changes the merge state"; fi
done
for bad in '' '{}' '{' "$PR_JSON$PR_JSON"; do
    assert_eq "" "$(forge_merge_state <<<"$bad" 2>/dev/null || true)" "an unusable PR object (${bad:0:12}) has no merge state"
done

# Each route treats "merged" after a failed request as success. Run the script's
# own merge section, both routes, and see what it records for each merged head.
echo "Testing a merge recovered after a failed request..."
SECTION="$WORK/section.sh"
{
    awk '$0 == "_execute_merge_and_verify() {" { on=1 } on { print } on && /^}$/ { exit }' "$MERGE_PR_SRC"
    awk '$0 == "MERGED_AT=\"\"" { on=1 } on { print } on && $0 == "_record_merge_decision || true" { ok=1; exit } END { if (!ok) exit 99 }' "$MERGE_PR_SRC"
} > "$SECTION" || { echo "FATAL: could not extract the merge section" >&2; exit 2; }
cat > "$WORK/exec-daemon" <<'STUB'
#!/usr/bin/env bash
case "$*" in
    "merge-pr --help") [[ "$ROUTE" != exec ]] || echo "  merge-exec  merge" ;;
    "merge-pr merge-exec "*) printf 'WARNING\tMerge reported error but PR is merged (race condition)\nLOOM-MERGE-EXEC DONE\n' ;;
    *) exit 2 ;;
esac
STUB
chmod +x "$WORK/exec-daemon"
recover() { # <exec|shell> <merged head, empty for an unreadable PR> [merged base ref] [merged base sha]
    rm -f "$WORK/comments" "$WORK/unlabeled"
    (
        export ROUTE="$1"; head="$2"; ref="${3:-main}"; sha="${4:-aaaa}"; LOOM_DAEMON_BIN="$WORK/exec-daemon"
        PR_BRANCH=b; REPO_MERGE_METHOD=squash; _LOOM_FORGE_HELPERS_LIB_DIR="$WORK"
        _KEPT_SET_DECISION=decision; _KEPT_SET_SETTLES=true; _KEPT_SET_BASE_SHA=aaaa; _KEPT_SET_BASE_REF=main
        success() { :; }
        forge_merge_pr() { echo "HTTP 409"; return 1; }
        forge_get_pr_nocache() {
            jq -n --arg head "$head" --arg ref "$ref" --arg sha "$sha" '{merged: true, base: {$ref, $sha}, labels: [], body: ""} | if $head != "" then .head.sha = $head else . end'
        }
        _KEPT_SET_STATE="$(forge_get_pr_nocache | forge_merge_state)"
        # shellcheck disable=SC1090
        source "$SECTION"
    ) 2>&1
}
for route in exec shell; do
    out="$(recover "$route" deadbeef)"
    assert_eq "decision loom:blocked" "$(written comments) $(written unlabeled)" "$route route, decided head merged -> recorded, hold ended"
    for other in cafef00d ""; do
        out="$(recover "$route" "$other")"
        assert_eq "" "$(written comments)$(written unlabeled)" "$route route, merged head '${other:-unknown}' -> no record, hold kept"
        assert_contains "$out" "merge decision was NOT recorded" "$route route, merged head '${other:-unknown}' -> reported"
    done
    for other in "other aaaa" "main bbbb"; do
        # shellcheck disable=SC2086
        out="$(recover "$route" deadbeef $other)"
        assert_eq "" "$(written comments)$(written unlabeled)" "$route route, merged into '$other' -> no record, hold kept"
        assert_contains "$out" "merge decision was NOT recorded" "$route route, merged into '$other' -> reported"
    done
done

echo "Testing --dry-run and --release-hold..."
DRY_RUN=true
LOOM_DAEMON_BIN="$(make_stub held)" run_gate
assert_eq 0 "$LAST_RC" "dry-run reports and goes on"
assert_contains "$LAST_OUT" "Would not merge PR #7 (exit 10)" "dry-run names the refusal"
assert_contains "$(written argv)" "--dry-run" "dry-run forbids the daemon's writes"
RELEASE_HOLD=true
LOOM_DAEMON_BIN="$(make_stub held)" run_gate
assert_eq "" "$(written argv)" "dry-run release: the release is not posted, so the gate is not asked"
DRY_RUN=false
LOOM_DAEMON_BIN="$(make_stub ok)" run_gate
assert_contains "$(written argv)" "--expect-release" "a real release makes the gate wait for it"
assert_contains "$(written argv)" "--own-hold-admitted" "a release does not override a new independent park"
assert_merged "released"
RELEASE_HOLD=false

echo "Testing the decision record..."
: > "$WORK/comment-fails"
LOOM_DAEMON_BIN="$(make_stub settles)" run_gate
assert_eq 0 "$LAST_RC" "a failed record does not fail a merge that happened"
assert_contains "$LAST_OUT" "merge decision was NOT recorded" "the merge step says it was not recorded"
assert_eq "" "$(written unlabeled)" "the hold is not ended without its record"
rm -f "$WORK/comment-fails"

echo "Testing the gate's own hold..."
labels_after() {
    PR_LABELS="$2"; rm -f "$WORK/argv"
    LOOM_DAEMON_BIN="$(make_stub "$1")" _admit_kept_set_hold
    tr '\n' ' ' <<<"$PR_LABELS"
}
assert_eq "loom:pr " "$(labels_after own $'loom:pr\nloom:blocked')" "own hold -> not a contradiction"
assert_eq "loom:pr loom:blocked " "$(labels_after own_error $'loom:pr\nloom:blocked')" "failed ownership read with a sentinel -> still blocks"
assert_eq "loom:pr loom:blocked " "$(labels_after other $'loom:pr\nloom:blocked')" "another hold -> still blocks"
assert_eq "loom:pr loom:blocked " "$(labels_after old $'loom:pr\nloom:blocked')" "an older daemon -> still blocks"
assert_contains "$(labels_after old $'loom:pr\nloom:blocked' 2>&1)" "ROLL-HINT merge-pr" "missing ownership probe reports the roll hint"
assert_eq "loom:blocked " "$(labels_after own $'loom:blocked')" "no approval -> untouched"
labels_after own $'loom:pr\nloom:blocked-by-ci' >/dev/null
assert_eq "" "$(written argv)" "a different label that starts the same is not asked about"
RELEASE_HOLD=true
assert_eq "loom:pr loom:blocked " "$(labels_after own $'loom:pr\nloom:blocked')" "--release-hold owns the release"
RELEASE_HOLD=false
PR_LABELS=$'loom:pr\nloom:blocked'
LOOM_DAEMON_BIN="$(make_stub own)" _admit_kept_set_hold
LOOM_DAEMON_BIN="$(make_stub ok)" run_gate
assert_contains "$(written argv)" "--own-hold-admitted" "the final decision is told the gate's block was let past"

echo ""
echo "Results: $TESTS_PASSED/$TESTS_RUN passed, $TESTS_FAILED failed"
[[ "$TESTS_FAILED" -eq 0 ]]
