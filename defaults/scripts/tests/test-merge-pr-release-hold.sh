#!/usr/bin/env bash
# test-merge-pr-release-hold.sh - `merge-pr.sh <N> --release-hold` (#13517),
# its stale-check guard (#16144) and its base-merge head rule (#16907).
#
# The eligibility decision is `loom-daemon merge-pr release-hold` (Rust,
# loom-daemon/src/merge_pr/hold_release.rs); this suite drives the REAL verb
# through its --from-stdin fixture seam (trusted comments + the guard's rows in
# one JSON document) and checks the merge-pr.sh wiring. Trusted-author
# filtering of the comments is merge-pr.sh's `_trusted_pr_comments`: an
# untrusted marker reaches the verb as ABSENT, which the "no marker" case
# below covers. The live forge reads are covered by the Rust unit tests. The
# last block (#18107) runs the whole script against a fake merge-queue forge.
set -euo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
HELPERS_DIR="$(cd "$TEST_DIR/.." && pwd)"
MERGE_PR_SRC="$HELPERS_DIR/merge-pr.sh"
# shellcheck source=lib/assert.sh
source "$TEST_DIR/lib/assert.sh"
# shellcheck source=lib/require-daemon-bin.sh
source "$TEST_DIR/lib/require-daemon-bin.sh"
loom_test_require_daemon_bin "$HELPERS_DIR" "merge-pr"

H=abcdef1234567890abcdef1234567890abcdef12
OLD=1111111222222233333334444444555555556666
BASE=0123456789abcdef0123456789abcdef01234567
LBL=$'loom:pr\nloom:blocked'
good="<!-- champion:hold-state head=$H -->
<!-- loom:verdict-sha sha=$H verdict=approved -->"

# doc <comments> [check_completed=<ts>] [base_committed=<ts>] [merge_queue=<bool>] [extra jq object]
# -> a --from-stdin document: `ci` succeeded at check_completed, `main` tip
# $BASE committed at base_committed. Defaults: fresh. `extra` is merged last.
doc() {
  local comments="$1" check="${2:-2026-11-28T10:00:00Z}" base="${3:-2026-11-26T09:00:00Z}" queue="${4:-false}" extra="${5:-{\}}"
  jq -cn --arg c "$comments" --arg sha "$BASE" --arg check "$check" --arg base "$base" \
    --argjson queue "$queue" --argjson extra "$extra" \
    '{comments: $c, required: ["ci"],
      check_runs: [{name: "ci", status: "completed", conclusion: "success", started_at: $check, completed_at: $check}],
      statuses: null,
      base_tip: {sha: $sha, committed_at: $base}, merge_queue: $queue, base_ref: "main"} + $extra'
}

# run <labels> <stdin-doc> [verb flags...] -> sets OUT, RC
run() {
  local labels="$1" input="$2"; shift 2
  RC=0
  OUT="$(printf '%s\n' "$input" | "$LOOM_DAEMON_BIN" merge-pr release-hold --pr 9 --head-sha "$H" --operator alice --labels "$labels" --from-stdin "$@" 2>/dev/null)" || RC=$?
}

# --- the #13517 decision (unchanged) ------------------------------------------
run "$LBL" "$(doc "$good")"
assert_eq 0 "$RC" "happy path releases"
assert_contains "$OUT" "LOOM-HOLD-RELEASE-OK" "happy path prints the sentinel"
assert_contains "$OUT" "@alice" "audit comment names the operator"
assert_contains "$OUT" "champion:hold-released-by-operator head=$H" "audit comment carries the marker and head"

run "$LBL" "$(doc "<!-- champion:hold-state head=$OLD -->
<!-- loom:verdict-sha sha=$H verdict=approved -->")"
assert_eq 1 "$RC" "head moved since the hold refuses"
assert_contains "$OUT" "Nothing was written" "refusal says nothing was written"
# #14833: the stale-marker refusal names both SHAs and the recovery path.
assert_contains "$OUT" "hold-state head=$OLD" "refusal names the stale marker's head"
assert_contains "$OUT" "current head=$H" "refusal names the current head"
assert_contains "$OUT" "Rerun Champion on this PR" "refusal says to rerun Champion"
assert_contains "$OUT" "retry \`merge-pr.sh 9 --release-hold\`" "refusal says to retry --release-hold once the current hold is recorded"

run "$LBL" "$(doc "<!-- champion:hold-state head=$H -->
<!-- loom:verdict-sha sha=$OLD verdict=approved -->")"
assert_eq 1 "$RC" "head moved since the Judge approval refuses"

run "$LBL"$'\nloom:changes-requested' "$(doc "$good")"
assert_eq 1 "$RC" "an extra contradicting label refuses"

run "$LBL" "$(doc "<!-- loom:verdict-sha sha=$H verdict=approved -->")"
assert_eq 1 "$RC" "no hold-state marker refuses"

# --- #16907: a head reached from the recorded heads only by a base merge ------
# `gh pr update-branch` (the #16144 remedy above) mints a two-parent merge whose
# first parent is the approved head and whose second parent is the base tip, so
# the head no longer equals either marker's SHA and both exact-SHA refusals
# above fired on it. Live, the verb re-derives from git objects and the forge
# that NOTHING but clean automatic merges of the base branch separate a
# recorded head from the current head (verdict_equivalence::clean_merge, the
# #9416 evidence function); the fixture seam answers that question through the
# document's `head_lineage` row. Absent, it is the ordinary moved head.
MERGED=9999999888888877777776666666555555554444
carried="<!-- champion:hold-state head=$H -->
<!-- loom:verdict-sha sha=$H verdict=approved -->"
from_h='{"head_lineage": {"base_merge_from": ["'"$H"'"]}}'

run_head() { # <head-sha> <labels> <stdin-doc> [verb flags...] -> sets OUT, RC
  local head="$1" labels="$2" input="$3"; shift 3
  RC=0
  OUT="$(printf '%s\n' "$input" | "$LOOM_DAEMON_BIN" merge-pr release-hold --pr 9 --head-sha "$head" --operator alice --labels "$labels" --from-stdin "$@" 2>/dev/null)" || RC=$?
}

# Both markers name $H; the head is $H plus a clean merge of main -> release.
# The audit comment names the approved head, the head being merged, and what
# was proven about the path between them.
run_head "$MERGED" "$LBL" "$(doc "$carried" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z false "$from_h")"
assert_eq 0 "$RC" "a head reached from both recorded heads only by a base merge releases"
assert_contains "$OUT" "LOOM-HOLD-RELEASE-OK" "the carried head prints the sentinel"
assert_contains "$OUT" "@alice" "audit comment names the operator"
assert_contains "$OUT" "current head \`$MERGED\`" "audit comment names the head being merged"
assert_contains "$OUT" "Judge-approved head \`$H\`" "audit comment names the approved head"
assert_contains "$OUT" "Champion's hold-state head \`$H\`" "audit comment names the recorded hold-state head"
assert_contains "$OUT" "clean automatic merges of the base branch" "audit comment says what the head is made of"
assert_contains "$OUT" "champion:hold-released-by-operator head=$MERGED" "audit marker names the head being merged"
assert_not_contains "$OUT" "OVERRIDDEN" "a carried head is not an override"

# Either record may be the one that moved: Champion re-recorded its hold at
# the merged head with Judge's approval still on the old one, or the reverse.
run_head "$MERGED" "$LBL" "$(doc "<!-- champion:hold-state head=$MERGED -->
<!-- loom:verdict-sha sha=$H verdict=approved -->" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z false "$from_h")"
assert_eq 0 "$RC" "Judge's approval carries across the base merge when the hold is already at the merged head"
run_head "$MERGED" "$LBL" "$(doc "<!-- champion:hold-state head=$H -->
<!-- loom:verdict-sha sha=$MERGED verdict=approved -->" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z false "$from_h")"
assert_eq 0 "$RC" "Champion's hold-state head carries across the base merge when Judge approved the merged head"

