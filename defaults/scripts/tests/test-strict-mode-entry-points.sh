#!/usr/bin/env bash
# test-strict-mode-entry-points.sh — pins the shell options of the nine
# entry points moved to `set -euo pipefail` in #17626, and the two shapes that
# change made unsafe to reintroduce.
#
# Before #17626 these nine ran under `set -e` alone. The scan that motivated
# the change (ShellCheck 0.12.0, SC2337) reported 11 further findings once
# pipefail was switched on in them: an early-exiting `grep -q` closing the
# pipe on a producer that still has data to write makes the pipeline report
# the producer's SIGPIPE (141) instead of grep's answer. CI's ShellCheck pin
# predates SC2337, so this suite is the guard that keeps those pipelines out.
#
# Three of the nine use `#!/bin/bash`, which selects stock bash 3.2 on macOS,
# where `"${arr[@]}"` on an EMPTY array is an unbound-variable error under
# `set -u`. worktree.sh passes two optional-flag arrays that are empty without
# `--json`, so those expansions are pinned to the `${a[@]+"${a[@]}"}` form.
#
# Coverage:
#   1. Each of the nine entry points enables errexit, nounset and pipefail.
#   2. None of them pipes a producer into an early-exiting grep
#      (-q, -m or -L): the SC2337 shape.
#   3. worktree.sh's optional-flag arrays keep the bash 3.2 safe expansion.
#   4. worktree.sh and cleanup-branches.sh with no arguments, through their
#      actual shebangs (check-shutdown.sh has its own no-argument suite).
#   5. A failure while reading a log line reaches dev-daemon.sh's caller.
#
# Usage:
#   ./.loom/scripts/tests/test-strict-mode-entry-points.sh

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
REPO_ROOT="$(cd "$SCRIPTS_DIR/../.." && pwd)"

source "$SCRIPT_DIR/lib/assert.sh"

ENTRY_POINTS=(
    "$SCRIPTS_DIR/worktree.sh"
    "$SCRIPTS_DIR/pr-worktree.sh"
    "$SCRIPTS_DIR/docs-worktree.sh"
    "$SCRIPTS_DIR/cleanup-branches.sh"
    "$SCRIPTS_DIR/check-shutdown.sh"
    "$REPO_ROOT/scripts/dev-daemon.sh"
    "$REPO_ROOT/scripts/daemon-headless.sh"
    "$REPO_ROOT/scripts/start-daemon.sh"
    "$REPO_ROOT/scripts/stop-daemon.sh"
)

# Optional-flag arrays in worktree.sh that are EMPTY without --json, and the
# call sites that expand them.
OPTIONAL_FLAG_ARRAYS='flags|WT_QUIET_FLAGS'

for script in "${ENTRY_POINTS[@]}"; do
    name="$(basename "$script")"
    [[ -r "$script" ]] || { echo "FATAL: $script not readable" >&2; exit 2; }
    assert_grep '^set -euo pipefail' "$script" "$name enables errexit, nounset and pipefail"
    # Whole-line comments may quote the retired shape while explaining why it
    # went, so only code lines count.
    hits="$(grep -nE '\|[[:space:]]*grep[[:space:]][^|]*-[a-zA-Z]*[qmL]' "$script" | grep -vE '^[0-9]+:[[:space:]]*#' || true)"
    assert_eq "" "$hits" "$name does not pipe a producer into an early-exiting grep (-q/-m/-L)"
done

assert_no_grep "(^|[[:space:]])\"\\$\{(${OPTIONAL_FLAG_ARRAYS})\[@\]\}\"" "$SCRIPTS_DIR/worktree.sh" \
    "worktree.sh never expands an optional-flag array unguarded (bash 3.2 + nounset, #17626)"
assert_grep "\\$\{(${OPTIONAL_FLAG_ARRAYS})\[@\]\+\"\\$\{(${OPTIONAL_FLAG_ARRAYS})\[@\]\}\"\}" "$SCRIPTS_DIR/worktree.sh" \
    "worktree.sh passes its optional flags through the bash 3.2 safe expansion"

scratch="$(mktemp -d "${TMPDIR:-/tmp}/loom-strict-mode.XXXXXX")"
trap 'rm -rf "$scratch"' EXIT
git init -q -b main "$scratch/repo"
cd "$scratch/repo"
output="$("$SCRIPTS_DIR/worktree.sh")"
assert_contains "$output" "Loom Worktree Helper" "worktree.sh with no arguments prints help"
output="$("$SCRIPTS_DIR/cleanup-branches.sh")"
assert_contains "$output" "No feature branches found" "cleanup-branches.sh accepts an empty repository"

# Exercise the monitor with a finite log and no running daemon. The startup
# clock read succeeds. The next read, inside the background reader, fails.
mkdir -p scripts bin .loom
printf '#!/bin/sh\nexit 0\n' > scripts/clean-tmux.sh
printf '#!/bin/sh\necho "$$" > .loom/.daemon.pid\n' > scripts/start-daemon.sh
printf '#!/bin/sh\necho "monitor fixture"\n' > bin/tail
cat > bin/date <<'STUB'
#!/bin/sh
if [ -f clock-started ]; then
    exit 42
fi
touch clock-started
echo 100
STUB
chmod +x scripts/*.sh bin/*
rc=0
TERM=xterm PATH="$PWD/bin:$PATH" "$REPO_ROOT/scripts/dev-daemon.sh" > "$scratch/monitor.log" 2>&1 || rc=$?
assert_eq "42" "$rc" "dev-daemon.sh propagates the log reader's failure"

echo
echo "────────────────────────────────"
echo "Results: $TESTS_PASSED/$TESTS_RUN passed, $TESTS_FAILED failed"
[[ $TESTS_FAILED -eq 0 ]] || exit 1
