#!/usr/bin/env bash
# test-merge-pr-release-hold.sh - `merge-pr.sh <N> --release-hold` (#13517)
# and its stale-check guard (#16144).
#
# The eligibility decision is `loom-daemon merge-pr release-hold` (Rust,
# loom-daemon/src/merge_pr/hold_release.rs); this suite drives the REAL verb
# through its --from-stdin fixture seam (trusted comments + the guard's rows in
# one JSON document) and checks the merge-pr.sh wiring. Trusted-author
# filtering of the comments is merge-pr.sh's `_trusted_pr_comments`: an
# untrusted marker reaches the verb as ABSENT, which the "no marker" case
# below covers. The live forge reads are covered by the Rust unit tests.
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

echo ""
echo "Results: $TESTS_PASSED/$TESTS_RUN passed, $TESTS_FAILED failed"
[[ $TESTS_FAILED -eq 0 ]]