# An abbreviated marker SHA names the same commit as the full one on record.
run_head "$MERGED" "$LBL" "$(doc "<!-- champion:hold-state head=$H -->
<!-- loom:verdict-sha sha=${H:0:7} verdict=approved -->" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z false "$from_h")"
assert_eq 0 "$RC" "an abbreviated verdict SHA matches the recorded lineage head"

# Nothing on record for a moved head: the existing refusals, byte for byte.
run_head "$MERGED" "$LBL" "$(doc "$carried")"
assert_eq 1 "$RC" "a moved head with no base-merge lineage on record still refuses"
assert_contains "$OUT" "the head moved since Champion's hold (hold-state head=$H, current head=$MERGED)" "the hold-state refusal is unchanged"
run_head "$MERGED" "$LBL" "$(doc "<!-- champion:hold-state head=$MERGED -->
<!-- loom:verdict-sha sha=$H verdict=approved -->")"
assert_eq 1 "$RC" "the Judge refusal is unchanged without a lineage"
assert_contains "$OUT" "the head moved since the Judge approval (approved head=$H, current head=$MERGED)" "the Judge refusal is unchanged"

# A lineage that answers for some OTHER commit carries nothing.
run_head "$MERGED" "$LBL" "$(doc "$carried" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z false '{"head_lineage": {"base_merge_from": ["'"$OLD"'"]}}')"
assert_eq 1 "$RC" "a lineage from another head does not cover the recorded one"
assert_contains "$OUT" "the head moved since Champion's hold" "an unrelated lineage leaves the hold-state refusal"

# Fail closed: an unreadable ancestry refuses and names the cause. The refusal
# keeps the "head moved" wording, and --allow-stale-checks (#16144) does not
# reach it: that override is the stale-check guard's, not the head checks'.
run_head "$MERGED" "$LBL" "$(doc "$carried" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z false '{"head_lineage": {"unreadable": "the clone is shallow"}}')"
assert_eq 1 "$RC" "an unreadable ancestry refuses"
assert_contains "$OUT" "the head moved since Champion's hold" "an unreadable ancestry is still reported as a moved head"
assert_contains "$OUT" "could not be determined: the clone is shallow" "the refusal names why the ancestry could not be read"
assert_contains "$OUT" "An unreadable ancestry is not permission to release" "the refusal states the fail-closed rule"
assert_contains "$OUT" "Nothing was written" "an unreadable ancestry writes nothing"
assert_not_contains "$OUT" "LOOM-HOLD-RELEASE-OK" "an unreadable ancestry prints no sentinel"
run_head "$MERGED" "$LBL" "$(doc "<!-- champion:hold-state head=$MERGED -->
<!-- loom:verdict-sha sha=$H verdict=approved -->" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z false '{"head_lineage": {"unreadable": "gh is down"}}')"
assert_eq 1 "$RC" "an unreadable ancestry behind an approved marker refuses"
assert_contains "$OUT" "the head moved since the Judge approval" "the Judge head check fails closed the same way"
assert_contains "$OUT" "could not be determined: gh is down" "the Judge refusal names the cause"
run_head "$MERGED" "$LBL" "$(doc "$carried" 2026-11-22T10:00:00Z 2026-12-01T09:00:00Z false '{"head_lineage": {"unreadable": "gh is down"}}')" --allow-stale-checks
assert_eq 1 "$RC" "--allow-stale-checks does not override an unreadable ancestry"
run_head "$MERGED" "$LBL" "$(doc "$carried")" --allow-stale-checks
assert_eq 1 "$RC" "--allow-stale-checks does not carry a head with nothing on record"

# A malformed row is an unreadable input (exit 2), never a silent default.
run_head "$MERGED" "$LBL" "$(doc "$carried" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z false '{"head_lineage": {"base_merge_from": "abcdef1234567890abcdef1234567890abcdef12"}}')"
assert_eq 2 "$RC" "a head_lineage row that is not the documented shape is a usage error"
run_head "$MERGED" "$LBL" "$(doc "$carried" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z false '{"head_lineage": {"base_merge_from": ["not-a-sha"]}}')"
assert_eq 2 "$RC" "a head_lineage head that is not hex is a usage error"
run_head "$MERGED" "$LBL" "$(doc "$carried" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z false '{"head_lineage": {"base_merge_from": ["'"$H"'"], "unreadable": "gh is down"}}')"
assert_eq 2 "$RC" "a row that both carries and cannot answer is a usage error"
assert_not_contains "$OUT" "LOOM-HOLD-RELEASE-OK" "a malformed row never releases"

# The #16144 guard still governs a carried head exactly as an unmoved one:
# stale checks refuse, and the override releases and says so.
run_head "$MERGED" "$LBL" "$(doc "$carried" 2026-11-22T10:00:00Z 2026-12-01T09:00:00Z false "$from_h")"
assert_eq 1 "$RC" "a carried head with stale checks still refuses"
assert_contains "$OUT" "\`ci\` completed 2026-11-22T10:00:00Z" "the stale refusal is the guard's own"
run_head "$MERGED" "$LBL" "$(doc "$carried" 2026-11-22T10:00:00Z 2026-12-01T09:00:00Z false "$from_h")" --allow-stale-checks
assert_eq 0 "$RC" "--allow-stale-checks on a carried head releases"
assert_contains "$OUT" "**OVERRIDDEN with \`--allow-stale-checks\`**" "the override on a carried head is on record"
assert_contains "$OUT" "Judge-approved head \`$H\`" "the override audit still names the approved head"
run_head "$MERGED" "$LBL" "$(doc "$carried" 2026-11-22T10:00:00Z 2026-12-01T09:00:00Z true "$from_h")"
assert_eq 0 "$RC" "a merge-queue base still skips the guard on a carried head"

# --- the #16144 stale-check guard ---------------------------------------------
# Checks on 2026-11-22; main moved on 2026-12-01 -> refuse, nothing written.
run "$LBL" "$(doc "$good" 2026-11-22T10:00:00Z 2026-12-01T09:00:00Z)"
assert_eq 1 "$RC" "required check older than the base tip refuses"
assert_contains "$OUT" "Merge blocked: --release-hold refused for PR #9" "stale refusal is a Merge blocked"
assert_contains "$OUT" "\`ci\` completed 2026-11-22T10:00:00Z" "refusal names the stale check and its completion time"
assert_contains "$OUT" "\`main\` tip $BASE was committed at 2026-12-01T09:00:00Z" "refusal names the base tip SHA and time"
assert_contains "$OUT" "\`gh pr update-branch 9\`" "refusal prints the refresh command"
assert_contains "$OUT" "retry \`merge-pr.sh 9 --release-hold\`" "refusal says to retry after refreshing"
assert_contains "$OUT" "\`--allow-stale-checks\`" "refusal names the override"
assert_contains "$OUT" "Nothing was refreshed, waited for or retried" "refusal states it refreshed nothing (#12063)"
assert_contains "$OUT" "Nothing was written" "stale refusal writes nothing"
assert_not_contains "$OUT" "LOOM-HOLD-RELEASE-OK" "stale refusal prints no sentinel"

# Base tip older than the checks -> release; the audit comment records what
# the guard compared. Equal timestamps count as fresh (not "before").
run "$LBL" "$(doc "$good" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z)"
assert_eq 0 "$RC" "base tip older than the checks releases"
assert_contains "$OUT" "required check \`ci\` completed 2026-11-28T10:00:00Z, after \`main\` tip $BASE was committed at 2026-11-26T09:00:00Z" "audit comment records the comparison"
assert_not_contains "$OUT" "OVERRIDDEN" "no override recorded when the flag was not passed"
run "$LBL" "$(doc "$good" 2026-11-28T10:00:00Z 2026-11-28T10:00:00Z)"
assert_eq 0 "$RC" "check completed exactly at the base tip is not 'before' it"

