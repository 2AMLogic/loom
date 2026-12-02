#!/usr/bin/env bash
# Exercise the shipped post-merge filing block against an isolated forge stub.
# Only a finding prepared for this PR can reach intake (#11761, #16570).
set -uo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS_DIR="$(cd "$TEST_DIR/.." && pwd)"
if [[ -d "$SCRIPTS_DIR/../../.claude/commands/loom" ]]; then
    PROMPT_DIR="$SCRIPTS_DIR/../../.claude/commands/loom"
else
    PROMPT_DIR="$SCRIPTS_DIR/../.claude/commands/loom"
fi
source "$TEST_DIR/lib/assert.sh"

workspace=$(mktemp -d) || exit 1
trap 'rm -rf "$workspace"' EXIT
mkdir -p "$workspace/.loom/scripts"
awk '/^### Step 5\.5:/ { step=1; next } step && /^```bash$/ { block=1; next }
     block && /^```$/ { exit } block { print }' \
    "$PROMPT_DIR/champion-pr-merge.md" > "$workspace/file.sh"
[[ -s "$workspace/file.sh" ]] || { echo "Missing Step 5.5 filing block"; exit 1; }

cat > "$workspace/.loom/scripts/create-issue.sh" <<'SH'
#!/usr/bin/env bash
printf '%s\n' "$@" > created
[ "${FAIL_CREATE:-0}" = 0 ] || exit 1
echo https://forge.example/loom/issues/83
SH
cat > "$workspace/.loom/scripts/post-comment.sh" <<'SH'
#!/usr/bin/env bash
printf '%s\n' "$@" > linked
SH
chmod +x "$workspace/.loom/scripts/"*.sh
cd "$workspace" || exit 1
export PR_NUMBER=71
unset FOLLOWON_TITLE FOLLOWON_BODY_FILE FAIL_CREATE
export PR_BODY=$'## Deferred\nMaybe later.\n## Phase 2\nCompleted in this PR.\n## Out of Scope\nPort to another runtime.'
export PR_DIFF='+const fixture = "FIXME: example"'
export REVIEW_NOTES='Would be nice to add a dashboard.'
bash file.sh || fail "unverified signals are an ordinary no-op"
[[ ! -e created && ! -e linked ]] && pass "raw PR, diff and review text create nothing" || fail "filed from raw signals"

export FOLLOWON_TITLE='Fix the reproduced regression'
export FOLLOWON_BODY_FILE="$workspace/evidence"
: > "$FOLLOWON_BODY_FILE"
bash file.sh || fail "empty evidence is a no-op"
[[ ! -e created ]] && pass "empty evidence creates nothing" || fail "filed from empty evidence"

printf '%s\n' 'Follow-on from PR #70' > "$FOLLOWON_BODY_FILE"
if bash file.sh || [[ -e created ]]; then fail "used another PR’s evidence"; else pass "rejects another PR’s evidence"; fi

printf '%s\n' 'Reproduces on the merged revision with the linked fixture.' 'Follow-on from PR #71' > "$FOLLOWON_BODY_FILE"
bash file.sh || fail "filing a verified finding failed"
assert_eq "$(printf '%s\n' --title "$FOLLOWON_TITLE" --body-file "$FOLLOWON_BODY_FILE" --label loom:triage)" "$(cat created)" "verified evidence enters triage"
assert_contains "$(cat linked)" 'https://forge.example/loom/issues/83' "success links the issue"
rm -f linked
if FAIL_CREATE=1 bash file.sh || [[ -e linked ]]; then fail "reported a failed filing as successful"; else pass "refused filing does not post a link"; fi

echo "Results: $TESTS_PASSED/$TESTS_RUN passed, $TESTS_FAILED failed"
[[ "$TESTS_FAILED" -eq 0 ]]
