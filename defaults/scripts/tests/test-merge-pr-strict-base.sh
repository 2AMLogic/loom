#!/usr/bin/env bash
# test-merge-pr-strict-base.sh - the strict-base recovery of merge-pr.sh's
# merge-retry ladder (#17231).
#
# Root cause: a base branch whose rules require branches to be up to date
# (strict required status checks) refuses a BEHIND pull request head with the
# SAME wording as a pending check -- "4 of 4 required status checks are
# expected." -- even when every required check is green on that head. That
# wording matched merge-pr.sh's required-check hold (exit 5), so Champion
# re-queued, the next pass was refused the same way, and no role ever updated
# the branch: every BEHIND PR on the 56 strict 2AMLogic chip repos stalled on
# 2026-11-15 until an operator rolled strict back (2AMLogic/2am#7309,
# 2AMLogic/sky130-gcedram#341).
#
# This suite exercises three layers, the same "extract from source" strategy
# test-merge-pr-head-mismatch.sh uses, so it stays in lockstep with the script:
#
#   1. forge_update_branch (lib/forge-helpers.sh): the optional 3rd
#      EXPECTED_HEAD_SHA argument reaches GitHub's update-branch call as
#      `expected_head_sha`, is omitted when not supplied, and never reaches
#      Gitea's endpoint (which takes no such field).
#   2. The classifier and the recovery verb, through the REAL loom-daemon:
#      the captured strict refusal is `other` to `classify-response` alone
#      (text cannot route it), and `merge-pr strict-base` updates the branch
#      once, pinned to the gated head, only when the PR's live merge state
#      says `behind` -- a non-strict base's identical refusal is declined.
#   3. The shell seam `_strict_base_recovery`, extracted and driven under the
#      production `set -euo pipefail`: exit 5 after an update, the plain hold
#      when not strict, a loud exit 1 when the forge refuses the update, and
#      the plain hold again on a daemon without the verb.
#
# Usage:
#   ./.loom/scripts/tests/test-merge-pr-strict-base.sh

# SC2034: FORGE_TYPE (read by the sourced forge_update_branch) is only
# consumed by code shellcheck cannot see is a reader -- it looks "unused" to
# the linter.
# shellcheck disable=SC2034

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
HELPERS_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
MERGE_PR_SRC="$HELPERS_DIR/merge-pr.sh"
FORGE_HELPERS_SRC="$HELPERS_DIR/lib/forge-helpers.sh"

# shellcheck source=lib/assert.sh
source "$SCRIPT_DIR/lib/assert.sh"

# Pin the REAL binary built from this checkout: layers 2 and 3 drive the
# shipped classifier and recovery through merge-pr.sh's own seam. Fatal rather
# than a skip, per lib/require-daemon-bin.sh's rationale.
# shellcheck source=lib/require-daemon-bin.sh
source "$SCRIPT_DIR/lib/require-daemon-bin.sh"
loom_test_require_daemon_bin "$HELPERS_DIR" "merge-pr"

# The strict-base refusal as the 2AMLogic fleet incident recorded it
# (sky130-gcedram#341, 2026-11-16): `gh api`'s status line, then the body's
# message. The same fixture as loom-daemon/src/merge_pr/response/tests.rs.
STRICT_REFUSAL=$'405 Repository rule violations found\n\n4 of 4 required status checks are expected.'
PENDING_REFUSAL='Required status check "ci/unit" is expected.'
GATED_SHA="aaaa1111bbbb2222cccc3333dddd4444eeee5555"
NEW_SHA="ffff9999eeee8888dddd7777cccc6666bbbb5555"

STUB_DIR="$(mktemp -d)"
GH_ARGS_FILE="$(mktemp)"
trap 'rm -rf "$STUB_DIR"; rm -f "$GH_ARGS_FILE"' EXIT

# ============================================================================
# Part 1: forge_update_branch threads the expected head SHA
# ============================================================================
echo "Testing forge_update_branch head-SHA threading..."

# shellcheck source=../lib/forge-helpers.sh
source "$FORGE_HELPERS_SRC"

# #9548: forge_update_branch vets its repo through the write scope first. The
# suite runs from a checkout registered as owner/repo, so the real decision
# admits it.
# shellcheck source=lib/write-scope-fixture.sh
source "$SCRIPT_DIR/lib/write-scope-fixture.sh"
write_scope_register "$STUB_DIR/checkout" owner/repo
cd "$STUB_DIR/checkout"