# Several required checks with differing times: the newest successful one governs.
run "$LBL" "$(doc "$good" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z false '{
  "required": ["lint", "ci"],
  "check_runs": [
    {"name": "lint", "status": "completed", "conclusion": "success", "started_at": "2026-11-22T10:00:00Z", "completed_at": "2026-11-22T10:00:00Z"},
    {"name": "ci", "status": "completed", "conclusion": "success", "started_at": "2026-11-28T10:00:00Z", "completed_at": "2026-11-28T10:00:00Z"}
  ]}')"
assert_eq 0 "$RC" "newest successful required check (ci) postdates the tip -> release despite stale lint"
assert_contains "$OUT" "required check \`ci\` completed 2026-11-28T10:00:00Z" "the newest check is the one on record"
run "$LBL" "$(doc "$good" 2026-11-28T10:00:00Z 2026-11-27T09:00:00Z false '{
  "required": ["lint", "ci"],
  "check_runs": [
    {"name": "lint", "status": "completed", "conclusion": "success", "started_at": "2026-11-22T10:00:00Z", "completed_at": "2026-11-22T10:00:00Z"},
    {"name": "ci", "status": "completed", "conclusion": "success", "started_at": "2026-11-26T10:00:00Z", "completed_at": "2026-11-26T10:00:00Z"}
  ]}')"
assert_eq 1 "$RC" "every successful required check predates the tip -> refuse"
assert_contains "$OUT" "\`ci\` completed 2026-11-26T10:00:00Z" "the refusal names the NEWEST stale check, not the oldest"

# Override: release, and the audit comment says so.
run "$LBL" "$(doc "$good" 2026-11-22T10:00:00Z 2026-12-01T09:00:00Z)" --allow-stale-checks
assert_eq 0 "$RC" "--allow-stale-checks releases a stale head"
assert_contains "$OUT" "LOOM-HOLD-RELEASE-OK" "override prints the sentinel"
assert_contains "$OUT" "**OVERRIDDEN with \`--allow-stale-checks\`**" "audit comment records the override"
assert_contains "$OUT" "\`ci\` completed 2026-11-22T10:00:00Z, before \`main\` tip $BASE" "audit comment records what the override covered"
run "$LBL" "$(doc "$good" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z)" --allow-stale-checks
assert_eq 0 "$RC" "--allow-stale-checks on a fresh head still releases"
assert_contains "$OUT" "the override was not needed" "audit comment says the override was not needed"

# Merge-queue base: the queue re-tests the merged result, so the guard skips.
run "$LBL" "$(doc "$good" 2026-11-22T10:00:00Z 2026-12-01T09:00:00Z true)"
assert_eq 0 "$RC" "merge-queue base skips the guard"
assert_contains "$OUT" "a merge queue re-tests the merged result on \`main\`" "audit comment records the skip"

# Fail closed: an undated success, an unreadable base tip, a missing key.
run "$LBL" "$(doc "$good" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z false '{
  "check_runs": [{"name": "ci", "status": "completed", "conclusion": "success", "started_at": "2026-11-28T10:00:00Z", "completed_at": null}]}')"
assert_eq 1 "$RC" "a success with no completed_at refuses"
assert_contains "$OUT" "required check \`ci\` succeeded but reported no completed_at" "refusal names the undated check"
run "$LBL" "$(doc "$good" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z false '{"base_tip": null}')"
assert_eq 1 "$RC" "a missing base tip refuses once there is a check to compare"
assert_contains "$OUT" "\`main\` branch tip could not be read" "refusal names the unreadable base tip"
assert_contains "$OUT" "An unreadable guard is not permission to merge" "refusal states the fail-closed rule"
run "$LBL" "$(printf '%s\n' "$(doc "$good")" | jq -c 'del(.required)')"
assert_eq 1 "$RC" "a document without its required contexts refuses (unreadable, not none)"
run "$LBL" "$(doc "$good" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z false '{"base_tip": null}')" --allow-stale-checks
assert_eq 0 "$RC" "--allow-stale-checks also covers an unreadable guard"
assert_contains "$OUT" "**OVERRIDDEN with \`--allow-stale-checks\`**" "the override of an unreadable guard is on record"

# Zero successful required checks is the required-context gate's to refuse
# (#10688), not this guard's: pending -> not stale, no refusal from here.
run "$LBL" "$(doc "$good" 2026-11-28T10:00:00Z 2026-11-26T09:00:00Z false '{
  "check_runs": [{"name": "ci", "status": "in_progress", "conclusion": null, "started_at": "2026-11-28T10:00:00Z", "completed_at": null}]}')"
assert_eq 0 "$RC" "a pending required check is not a stale-check refusal"

# Without --from-stdin the live reads need --repo: exit 2, never a silent skip.
RC=0
OUT="$(printf '%s\n' "$good" | "$LOOM_DAEMON_BIN" merge-pr release-hold --pr 9 --head-sha "$H" --operator alice --labels "$LBL" 2>/dev/null)" || RC=$?
assert_eq 2 "$RC" "no --repo and no --from-stdin is a usage error"
assert_not_contains "$OUT" "LOOM-HOLD-RELEASE-OK" "the guard is never skipped by omission"

# #16486: the operator must be a plausible forge login. A gh error body that
# reached stdout (the fleet facade's 403 JSON) must never be recorded as the
# releasing operator.
run_op() { # <operator> -> sets OUT, RC
  RC=0
  OUT="$(printf '%s\n' "$(doc "$good")" | "$LOOM_DAEMON_BIN" merge-pr release-hold --pr 9 --head-sha "$H" --operator "$1" --labels "$LBL" --from-stdin 2>/dev/null)" || RC=$?
}
run_op '{"message":"Resource not accessible by integration","status":"403"}'
assert_eq 1 "$RC" "a JSON 403 body as the operator refuses"
assert_contains "$OUT" "forge login could not be read" "JSON operator refusal names the unreadable login"
assert_contains "$OUT" "Nothing was written" "JSON operator refusal says nothing was written"
run_op $'alice\n'
assert_eq 1 "$RC" "an operator with a trailing newline refuses"
run_op "app/loom"
assert_eq 1 "$RC" "a bot spelling as the operator refuses"
run_op "a-human"
assert_eq 0 "$RC" "a plain hyphenated login still releases"
assert_contains "$OUT" "@a-human" "audit comment names the hyphenated operator"

# #16486: _release_champion_hold drives the real verb with a gh whose failed
# `api user` prints an error body on stdout (as the fleet facade does) and exits
# non-zero. The release must refuse, in --dry-run and live alike.
HOLD_FN="$(grep '^_release_champion_hold() {' "$MERGE_PR_SRC")"
[[ -n "$HOLD_FN" ]] || { echo "FATAL: could not extract _release_champion_hold" >&2; exit 2; }
HOLD_OUT_FILE="$(mktemp)"
# _release_champion_hold passes --repo/--base-ref (live forge reads, #16144);
# this case is about the operator login, so route the verb through a wrapper
# that feeds it an empty-requirements --from-stdin document instead of the forge.
HOLD_DAEMON="$(mktemp)"
cat >"$HOLD_DAEMON" <<WRAP
#!/usr/bin/env bash
args=(); skip=0
for a in "\$@"; do
  if [[ \$skip == 1 ]]; then skip=0; continue; fi
  case "\$a" in --repo|--base-ref) skip=1 ;; *) args+=("\$a") ;; esac
