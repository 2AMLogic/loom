#!/usr/bin/env bash
# Capture every command the guard test suites hand the guard, by pointing the
# harness's LOOM_GUARD_OVERRIDE at a recorder that logs the command and allows.
# Suites report failures (every deny assertion now "allows"); that is expected.
# usage: harvest.sh <loom-checkout> <out.jsonl>     (then: build.py)
set -uo pipefail
root="$1"
out="$2"
here="$(cd "$(dirname "$0")" && pwd)"
recorder="$here/recorder.sh"
: > "$out"
for t in "$root"/tests/hooks/test-guard-destructive-*.sh "$root"/tests/hooks/test-guard-worktree-edit-bash-parity.sh; do
    GUARD_RECORD_FILE="$out" LOOM_GUARD_OVERRIDE="$recorder" timeout 300 bash "$t" >/dev/null 2>&1 </dev/null
    echo "$(basename "$t") rc=$?"
done