cat > "$STUB_DIR/gh" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$GH_ARGS_FILE"
echo '{"message":"Merging base branch into pull request branch"}'
exit 0
STUB
chmod +x "$STUB_DIR/gh"

FORGE_TYPE="github"

: > "$GH_ARGS_FILE"
GH_ARGS_FILE="$GH_ARGS_FILE" PATH="$STUB_DIR:$PATH" \
  forge_update_branch "owner/repo" "42" "$GATED_SHA" >/dev/null
assert_contains "$(cat "$GH_ARGS_FILE")" "repos/owner/repo/pulls/42/update-branch -X PUT -f expected_head_sha=$GATED_SHA" \
  "forge_update_branch (GitHub) pins the update to expected_head_sha=<EXPECTED_HEAD_SHA> when supplied"

: > "$GH_ARGS_FILE"
GH_ARGS_FILE="$GH_ARGS_FILE" PATH="$STUB_DIR:$PATH" \
  forge_update_branch "owner/repo" "42" >/dev/null
assert_contains "$(cat "$GH_ARGS_FILE")" "repos/owner/repo/pulls/42/update-branch -X PUT" \
  "forge_update_branch (GitHub) still calls update-branch without EXPECTED_HEAD_SHA (backward compatible)"
if grep -q "expected_head_sha" "$GH_ARGS_FILE"; then
    TESTS_RUN=$((TESTS_RUN + 1)); TESTS_FAILED=$((TESTS_FAILED + 1))
    echo -e "  ${RED}FAIL${NC}: forge_update_branch (GitHub) passed expected_head_sha even though no EXPECTED_HEAD_SHA was given"
else
    TESTS_RUN=$((TESTS_RUN + 1)); TESTS_PASSED=$((TESTS_PASSED + 1))
    echo -e "  ${GREEN}PASS${NC}: forge_update_branch (GitHub) omits expected_head_sha when EXPECTED_HEAD_SHA is not supplied"
fi

# --- Gitea: no such field on its endpoint, and it must not invent one ---
CURL_ARGS_FILE="$(mktemp)"
cat > "$STUB_DIR/curl" <<'SHIM'
#!/usr/bin/env bash
: > "$CURL_ARGS_FILE"
for a in "$@"; do
  printf '%s\n' "$a" >> "$CURL_ARGS_FILE"
done
printf '{"ok":true}\n200\n'
SHIM
chmod +x "$STUB_DIR/curl"

FORGE_TYPE="gitea"
_GITEA_BASE_URL="https://gitea.example.com"
_GITEA_TOKEN="tok-abc"
_GITEA_USERNAME=""

CURL_ARGS_FILE="$CURL_ARGS_FILE" PATH="$STUB_DIR:$PATH" \
  forge_update_branch "owner/repo" "42" "$GATED_SHA" >/dev/null
assert_contains "$(tr '\n' ' ' < "$CURL_ARGS_FILE")" "repos/owner/repo/pulls/42/update" \
  "forge_update_branch (Gitea) posts to the update endpoint"
if grep -q -- "$GATED_SHA" "$CURL_ARGS_FILE"; then
    TESTS_RUN=$((TESTS_RUN + 1)); TESTS_FAILED=$((TESTS_FAILED + 1))
    echo -e "  ${RED}FAIL${NC}: forge_update_branch (Gitea) sent the head SHA its endpoint has no field for"
else
    TESTS_RUN=$((TESTS_RUN + 1)); TESTS_PASSED=$((TESTS_PASSED + 1))
    echo -e "  ${GREEN}PASS${NC}: forge_update_branch (Gitea) sends no head SHA (its endpoint takes none)"
fi
rm -f "$CURL_ARGS_FILE"

# ============================================================================
# Part 2: the classifier and the recovery verb, through the real binary
# ============================================================================
echo ""
echo "Testing the strict-base kind and merge-pr strict-base (real binary)..."