done
jq -cn --arg c "\$(cat)" '{comments: \$c, required: [], check_runs: []}' | exec "$LOOM_DAEMON_BIN" "\${args[@]}" --from-stdin
WRAP
chmod +x "$HOLD_DAEMON"
# shellcheck disable=SC2034  # the variables below are read by the eval'd _release_champion_hold
(
  eval "$HOLD_FN"
  gh() { echo '{"message":"Resource not accessible by integration","status":"403"}'; return 1; }
  _trusted_pr_comments() { printf '%s\n' "$good"; }
  _mp_daemon_roll_hint() { :; }
  warning() { echo "WARN: $*"; }
  error() { echo "ERROR: $*"; exit 1; }
  LOOM_DAEMON_BIN="$HOLD_DAEMON"; RELEASE_HOLD=true; PR_NUMBER=9; PR_JSON='{"base":{"ref":"main"}}'; PR_HEAD_SHA="$H"; PR_LABELS="$LBL"; REPO_NWO=o/r
  DRY_RUN=true; _release_champion_hold
  DRY_RUN=false; _release_champion_hold
) >"$HOLD_OUT_FILE" 2>&1 && RC=0 || RC=$?
OUT="$(cat "$HOLD_OUT_FILE")"; rm -f "$HOLD_OUT_FILE" "$HOLD_DAEMON"
assert_contains "$OUT" "[dry-run] Would BLOCK" "--dry-run blocks when gh api user fails with a body on stdout"
assert_not_contains "$OUT" "Would release" "--dry-run does not claim a release as the error body"
assert_eq 1 "$RC" "live --release-hold errors when gh api user fails with a body on stdout"
assert_contains "$OUT" "ERROR: Merge blocked: --release-hold refused" "live refusal is the fail-closed message"

# --- merge-pr.sh wiring --------------------------------------------------------
assert_contains "$(cat "$MERGE_PR_SRC")" "--release-hold) RELEASE_HOLD=true" "script parses --release-hold"
assert_contains "$(cat "$MERGE_PR_SRC")" "--allow-stale-checks) ALLOW_STALE_CHECKS=true" "script parses --allow-stale-checks"
assert_contains "$(cat "$MERGE_PR_SRC")" "merge-pr release-hold --pr \"\$PR_NUMBER\" --head-sha \"\$PR_HEAD_SHA\" --operator \"\$op\" --labels \"\$PR_LABELS\" --repo \"\$REPO_NWO\" --base-ref" "script passes --repo/--base-ref so the guard reads the forge"
assert_contains "$(cat "$MERGE_PR_SRC")" '[[ "${ALLOW_STALE_CHECKS:-false}" != "true" ]] || sg=(--allow-stale-checks)' "script passes --allow-stale-checks through to the verb"
assert_contains "$(cat "$MERGE_PR_SRC")" '--allow-stale-checks is valid only together with --release-hold' "--allow-stale-checks without --release-hold is an error"
# The flag is read in exactly one place: inside the --release-hold decision
# (a no-op unless RELEASE_HOLD), so the normal merge flow gains no guard.
hold_fn="$(grep '^_release_champion_hold() {' "$MERGE_PR_SRC")"
assert_contains "$hold_fn" '[[ "$RELEASE_HOLD" == "true" ]] || return 0' "the guard's only caller is a no-op without --release-hold"
assert_eq 1 "$(grep -c 'sg=(--allow-stale-checks)' "$MERGE_PR_SRC")" "the stale-check flag is wired in one place only"
assert_not_contains "$hold_fn" "forge_gh_" "the decision half makes no forge writes"

bare="$("$LOOM_DAEMON_BIN" merge-pr verdict-contradiction --pr 9 --head-sha "$H" --labels "$LBL" || true)"
assert_contains "$bare" "merge-pr.sh 9 --release-hold" "bare refusal on the hold shape names --release-hold"

# --- #18107: a merge-queue repository, end to end ------------------------------
# The required-context gate holds (exit 5) for `loom/merge-authorization`,
# which only the queue handoff posts, and the handoff's protected-file gate
# asks for the operator's release first. Below, the SHIPPED merge-pr.sh and the
# REAL daemon run against a fake forge, through both entry paths: the native
# `merge-precondition` gate and the retained shell steps. Writes are asserted
# in order, and nothing merges, enqueues or posts a status. The next Champion
# pass uses the same forge, including the operator's actual audit comment.
# shellcheck source=lib/write-scope-fixture.sh
source "$TEST_DIR/lib/write-scope-fixture.sh"
REAL="$LOOM_DAEMON_BIN"
T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
NWO=loom-test-owner/loom-test-repo
MOVED=1111111222222233333334444444555555556666

mkdir -p "$T/bin" "$T/repo/.loom" "$T/home"
# The real #9548 write-scope gate admits the fixture checkout for a real reason.
WRITE_SCOPE_INNER_GH="$T/bin/gh" write_scope_register "$T/repo" "$NWO"

# --- the fake forge --------------------------------------------------------------
# State is files under $T/s. Every write is appended to $T/s/writes; a request
# the fake does not know fails and is logged, so no case passes on a silent 404.
cat >"$T/bin/gh" <<'EOF'
#!/usr/bin/env bash
S="$FAKE_STATE"
printf '%s\n' "$*" >>"$S/gh.argv"
# `-i` callers (the paginated reads) want the status line and headers first.
INCLUDE=""; for a in "$@"; do case "$a" in -i | --include) INCLUDE=1 ;; esac; done
emit() {
    [ -z "$INCLUDE" ] || printf 'HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n\r\n'
    if [ -n "$JQ" ]; then jq -r "$JQ" <<<"$1"; else printf '%s\n' "$1"; fi
}
JQ=""; METHOD=""; PATHARG=""; BODY=""; args=("$@")
for ((i = 0; i < ${#args[@]}; i++)); do
    case "${args[i]}" in
        --jq | -q) JQ="${args[i + 1]}" ;;
        --method | -X) METHOD="${args[i + 1]}" ;;
        -f | -F | --field | --raw-field) v="${args[i + 1]}"; [[ "$v" != body=* ]] || BODY="${v#body=}" ;;
        --input) BODY="$(jq -r '.body // empty' "${args[i + 1]}")" ;;
        repos/* | user | graphql | /repos/*) PATHARG="${args[i]#/}" ;;
    esac
done
labels() { jq -Rn '[inputs | select(length > 0) | {name: .}]' <"$S/labels"; }
pr_doc() {
    local head base body="Closes #1"; head="$(cat "$S/head")"; base="$(cat "$S/base" 2>/dev/null || echo main)"
    if [ -e "$S/body" ]; then
        body="$(cat "$S/body")"
        if [ -e "$S/initial_read" ] && [ -e "$S/body.after" ]; then
            body="$(cat "$S/body.after")"
        fi
        touch "$S/initial_read"
    fi
    if [ -e "$S/labels.after" ]; then
        [ ! -e "$S/initial_read" ] || cp "$S/labels.after" "$S/labels"
        touch "$S/initial_read"
    fi
    # Retarget after the initial read without touching the head.
    if [ -e "$S/retarget" ]; then
        [ ! -e "$S/initial_read" ] || base=release
        touch "$S/initial_read"
    fi
    # `$S/head.after` moves the head once it has been read `$S/head.reads` times.
    if [ -e "$S/head.after" ]; then
        n="$(cat "$S/head.count" 2>/dev/null || echo 0)"; echo $((n + 1)) >"$S/head.count"
        [ "$n" -lt "$(cat "$S/head.reads")" ] || head="$(cat "$S/head.after")"
    fi
    jq -n --arg h "$head" --arg b "$FAKE_BASE" --arg ref "$base" --argjson l "$(labels)" --arg r "$FAKE_NWO" \
        --slurpfile comments "$S/comments.json" --arg body "$body" \
        '{number: 7, state: "open", merged: false, title: "t", body: $body, labels: $l,
          head: {sha: $h, ref: "feature/issue-1", repo: {full_name: $r}},
          base: {ref: $ref, sha: $b, repo: {full_name: $r}},
          user: {login: "dev", type: "User"}, changed_files: 1, mergeable: true,
          mergeable_state: "blocked", draft: false, comments: ($comments[0] | length), auto_merge: null}'
}
case "$1 ${2:-}" in
    "--version ") echo "gh version 2.60.0"; exit 0 ;;
    "repo view") emit "{\"nameWithOwner\":\"$FAKE_NWO\"}"; exit 0 ;;
    "pr list") emit '[]'; exit 0 ;;
    "pr view")
        emit "$(jq -n --arg h "$(cat "$S/head")" --argjson l "$(labels)" --slurpfile c "$S/comments.json" \
            '{headRefOid: $h, labels: $l, comments: ($c[0] | map({author: .user, body}))}')"
        exit 0 ;;
    "issue edit" | "pr edit")
        label=""
        for ((i = 0; i < ${#args[@]}; i++)); do [ "${args[i]}" != --remove-label ] || label="${args[i + 1]}"; done
        [ -n "$label" ] || { echo "UNKNOWN $*" >>"$S/unknown"; exit 1; }
        [ ! -e "$S/label_fails" ] || { echo "HTTP 403: Resource not accessible" >&2; exit 1; }
        echo "UNLABEL $label" >>"$S/writes"
        grep -vxF "$label" "$S/labels" >"$S/l.tmp"; mv "$S/l.tmp" "$S/labels"; exit 0 ;;
    "pr comment" | "issue comment")
        for ((i = 0; i < ${#args[@]}; i++)); do [ "${args[i]}" != --body ] || BODY="${args[i + 1]}"; done
        PATHARG="repos/$FAKE_NWO/issues/7/comments"; METHOD=POST ;;
    "pr merge") echo "MERGE $*" >>"$S/writes"; exit 1 ;;
esac
R="repos/$FAKE_NWO"
PATHARG="${PATHARG//repos\/\{owner\}\/\{repo\}/$R}"
case "$PATHARG" in
    user) emit '{"login":"alice","type":"User"}' ;;
    "$R") emit '{"owner":{"type":"Organization","login":"loom-test-owner"},"default_branch":"main","archived":false,"allow_squash_merge":true,"full_name":"loom-test-owner/loom-test-repo","permissions":{"push":true}}' ;;
    "$R"/pulls/7) emit "$(pr_doc)" ;;
    "$R"/issues/9)
        if [[ -e "$S/move_on_lookup" ]]; then
            echo "$FAKE_MOVED" >"$S/head"
            emit '{"state":"closed"}'
        else
            emit '{"state":"open"}'
        fi ;;
    "$R"/issues/7/labels*) emit "$(labels)" ;;
    "$R"/pulls/7/files*) emit '[{"filename":"defaults/credentials.md","status":"modified","patch":"+allow additional access"}]' ;;
    graphql)
        case "$*" in
            *branchProtectionRule*)
                if [[ -e "$S/classic.denied" ]]; then
                    echo "gh: Resource not accessible by integration (HTTP 403)" >&2
                    exit 1
                fi
                if [[ -e "$S/classic.json" ]]; then emit "$(cat "$S/classic.json")"; else emit '{"data":{"repository":{"ref":{"branchProtectionRule":null}}}}'; fi ;;
            *enqueuePullRequest*)
                [[ "$*" == *"expectedHeadOid=$(cat "$S/head")"* ]] || exit 1
                echo "ENQUEUE $(cat "$S/head")" >>"$S/writes"
                emit '{"data":{"enqueuePullRequest":{"mergeQueueEntry":{"state":"QUEUED","position":1}}}}' ;;
            *mergeQueueEntry*)
                emit "$(jq -n --arg h "$(cat "$S/head")" \
                    '{data:{repository:{pullRequest:{id:"PR_7",state:"OPEN",headRefOid:$h,mergeQueueEntry:null}}}}')" ;;
            *) echo "UNKNOWN $*" >>"$S/unknown"; exit 1 ;;
        esac ;;
    "$R"/issues/7/comments*)
        # A request with a body is a post; anything else is the listing.
        if [ "$METHOD" = POST ] || [ -n "$BODY" ]; then
            [ ! -e "$S/comment_fails" ] || { echo "HTTP 502" >&2; exit 1; }
            echo "COMMENT $(grep -o 'champion:hold-released-by-operator head=[0-9a-f]*' <<<"$BODY" || echo other)" >>"$S/writes"
            jq --arg body "$BODY" --arg login "${FAKE_ACTOR:-alice}" \
                '. + [{id: (length + 1), created_at: "2026-12-02T00:02:00Z", body: $body,
                    author_association: "OWNER", user: {login: $login, type: (if $login == "alice" then "User" else "Bot" end)},
                    html_url: "https://example.invalid/c"}]' "$S/comments.json" >"$S/c.tmp" || exit 1
            mv "$S/c.tmp" "$S/comments.json"
            # A second actor parks the PR while the audit POST is in flight.
            [ ! -e "$S/body.on_post" ] || cp "$S/body.on_post" "$S/body"
            emit "$(jq 'last' "$S/comments.json")"
        else
            emit "$(cat "$S/comments.json")"
        fi ;;
    "$R"/rules/branches/*)
        # Two pages: `$S/rules.page2.json` is served only for `page=2`.
        [[ "$PATHARG" == "$R/rules/branches/$(cat "$S/base" 2>/dev/null || echo main)"* ]] || { emit '[]'; exit 0; }
        case "$PATHARG" in
            *page=2*) emit "$(cat "$S/rules.page2.json" 2>/dev/null || echo '[]')" ;;
            *) emit "$(cat "$S/rules.json")" ;;
        esac ;;
    "$R"/branches/stable) emit "$(jq -n --arg sha "$FAKE_BASE" '{protected: false, commit: {sha: $sha, commit: {committer: {date: "2026-12-01T00:00:00Z"}}}}')" ;;
    "$R"/branches/main/protection*) echo "gh: Branch not protected (HTTP 404)" >&2; exit 1 ;;
    "$R"/branches/main)
        branch='{"protected":false}'
        if [[ -e "$S/branch.json" ]]; then branch="$(cat "$S/branch.json")"; fi
        emit "$(jq --arg sha "$FAKE_BASE" '.commit = {sha: $sha, commit: {committer: {date: "2026-12-01T00:00:00Z"}}}' <<<"$branch")" ;;
    "$R"/commits/*/check-runs*) [ ! -e "$S/checks_down" ] || { echo "HTTP 502" >&2; exit 1; }; emit "$(cat "$S/checks.json")" ;;
    "$R"/commits/*/status*) emit "$(cat "$S/status.json")" ;;
    "$R"/statuses/*) echo "STATUS $*" >>"$S/writes"; emit '{}' ;;
    "$R"/pulls/7/merge) echo "MERGE $*" >>"$S/writes"; exit 1 ;;
    "$R"/pulls\?*) emit '[]' ;;
    *)
        echo "UNKNOWN $*" >>"$S/unknown"
        [[ "$*" != *enqueuePullRequest* && "$*" != *mergePullRequest* ]] || echo "MERGE $*" >>"$S/writes"
        exit 1 ;;
esac
EOF
chmod +x "$T/bin/gh"

# Hide the native gate for the retained path. A pre-#18107 daemon also
# lacks queue-release, and must prove direct mode before a pending release.
cat >"$T/bin/daemon-shim" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >>"\$FAKE_STATE/daemon.argv"
if [ "\$1 \$2" = "merge-pr --help" ]; then
    "$REAL" "\$@" | grep -Ev "\$(cat "\$FAKE_STATE/hidden")"
    exit 0
fi
if [ "\$1 \$2 \$3" = "forge merge-queue mode" ] && [ -e "\$FAKE_STATE/mode_fails" ]; then
    echo 'merge-queue: mode=direct source=default'
    exit 1
fi
exec "$REAL" "\$@"
EOF
chmod +x "$T/bin/daemon-shim"

# Use the real queue handoff with a local status broker. Its dry-run probe
# precedes the write, so log only the actual status and its target.
cat >"$T/bin/status-writer" <<'EOF'
#!/usr/bin/env bash
case " $* " in *" --dry-run "*) exit 0 ;; esac
printf 'STATUS %s\n' "$*" >>"$FAKE_STATE/writes"
EOF
chmod +x "$T/bin/status-writer"
jq -n --arg writer "$T/bin/status-writer" '{forge: {mergeQueue: {statusCommand: [$writer]}}}' >"$T/repo/.loom/config.json"
ln -s "$REAL" "$T/bin/loom-daemon"
ln -s "$HELPERS_DIR" "$T/repo/.loom/scripts"

# Run the same prompt blocks as the standalone critical-file tick and Step 3
# suites, with the remaining criteria satisfied. Carry the pin in their
# handoff line into the separate Step 3 shell.
PROMPTS="$HELPERS_DIR/../.claude/commands/loom"
[[ -d "$PROMPTS" ]] || PROMPTS="$HELPERS_DIR/../../.claude/commands/loom"
awk '/^```bash$/{f=1;next} /^```$/{f=0} f' "$PROMPTS/champion-critical-file-hold.md" |
    sed 's/^PR_NUMBER=<number>$/PR_NUMBER=7/' >"$T/tick.sh"
awk '/^```bash$/{buf="";f=1;next} /^```$/{if(f&&buf~/merge-queue step/){printf "%s",buf;exit} f=0} f{buf=buf $0 "\n"}' \
    "$PROMPTS/champion-pr-merge.md" >"$T/step3.sh"

champion_pass() {
    local tick step released
    local -a env_args=(HOME="$T/home" PATH="$T/bin:/usr/local/bin:/usr/bin:/bin"
        FAKE_STATE="$T/s" FAKE_NWO="$NWO" FAKE_BASE="$BASE" FAKE_ACTOR='loom-fleet-dispatch[bot]'
        LOOM_DAEMON_SELF_BIN="$REAL" LOOM_DAEMON_BIN="$REAL" LOOM_GH_BIN="$T/bin/gh"
        LOOM_WRITE_SCOPE_CACHE_DIR="$LOOM_WRITE_SCOPE_CACHE_DIR" LOOM_INSTALLATION_SNAPSHOT=0
        LOOM_MERGE_MODE=queue CRITICAL_FILES_RESULT=FAIL)
    tick="$(cd "$T/repo" && env -i "${env_args[@]}" bash "$T/tick.sh" 2>&1)"
    assert_contains "$tick" "CF-RELEASED-HANDOFF pr=7 head=$H" "$path: Champion respects the released head"
    released="$(sed -n 's/^CF-RELEASED-HANDOFF pr=7 head=\([0-9a-f]*\):.*/\1/p' <<<"$tick")"
    step="$(cd "$T/repo" && env -i "${env_args[@]}" CF_HANDOFF=1 CF_HANDOFF_SHA="$released" \
        EXPECTED_HEAD="$released" bash "$T/step3.sh" 7 2>&1)"
    assert_contains "$step" "LOOM-MERGE-QUEUE-HANDED-OFF pr=7 head=$H" "$path: Step 3 hands off the released SHA"
    assert_grep "^STATUS .*--sha $H --context loom/merge-authorization --state success " "$T/s/writes" "$path: authorizes the released SHA"
    assert_grep "^ENQUEUE $H$" "$T/s/writes" "$path: enqueues the released SHA"
    assert_grep "loom:merge-decision head=$H kept-set=operator-release" "$T/s/comments.json" "$path: the queue accepts the operator's posted release"
    assert_no_grep "^MERGE " "$T/s/writes" "$path: no direct merge"
}