SEAM_FILE="$STUB_DIR/seam.sh"
# `_classify_merge_response` is a single dense line (`print; next`);
# `_strict_base_recovery` is multi-line (brace matching).
awk '
  /^_classify_merge_response\(\) \{/ { print; next }
  /^_strict_base_recovery\(\) \{/   { capture = 1 }
  capture                           { print }
  capture && /^\}$/                 { capture = 0 }
' "$MERGE_PR_SRC" > "$SEAM_FILE"
for _fn in _classify_merge_response _strict_base_recovery; do
    if ! grep -q "^${_fn}() {" "$SEAM_FILE"; then
        echo -e "${RED}FATAL${NC}: could not extract $_fn from $MERGE_PR_SRC" >&2
        exit 2
    fi
done

# shellcheck source=/dev/null
source "$SEAM_FILE"

# The text half on its own cannot route: the captured strict refusal is `other`
# to the three-`grep` ladder, exactly as it was before #17231. (The loop's
# fourth matcher, `[Rr]equired status check`, is what hands it to the recovery,
# which then reads the PR's live merge state.)
assert_eq "other" "$(_classify_merge_response "$STRICT_REFUSAL")" \
  "_classify_merge_response leaves the strict refusal to the loop's fourth matcher (other, not a text route)"
assert_eq "other" "$(_classify_merge_response "$PENDING_REFUSAL")" \
  "...and an ordinary pending-check refusal reads exactly the same: the text cannot tell them apart"

# A stub forge-helpers.sh for the verb's forge I/O: the PR's live merge state
# and a recording forge_update_branch. The first read after the refusal reports
# `behind`; once the update was accepted later reads report the new head.
STUB_HELPERS="$STUB_DIR/lib/forge-helpers.sh"
mkdir -p "$STUB_DIR/lib"
cat > "$STUB_HELPERS" <<'STUB'
forge_detect() { FORGE_TYPE="${LOOM_FORGE_TYPE:-github}"; }
forge_get_pr_nocache() {
  local n
  n=$(( $(cat "$STRICT_TEST_READS" 2>/dev/null || echo 0) + 1 )); echo "$n" > "$STRICT_TEST_READS"
  if [[ "$n" == "1" ]]; then
    echo "{\"merged\":false,\"mergeable_state\":\"${STRICT_TEST_STATE:-clean}\",\"head\":{\"sha\":\"${STRICT_TEST_GATED}\"}}"
  else
    echo "{\"merged\":false,\"mergeable_state\":\"blocked\",\"head\":{\"sha\":\"${STRICT_TEST_NEW}\"}}"
  fi
}
forge_update_branch() {
  printf 'update %s %s %s\n' "$1" "$2" "${3:-}" >> "$STRICT_TEST_WRITES"
  case "${STRICT_TEST_UPDATE:-ok}" in
    ok) echo '{"message":"Merging base branch into pull request branch"}' ;;
    *)  echo "HTTP 422: $STRICT_TEST_UPDATE" >&2; return 1 ;;
  esac
}
STUB

WRITES="$STUB_DIR/writes"; READS="$STUB_DIR/reads"
export STRICT_TEST_WRITES="$WRITES" STRICT_TEST_READS="$READS"
export STRICT_TEST_GATED="$GATED_SHA" STRICT_TEST_NEW="$NEW_SHA"
# An env prefix would reach only `printf`, the first element of the pipeline,
# so the knobs are exported inside this subshell instead.
strict_base_verb() { # <state> [update] -> the verb's stdout; exit status in $?
    : > "$WRITES"; rm -f "$READS"
    export STRICT_TEST_STATE="$1" STRICT_TEST_UPDATE="${2:-ok}"
    printf '%s' "$STRICT_REFUSAL" | "$LOOM_DAEMON_BIN" merge-pr strict-base \
      --repo owner/repo --pr 42 --precondition-sha "$GATED_SHA" \
      --forge-helpers "$STUB_HELPERS" --forge-type github --gh-cmd gh \
      --repo-root "$STUB_DIR" 2>/dev/null
}

# Strict base (behind) + the strict refusal: one update, pinned to the gated head.
rc=0; out="$(strict_base_verb behind)" || rc=$?
assert_eq "0" "$rc" "merge-pr strict-base answers exit 0 on a strict refusal it recovered (the caller owns the hold)"
assert_contains "$out" "LOOM-STRICT-BASE UPDATED" "merge-pr strict-base reports UPDATED on a strict refusal"
assert_contains "$out" "Merge held: PR #42 is behind its base branch, which requires branches to be up to date" \
  "the hold warning names the strict base"
assert_contains "$out" "Branch updated from base once: head $GATED_SHA -> $NEW_SHA." \
  "the hold warning names the gated head and the re-read new head"
assert_eq "update owner/repo 42 $GATED_SHA" "$(cat "$WRITES")" \
  "exactly one forge_update_branch, pinned to the gated head"
assert_eq "2" "$(cat "$READS")" "one read for the state, one re-read that saw the new head, then stop"