# check_run <name> <conclusion | ""> -> one check-run row ("" = still running).
check_run() {
    jq -cn --arg n "$1" --arg c "$2" '{name: $n, app: {id: 42}, status: (if $c == "" then "in_progress" else "completed" end),
        conclusion: (if $c == "" then null else $c end), started_at: "2026-12-02T00:00:00Z",
        completed_at: (if $c == "" then null else "2026-12-02T00:01:00Z" end)}'
}

queue_reset() { # a held, Judge-approved PR on a queue repo whose only gap is the authorization
    S="$T/s"; rm -rf "$S"; mkdir -p "$S"; : >"$S/writes"
    printf 'loom:pr\nloom:blocked\n' >"$S/labels"
    echo "$H" >"$S/head"
    echo queue >"$S/mode"
    jq -n --arg h "$H" '[
        {id: 1, author_association: "NONE", user: {login: "loom-fleet-dispatch[bot]", type: "Bot"}, created_at: "2026-12-02T00:00:00Z",
         body: "<!-- champion:critical-file-hold -->\n<!-- champion:hold-state head=\($h) -->\n**Champion: Holding for Human Merge — Critical File**"},
        {id: 2, author_association: "OWNER", user: {login: "alice", type: "User"}, created_at: "2026-12-02T00:01:00Z",
         body: "Approved.\n<!-- loom:verdict-sha sha=\($h) verdict=approved -->"}]' >"$S/comments.json"
    jq -n '[{type: "merge_queue", ruleset_id: 1, parameters: {}},
            {type: "required_status_checks", ruleset_id: 1, parameters: {required_status_checks:
                [{context: "ci", integration_id: 42}, {context: "loom/merge-authorization"}]}}]' >"$S/rules.json"
    echo "{\"total_count\":1,\"check_runs\":[$(check_run ci success)]}" >"$S/checks.json"
    echo '{"total_count":0,"statuses":[]}' >"$S/status.json"
}

# queue_run <native|retained|legacy-native|legacy-retained> [merge-pr.sh flags...] -> OUT, RC, WRITES (";"-joined)
queue_run() {
    local path="$1" bin="$REAL"; shift
    case "$path" in
        retained) echo '^ *merge-precondition' >"$T/s/hidden" ;;
        legacy-native) echo '^ *queue-release' >"$T/s/hidden" ;;
        legacy-retained) echo '^ *(merge-precondition|queue-release)' >"$T/s/hidden" ;;
    esac
    [ "$path" = native ] || bin="$T/bin/daemon-shim"
    RC=0
    OUT="$(cd "$T/repo" && env -i HOME="$T/home" PATH="$T/bin:/usr/local/bin:/usr/bin:/bin" \
        FAKE_STATE="$T/s" FAKE_NWO="$NWO" FAKE_BASE="$BASE" FAKE_MOVED="$MOVED" \
        LOOM_DAEMON_BIN="$bin" LOOM_DAEMON_SELF_BIN="$bin" LOOM_GH_BIN="$LOOM_GH_BIN" \
        LOOM_WRITE_SCOPE_CACHE_DIR="$LOOM_WRITE_SCOPE_CACHE_DIR" LOOM_INSTALLATION_SNAPSHOT=0 \
        LOOM_MERGE_MODE="$(cat "$T/s/mode")" \
        bash "$MERGE_PR_SRC" 7 --release-hold "$@" 2>&1)" || RC=$?
    WRITES="$(paste -sd';' "$T/s/writes")"
}
label() { grep -qxF loom:blocked "$T/s/labels" && echo present || echo absent; }

RECORDED="COMMENT champion:hold-released-by-operator head=$H;UNLABEL loom:blocked"