# The SAME refusal on a non-strict base: declined, nothing written.
for state in clean blocked unstable; do
    rc=0; out="$(strict_base_verb "$state")" || rc=$?
    assert_eq "0" "$rc" "merge-pr strict-base answers exit 0 on a non-strict refusal (state=$state)"
    assert_eq "LOOM-STRICT-BASE NOT-STRICT state=$state" "$out" \
      "a $state head is NOT-STRICT even though the refusal text is the strict one (#12063: no update)"
    assert_eq "" "$(cat "$WRITES")" "no forge_update_branch on a $state head"
done

# Behind, but refused for another reason: the text must be a required-check refusal too.
: > "$WRITES"; rm -f "$READS"
rc=0; out="$(export STRICT_TEST_STATE=behind STRICT_TEST_UPDATE=ok; printf '%s' 'gh: Pull Request is not mergeable' | "$LOOM_DAEMON_BIN" merge-pr strict-base \
    --repo owner/repo --pr 42 --precondition-sha "$GATED_SHA" --forge-helpers "$STUB_HELPERS" \
    --forge-type github --gh-cmd gh --repo-root "$STUB_DIR" 2>/dev/null)" || rc=$?
assert_eq "0" "$rc" "merge-pr strict-base answers exit 0 when the text is not a required-check refusal"
assert_eq "LOOM-STRICT-BASE NOT-STRICT state=behind" "$out" \
  "a BEHIND head refused for another reason is NOT-STRICT: the state alone never updates"
assert_eq "" "$(cat "$WRITES")" "no forge_update_branch when only the state says behind"

# The forge refuses the update: FAILED, exit 1, the remedy in the message.
rc=0; out="$(strict_base_verb behind refused-by-forge)" || rc=$?
assert_eq "1" "$rc" "merge-pr strict-base exits 1 when the forge refused the update"
assert_contains "$out" "LOOM-STRICT-BASE FAILED" "a refused update is reported as FAILED"
assert_contains "$out" "the branch update was refused: HTTP 422: refused-by-forge" \
  "the refusal quotes the forge's own diagnostic"
assert_contains "$out" "gh pr update-branch 42" "the refusal names the manual remedy"
assert_eq "update owner/repo 42 $GATED_SHA" "$(cat "$WRITES")" "the refused update was attempted once, not retried"
assert_eq "1" "$(cat "$READS")" "nothing is re-read after a refused update: the head did not move"

# ============================================================================
# Part 3: the shell seam `_strict_base_recovery`, under set -euo pipefail
# ============================================================================
echo ""
echo "Testing _strict_base_recovery (extracted)..."

# The two production exit-5 lines the seam emits go through merge-pr.sh's own
# `warning`; `error` prints and exits 1. Both captured on stdout for assertions.
SEAM_DRIVER="$STUB_DIR/seam-driver.sh"
cat > "$SEAM_DRIVER" <<'DRIVER'
set -euo pipefail
source "$SEAM_FILE"
warning() { echo "WARNING: $*"; }
error() { echo "ERROR: $*" >&2; exit 1; }
REPO_NWO=owner/repo
PR_NUMBER=42
MERGE_PRECONDITION_SHA="$STRICT_TEST_GATED"
MERGE_RESPONSE="$STRICT_TEST_RESPONSE"
_LOOM_FORGE_HELPERS_LIB_DIR="$SEAM_LIB_DIR"
FORGE_TYPE=github
GH=gh
REPO_ROOT="$SEAM_REPO_ROOT"
SCRIPT_DIR="$SEAM_SCRIPT_DIR"
_strict_base_recovery
echo "RETURNED"
DRIVER

run_seam() { # <state> [update] [daemon-bin] -> stdout; exit status in $?
    : > "$WRITES"; rm -f "$READS"
    STRICT_TEST_STATE="$1" STRICT_TEST_UPDATE="${2:-ok}" STRICT_TEST_RESPONSE="$STRICT_REFUSAL" \
      SEAM_FILE="$SEAM_FILE" SEAM_LIB_DIR="$STUB_DIR/lib" SEAM_REPO_ROOT="$STUB_DIR" SEAM_SCRIPT_DIR="$HELPERS_DIR" \
      LOOM_DAEMON_BIN="${3:-$LOOM_DAEMON_BIN}" \
      bash "$SEAM_DRIVER" 2>"$STUB_DIR/seam.err"
}