for path in native retained; do
    echo "=== $path path ==="
    queue_reset; queue_run "$path"
    assert_eq 5 "$RC" "$path: queue repo, only the authorization unreported -> exit 5"
    assert_eq "$RECORDED" "$WRITES" "$path: audit comment, THEN the label; no merge, enqueue or status"
    assert_contains "$OUT" "Released Champion hold on PR #7 as @alice" "$path: says the release was recorded"
    assert_contains "$OUT" "Champion hands PR #7 to the merge queue" "$path: says who acts next"
    if [[ "$path" == retained ]]; then
        assert_grep '^merge-pr queue-release ' "$T/s/daemon.argv" "retained: calls the queue-release decision"
        assert_no_grep '^merge-pr merge-precondition ' "$T/s/daemon.argv" "retained: skips the native gate"
    fi
    assert_eq absent "$(label)" "$path: the release removed the hold"
    assert_eq alice "$(jq -r 'last.user.login' "$T/s/comments.json")" "$path: the forge recorded the operator as author"
    assert_eq User "$(jq -r 'last.user.type' "$T/s/comments.json")" "$path: the author is a human operator"
    assert_grep "champion:hold-released-by-operator head=$H base=main -->" "$T/s/comments.json" "$path: audit binds the released head and target branch"
    champion_pass

    queue_reset
    echo '{"total_count":1,"statuses":[{"context":"loom/merge-authorization","state":"success"}]}' >"$T/s/status.json"
    queue_run "$path"
    assert_eq 5 "$RC" "$path: the all-green queue release also exits 5"
    assert_eq "$RECORDED" "$WRITES" "$path: all green records only the release"
    assert_contains "$OUT" "Champion hands PR #7 to the merge queue" "$path: all green names the next actor"

    queue_reset
    jq '.[1].parameters.required_status_checks[1].integration_id = 88' "$T/s/rules.json" >"$T/s/r" && mv "$T/s/r" "$T/s/rules.json"
    echo '{"total_count":1,"statuses":[{"context":"loom/merge-authorization","state":"success","creator":{"id":88}}]}' >"$T/s/status.json"
    queue_run "$path"
    assert_eq 5 "$RC" "$path: a status alone cannot prove the authorization App"
    assert_eq "" "$WRITES" "$path: unverified publisher leaves the hold untouched"
    assert_contains "$OUT" 'publisher of the commit status for `loom/merge-authorization` could not be verified' "$path: explains the missing publisher proof"

    queue_reset; touch "$T/s/classic.denied"
    echo '{"protected":true,"protection":{"enabled":false,"required_status_checks":{"enforcement_level":"off","contexts":[],"checks":[]}}}' >"$T/s/branch.json"
    queue_run "$path"
    assert_eq 5 "$RC" "$path: denied GraphQL with readable REST branch summary -> exit 5"
    assert_eq "$RECORDED" "$WRITES" "$path: REST proves classic checks are off"

    queue_reset; queue_run "$path" --dry-run
    assert_eq 0 "$RC" "$path: --dry-run exits 0"
    assert_eq "" "$WRITES" "$path: --dry-run writes nothing"

    queue_reset; echo direct >"$T/s/mode"; queue_run "$path"
    assert_eq 5 "$RC" "$path: direct mode keeps the #14101 hold"
    assert_eq "" "$WRITES" "$path: direct mode writes nothing"
    assert_contains "$OUT" "was NOT released" "$path: direct mode says the hold stands"

    # A trusted acknowledgement ends an earlier park, even if Champion
    # reuses the same body record when it holds a newly approved head.
    for park in released newer forged; do
        queue_reset
        cat >"$T/s/body" <<'PARK'
<!-- loom:park Blocked by: (unstated) by=champion at=2026-12-02T00:00:00Z reason="champion critical-file hold" -->
<!-- loom:park Blocked by: (unstated) by=human at=2026-12-02T00:02:00Z reason="wait for release window" -->
PARK
        jq --arg park "$park" '
            .[0].id = 4 | .[1].id = 5 |
            .[0].created_at = "2026-12-02T00:04:00Z" |
            .[1].created_at = "2026-12-02T00:05:00Z" |
            [{id: 3, user: (if $park == "forged" then {login:"stranger",type:"User"} else .[0].user end),
              author_association: "NONE", created_at: "2026-12-02T00:03:00Z",
              body: "<!-- champion:critical-file-release-respected -->"}] + .' "$T/s/comments.json" >"$T/s/c"
        mv "$T/s/c" "$T/s/comments.json"
        if [[ "$park" == newer ]]; then
            echo '<!-- loom:park Blocked by: (unstated) by=human at=2026-12-02T00:06:00Z reason="wait again" -->' >>"$T/s/body"
        fi
        queue_run "$path"
        assert_eq 5 "$RC" "$path: $park park -> hold merge"
        if [[ "$park" == released ]]; then
            assert_eq "$RECORDED" "$WRITES" "$path: trusted release retires the old park"
        else
            assert_eq "" "$WRITES" "$path: $park park preserves the hold"
        fi
    done

    for case in "extra-pending" "extra-missing" "authz-pending" "authz-failure" "extra-red" "unreadable" "no-queue-rule" "head-moved" "retargeted" "frozen" "approval-withdrawn" "wrong-app" "missing-app" "status-only" "classic-app" "human-park" "dependency" "dependency-moved" "bad-rule" "missing-checks" "missing-context" "rest-wrong-app" "rest-unknown-app"; do
        queue_reset; want=5
        flags=()
        case "$case" in
            extra-pending) echo "{\"total_count\":1,\"check_runs\":[$(check_run ci "")]}" >"$T/s/checks.json" ;;
            extra-missing) echo '{"total_count":0,"check_runs":[]}' >"$T/s/checks.json" ;;
            authz-pending) echo '{"total_count":1,"statuses":[{"context":"loom/merge-authorization","state":"pending"}]}' >"$T/s/status.json" ;;
            authz-failure) want=1; echo '{"total_count":1,"statuses":[{"context":"loom/merge-authorization","state":"failure"}]}' >"$T/s/status.json" ;;
            extra-red) want=1; echo "{\"total_count\":1,\"check_runs\":[$(check_run ci failure)]}" >"$T/s/checks.json" ;;
            unreadable) want=1; touch "$T/s/checks_down" ;;
            no-queue-rule) jq 'map(select(.type != "merge_queue"))' "$T/s/rules.json" >"$T/s/r" && mv "$T/s/r" "$T/s/rules.json" ;;
            # The head moves after the script's first read, before the audit write.
            head-moved) echo 1 >"$T/s/head.reads"; echo "$MOVED" >"$T/s/head.after" ;;
            retargeted) touch "$T/s/retarget" ;;
            frozen) printf 'loom:pr\nloom:blocked\nloom:frozen\n' >"$T/s/labels.after" ;;
            approval-withdrawn) echo loom:blocked >"$T/s/labels.after" ;;
            wrong-app) jq '.check_runs[0].app.id = 99' "$T/s/checks.json" >"$T/s/r" && mv "$T/s/r" "$T/s/checks.json" ;;
            missing-app) jq 'del(.check_runs[0].app)' "$T/s/checks.json" >"$T/s/r" && mv "$T/s/r" "$T/s/checks.json" ;;
            status-only)
                echo '{"total_count":0,"check_runs":[]}' >"$T/s/checks.json"
                echo '{"total_count":1,"statuses":[{"context":"ci","state":"success","creator":{"id":42}}]}' >"$T/s/status.json" ;;
            classic-app)
                echo '{"data":{"repository":{"ref":{"branchProtectionRule":{"requiredStatusCheckContexts":["ci"],"requiredStatusChecks":[{"context":"ci","app":{"databaseId":99}}]}}}}}' >"$T/s/classic.json" ;;
            bad-rule|missing-checks|missing-context)
                # Even when the operator overrides the earlier freshness
                # guard the queue must independently prove every rule.
                flags=(--allow-stale-checks)
                case "$case" in
                    bad-rule) rule='{}' ;;
                    missing-checks) rule='{"parameters":{}}' ;;
                    missing-context) rule='{"parameters":{"required_status_checks":[{}]}}' ;;
                esac
                jq --argjson rule "$rule" '. + [({type:"required_status_checks", ruleset_id: 2} + $rule)]' "$T/s/rules.json" >"$T/s/r"
                mv "$T/s/r" "$T/s/rules.json" ;;
            human-park|dependency|dependency-moved)
                echo '<!-- loom:park Blocked by: (unstated) by=champion at=2026-12-02T00:00:00Z reason="champion critical-file hold" -->' >"$T/s/body"
                cp "$T/s/body" "$T/s/body.after"
                if [[ "$case" == human-park ]]; then
                    echo '<!-- loom:park Blocked by: (unstated) by=human at=2026-12-02T00:02:00Z reason="wait for release window" -->' >>"$T/s/body.after"
                else
                    echo '<!-- loom:park Blocked by: #9 by=guide -->' >>"$T/s/body.after"
                    if [[ "$case" == dependency-moved ]]; then touch "$T/s/move_on_lookup"; fi
                fi ;;
            rest-wrong-app|rest-unknown-app)
                touch "$T/s/classic.denied"
                echo '{"protected":true,"protection":{"enabled":true,"required_status_checks":{"enforcement_level":"non_admins","contexts":["ci"],"checks":[{"context":"ci","app_id":99}]}}}' >"$T/s/branch.json"
                if [[ "$case" == rest-unknown-app ]]; then
                    jq 'del(.protection.required_status_checks.checks[0].app_id)' "$T/s/branch.json" >"$T/s/r" && mv "$T/s/r" "$T/s/branch.json"
                fi ;;
        esac
        queue_run "$path" ${flags[@]+"${flags[@]}"}
        assert_eq "$want" "$RC" "$path: $case -> exit $want"
        assert_eq "" "$WRITES" "$path: $case -> no audit comment, hold label untouched"
        assert_eq present "$(label)" "$path: $case -> loom:blocked stays"
        case "$case" in
            dependency-moved) assert_contains "$OUT" "during park checks" "$path: rechecks the PR after dependency lookup" ;;
            human-park|dependency) assert_contains "$OUT" "independent park" "$path: $case names the remaining park" ;;
            rest-wrong-app) assert_contains "$OUT" "GitHub App 99" "$path: REST binding requires the right App" ;;
            rest-unknown-app) assert_contains "$OUT" "unreadable App binding" "$path: missing REST binding is explicit" ;;
        esac
    done

    queue_reset; touch "$T/s/comment_fails"; queue_run "$path"
    assert_eq 1 "$RC" "$path: a failed audit write is an error"
    assert_eq present "$(label)" "$path: a failed audit write leaves the hold"
    assert_contains "$OUT" "loom:blocked was NOT removed" "$path: and says so"

    queue_reset; touch "$T/s/label_fails"; queue_run "$path"
    assert_eq 1 "$RC" "$path: a failed label removal is an error"
    assert_contains "$OUT" "could not remove loom:blocked" "$path: reported as incomplete"
    assert_not_contains "$OUT" "Champion hands PR #7" "$path: no handoff is promised"
done

for path in native retained; do
    # The authorization rule, then a further requirement, on the second page.
    for later in authorization unmet; do
        queue_reset
        page2="$(jq -c '[.[1]]' "$T/s/rules.json")"
        if [[ "$later" == unmet ]]; then
            page2="$(jq -c '.[0].parameters.required_status_checks = [{context: "late-check"}]' <<<"$page2")"
            jq -c '[.[0], .[1]] + [range(98) | {type: "deletion"}]' "$T/s/rules.json" >"$T/s/r"
        else
            jq -c '[.[0]] + [range(99) | {type: "deletion"}]' "$T/s/rules.json" >"$T/s/r"
        fi
        mv "$T/s/r" "$T/s/rules.json"; echo "$page2" >"$T/s/rules.page2.json"
        queue_run "$path"
        assert_eq 5 "$RC" "$path: second-page $later -> exit 5"
        if [[ "$later" == authorization ]]; then
            assert_eq "$RECORDED" "$WRITES" "$path: a second-page authorization rule still releases"
            champion_pass
        else
            assert_eq "" "$WRITES" "$path: a second-page requirement keeps the hold"
            assert_contains "$OUT" "late-check" "$path: names the second-page requirement"
        fi
    done

    # The queue is on the PR's target; the default branch has none.
    queue_reset; echo stable >"$T/s/base"; queue_run "$path"
    assert_eq "$RECORDED" "$WRITES" "$path: releases against a non-default target"
    assert_grep "champion:hold-released-by-operator head=$H base=stable -->" "$T/s/comments.json" "$path: audit names stable"
    champion_pass
    assert_grep "rules/branches/stable" "$T/s/gh.argv" "$path: handoff read the target's rules"
    assert_no_grep "rules/branches/main" "$T/s/gh.argv" "$path: never read the default branch's rules"

    # A park lands during the audit POST, in queue and direct mode.
    for mode in queue direct; do
        queue_reset; echo "$mode" >"$T/s/mode"
        echo '{"total_count":1,"statuses":[{"context":"loom/merge-authorization","state":"success"}]}' >"$T/s/status.json"
        echo 'Closes #1' >"$T/s/body"
        printf '%s\n' 'Closes #1' '<!-- loom:park Blocked by: (unstated) by=human at=2026-12-02T00:02:00Z reason="wait" -->' >"$T/s/body.on_post"
        queue_run "$path"
        assert_eq 5 "$RC" "$path: $mode park during the POST -> exit 5"
        assert_eq "COMMENT champion:hold-released-by-operator head=$H" "$WRITES" "$path: $mode only the audit; no label change or merge"
        assert_eq present "$(label)" "$path: $mode keeps loom:blocked"
        assert_contains "$OUT" "posted ONLY the audit comment" "$path: $mode says what was written"
    done
done

# The retained path really was the retained path.
assert_contains "$(cat "$T/s/gh.argv")" "issues/7/comments" "the fake forge was the one asked"

# Present but truncated is distinct from absent. A legacy daemon actually
# returns success and source=default here, even with green authorization.
mkdir -p "$T/repo/.loom-project"
echo '{"champion":{"mergeMode":"queue"' >"$T/repo/.loom-project/project.json"
for path in native retained legacy-native legacy-retained; do
    queue_reset
    : >"$T/s/mode"
    echo '{"total_count":1,"statuses":[{"context":"loom/merge-authorization","state":"success"}]}' >"$T/s/status.json"
    queue_run "$path"
    assert_eq 5 "$RC" "$path: malformed config holds with green checks"
    assert_eq "" "$WRITES" "$path: malformed config prevents release and merge"
    assert_eq present "$(label)" "$path: malformed config keeps loom:blocked"
done
mv "$T/repo/.loom-project/project.json" "$T/truncated"

# A daemon without queue-release must stop before the old gate can write,
# even when authorization has already reported success.
for path in legacy-native legacy-retained; do
    for mode in queue unreadable; do
        queue_reset
        echo '{"total_count":1,"statuses":[{"context":"loom/merge-authorization","state":"success"}]}' >"$T/s/status.json"
        if [[ "$mode" == unreadable ]]; then touch "$T/s/mode_fails"; fi
        queue_run "$path"
        assert_eq 5 "$RC" "$path: $mode mode holds even with all checks green"
        assert_eq "" "$WRITES" "$path: $mode mode leaves the audit and hold untouched"
        assert_eq present "$(label)" "$path: $mode mode keeps loom:blocked"
        assert_grep '^forge merge-queue mode$' "$T/s/daemon.argv" "$path: asks the daemon for the effective mode"
        assert_no_grep '^merge-pr (merge-precondition|queue-release) ' "$T/s/daemon.argv" "$path: stops before the legacy merge gate"
    done
done

# --- direct mode still releases and merges when the gates pass ---------------------
for path in native retained legacy-native legacy-retained; do
    queue_reset; echo direct >"$T/s/mode"
    # Current binaries can distinguish a genuinely absent setting from
    # a broken tier. Legacy binaries need an explicit override.
    if [[ "$path" == native || "$path" == retained ]]; then : >"$T/s/mode"; fi
    echo '{"total_count":1,"statuses":[{"context":"loom/merge-authorization","state":"success"}]}' >"$T/s/status.json"
    queue_run "$path"
    assert_contains "$WRITES" "$RECORDED" "$path: direct mode, gates green -> released"
    assert_contains "$WRITES" "MERGE " "$path: direct mode, gates green -> the attended merge is attempted"
done

echo ""
echo "Results: $TESTS_PASSED/$TESTS_RUN passed, $TESTS_FAILED failed"
[[ $TESTS_FAILED -eq 0 ]]