# Strict base: the seam prints the verb's hold warning and exits 5 -- the
# caller's silent re-queue, now with the branch updated for the new head's CI.
rc=0; out="$(run_seam behind)" || rc=$?
assert_eq "5" "$rc" "the seam exits 5 after an accepted update (nothing merged, re-queue)"
assert_contains "$out" "WARNING: Merge held: PR #42 is behind its base branch" "the seam relays the hold warning"
assert_contains "$(cat "$STUB_DIR/seam.err")" "Exiting 5: not merged this pass. Re-attempt on a later pass." \
  "the seam's exit-5 line (on stderr, like every other hold) is unchanged"
assert_not_contains "$out" "RETURNED" "the seam does not fall through to the plain hold after an update"
assert_eq "update owner/repo 42 $GATED_SHA" "$(cat "$WRITES")" "the seam updated the branch exactly once"

# Non-strict base: the seam returns, so the loop's plain required-check hold follows.
for state in clean blocked; do
    rc=0; out="$(run_seam "$state")" || rc=$?
    assert_eq "0" "$rc" "the seam returns 0 on a $state head (the plain hold follows)"
    assert_eq "RETURNED" "$out" "the seam is silent on a $state head: the plain hold does the talking"
    assert_eq "" "$(cat "$WRITES")" "no forge_update_branch on a $state head"
done

# The forge refuses the update: exit 1, loudly. A strict stall must not turn
# back into a silent re-queue.
rc=0; out="$(run_seam behind refused-by-forge)" || rc=$?
err="$(cat "$STUB_DIR/seam.err")"
assert_eq "1" "$rc" "the seam exits 1 when the forge refused the update"
assert_contains "$err" "ERROR: Merge blocked: PR #42 is behind its base branch" "the refusal reaches the caller as a block"
assert_contains "$err" "gh pr update-branch 42" "the refusal names the manual remedy"
assert_not_contains "$out" "RETURNED" "a refused update never reaches the plain hold"

# A daemon without the verb (one predating #17231): no verdict, no update, and
# the plain hold stands -- with a warning naming the roll, never silence.
printf '%s\n' '#!/usr/bin/env bash' \
    '[[ "${1:-}" == "--version" ]] && { echo "loom-daemon 0.20.105"; exit 0; }' \
    'echo "error: unrecognized subcommand" >&2; exit 2' > "$STUB_DIR/old-daemon"
chmod +x "$STUB_DIR/old-daemon"
rc=0; out="$(run_seam behind ok "$STUB_DIR/old-daemon")" || rc=$?
assert_eq "0" "$rc" "the seam returns 0 on a daemon without the verb (the plain hold follows)"
assert_contains "$out" "the strict-base recovery (#17231) did not run" "the missing verb is said, not hidden"
assert_contains "$out" "loom-daemon-update.sh --fetch" "the warning names the roll"
assert_contains "$out" "RETURNED" "the plain hold follows on a daemon without the verb"
assert_eq "" "$(cat "$WRITES")" "a daemon without the verb updates nothing"

# ============================================================================
# Part 4: source-wiring -- the fallback loop reaches the recovery before the
# plain hold, and the recovery is the only caller of forge_update_branch.
# ============================================================================
echo ""
echo "Testing the fallback loop reaches the recovery..."

ARM_LINE="$(grep -n 'if \[\[ "\$MERGE_RESPONSE" =~ \[Rr\]equired\\ status\\ check \]\]; then' "$MERGE_PR_SRC" | cut -d: -f1)"
if [[ -n "$ARM_LINE" ]] && sed -n "$((ARM_LINE + 1))p" "$MERGE_PR_SRC" | grep -q '^ *_strict_base_recovery$'; then
    TESTS_RUN=$((TESTS_RUN + 1)); TESTS_PASSED=$((TESTS_PASSED + 1))
    echo -e "  ${GREEN}PASS${NC}: the required-check arm calls _strict_base_recovery before its plain hold"
else
    TESTS_RUN=$((TESTS_RUN + 1)); TESTS_FAILED=$((TESTS_FAILED + 1))
    echo -e "  ${RED}FAIL${NC}: the required-check arm does not reach _strict_base_recovery before its plain hold"
fi
assert_eq "1" "$(grep -c '^ *_strict_base_recovery$' "$MERGE_PR_SRC")" \
  "exactly one call site: the recovery never loops inside one run"

# --- Summary ---
echo ""
echo "────────────────────────────────"
echo "Results: $TESTS_PASSED/$TESTS_RUN passed, $TESTS_FAILED failed"

if [[ $TESTS_FAILED -gt 0 ]]; then
    exit 1
fi
exit 0
