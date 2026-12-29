#!/usr/bin/env bash
# Test suite for install.sh::install_hooks_and_cli() hook preservation (#3625).
#
# Usage: ./tests/install/test-hooks-preserve.sh
#
# Verifies that the quick-install path does NOT silently clobber an existing
# (possibly downstream-tuned/forked) hook — most importantly a customized
# guard-destructive.sh with a hand-tuned rm allowlist. Preservation mirrors the
# skip-unless-force behavior in scripts/install-loom.sh:1099-1116; the previous
# install.sh implementation did an unconditional cp overwrite.
#
# Load the installer's hook functions in isolation with stub logging helpers.
#
# The same function retires the bash engine guard-destructive-generic.sh from a
# target (#17242): only once the installed dispatcher no longer runs it, and
# never a copy the target tracks in git.
#
# Exit code 0 = all tests pass, 1 = failures detected.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

source "$SCRIPT_DIR/lib/assert.sh"

# Stub logging helpers so the extracted function has them in scope.
info()    { :; }
success() { :; }
warning() { WARNINGS+="$*"$'\n'; }
WARNINGS=""
error()   { echo "error: $*" >&2; return 1; }

source "$SCRIPT_DIR/lib/quick-install-hooks.sh" || exit 1

# Build a fake loom_root whose defaults/hooks ships a dispatcher stand-in.
make_loom_root() {
  local root="$1"
  mkdir -p "$root/defaults/hooks"
  printf '%s\n' '#!/usr/bin/env bash' '# CANONICAL guard-destructive.sh' > \
    "$root/defaults/hooks/guard-destructive.sh"
}

TUNED_MARKER='# TUNED-FORK: downstream rm allowlist'

# ============================================================================
# Test 1: existing tuned hook is preserved (no force)
# ============================================================================
echo ""
echo "=== install_hooks_and_cli preserves an existing tuned hook ==="

LOOM_ROOT_DIR="$(mktemp -d)"
TARGET_DIR="$(mktemp -d)"
trap 'rm -rf "$LOOM_ROOT_DIR" "$TARGET_DIR"' EXIT
make_loom_root "$LOOM_ROOT_DIR"

mkdir -p "$TARGET_DIR/.loom/hooks"
printf '%s\n' '#!/usr/bin/env bash' "$TUNED_MARKER" > \
  "$TARGET_DIR/.loom/hooks/guard-destructive.sh"

install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR"

assert_eq "tuned hook preserved (default, no force)" \
  "yes" \
  "$(grep -qF "$TUNED_MARKER" "$TARGET_DIR/.loom/hooks/guard-destructive.sh" && echo yes || echo no)"

# ============================================================================
# Test 2: existing tuned hook IS overwritten when force=true
# ============================================================================
echo ""
echo "=== install_hooks_and_cli overwrites when force=true ==="

TARGET_DIR2="$(mktemp -d)"
mkdir -p "$TARGET_DIR2/.loom/hooks"
printf '%s\n' '#!/usr/bin/env bash' "$TUNED_MARKER" > \
  "$TARGET_DIR2/.loom/hooks/guard-destructive.sh"

install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR2" "true"

assert_eq "tuned hook overwritten with force=true" \
  "no" \
  "$(grep -qF "$TUNED_MARKER" "$TARGET_DIR2/.loom/hooks/guard-destructive.sh" && echo yes || echo no)"
assert_eq "canonical hook installed with force=true" \
  "yes" \
  "$(grep -qF 'CANONICAL' "$TARGET_DIR2/.loom/hooks/guard-destructive.sh" && echo yes || echo no)"
rm -rf "$TARGET_DIR2"

# ============================================================================
# Test 3: fresh target (no existing hook) installs the canonical hook
# ============================================================================
echo ""
echo "=== install_hooks_and_cli installs on a fresh target ==="

TARGET_DIR3="$(mktemp -d)"
install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR3"

assert_eq "hook installed on fresh target" \
  "yes" \
  "$([[ -f "$TARGET_DIR3/.loom/hooks/guard-destructive.sh" ]] && grep -qF 'CANONICAL' "$TARGET_DIR3/.loom/hooks/guard-destructive.sh" && echo yes || echo no)"
assert_eq "installed hook is executable" \
  "yes" \
  "$([[ -x "$TARGET_DIR3/.loom/hooks/guard-destructive.sh" ]] && echo yes || echo no)"
rm -rf "$TARGET_DIR3"

# ============================================================================
# Test 9 (#13801): hooks written earlier in the same run (not in the pre-init
# snapshot) are silent; a hook that predates the run still warns + is preserved.
# ============================================================================
echo ""
echo "=== snapshot: fresh-run hook silent, pre-existing hook warns (#13801) ==="

TARGET_DIR9="$(mktemp -d)"
mkdir -p "$TARGET_DIR9/.loom/hooks"
printf '%s\n' '#!/usr/bin/env bash' > "$TARGET_DIR9/.loom/hooks/roll-pause.sh"
printf '%s\n' '#!/usr/bin/env bash' > "$LOOM_ROOT_DIR/defaults/hooks/roll-pause.sh"
printf '%s\n' '#!/usr/bin/env bash' "$TUNED_MARKER" > "$TARGET_DIR9/.loom/hooks/guard-destructive.sh"
WARNINGS=""
# Snapshot lists only guard-destructive.sh; roll-pause was "written by init".
install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR9" false "guard-destructive.sh"

assert_eq "pre-existing hook warns" "1" \
  "$(grep -c 'Preserving existing hook: guard-destructive.sh' <<<"$WARNINGS")"
assert_eq "same-run hook is silent" "0" \
  "$(grep -c 'roll-pause.sh' <<<"$WARNINGS" || true)"
assert_eq "warning names --confirm-reinstall" "1" \
  "$(grep -c -- '--confirm-reinstall' <<<"$WARNINGS")"
assert_eq "pre-existing tuned hook still preserved" "yes" \
  "$(grep -qF "$TUNED_MARKER" "$TARGET_DIR9/.loom/hooks/guard-destructive.sh" && echo yes || echo no)"

TARGET_DIR10="$(mktemp -d)"
mkdir -p "$TARGET_DIR10/.loom"
cp -r "$LOOM_ROOT_DIR/defaults/hooks" "$TARGET_DIR10/.loom/hooks"
WARNINGS=""
install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR10" false ""
assert_eq "empty snapshot: no warnings" "" "$WARNINGS"
rm -rf "$TARGET_DIR9" "$TARGET_DIR10"

# ============================================================================
# Test 4 (#17242): an untracked bash engine from a prior install is removed
# once the installed dispatcher does not run it, and is never installed.
# ============================================================================
echo ""
echo "=== bash engine retirement (#17242) ==="

GENERIC=".loom/hooks/guard-destructive-generic.sh"
DISPATCHER=".loom/hooks/guard-destructive.sh"
has_generic() { [[ -f "$1/$GENERIC" ]] && echo yes || echo no; }
commit_all() {
  git -C "$1" add -A
  git -C "$1" -c user.name=t -c user.email=t@example.test commit -qm fixture
}
# A target as a pre-#17242 install left it: its dispatcher execs the engine.
old_install() {
  mkdir -p "$1/.loom/hooks"
  printf '%s\n' '#!/usr/bin/env bash' 'VENDORED_GUARD="$SCRIPT_DIR/guard-destructive-generic.sh"' \
    'exec bash "$VENDORED_GUARD"' > "$1/$DISPATCHER"
  printf '%s\n' '#!/usr/bin/env bash' '# bash engine' > "$1/$GENERIC"
}

TARGET_DIR4="$(mktemp -d)"
install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR4"
assert_eq "the bash engine is not installed on a fresh target" "no" "$(has_generic "$TARGET_DIR4")"
printf '%s\n' '#!/usr/bin/env bash' > "$TARGET_DIR4/$GENERIC"
install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR4"
assert_eq "a stale untracked engine is removed" "no" "$(has_generic "$TARGET_DIR4")"
rm -rf "$TARGET_DIR4"

# A preserved older dispatcher still runs the engine: removing it would leave
# that dispatcher with no guard.
TARGET_DIR5="$(mktemp -d)"
old_install "$TARGET_DIR5"
install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR5"
assert_eq "the engine stays beside a preserved dispatcher that runs it" "yes" "$(has_generic "$TARGET_DIR5")"
install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR5" true
assert_eq "replacing the dispatcher (force) removes the engine" "no" "$(has_generic "$TARGET_DIR5")"
rm -rf "$TARGET_DIR5"

# ============================================================================
# Test 5 (#17668): an engine the target tracks in git is shared with every other
# checkout and stays; an inherited GIT_DIR, which spawned agents set to their
# own worktree, must not decide that.
# ============================================================================
echo ""
echo "=== git-tracked bash engine kept (#17668) ==="

TARGET_DIR6="$(mktemp -d)"
OTHER_DIR6="$(mktemp -d)"
git init -q "$TARGET_DIR6"
git init -q "$OTHER_DIR6"
mkdir -p "$TARGET_DIR6/.loom/hooks"
echo '# bash engine' > "$TARGET_DIR6/$GENERIC"
commit_all "$TARGET_DIR6"
install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR6"
assert_eq "tracked engine kept" "yes" "$(has_generic "$TARGET_DIR6")"
assert_eq "tracked engine unchanged in git" "" \
  "$(git -C "$TARGET_DIR6" status --porcelain -- "$GENERIC")"
(
  export GIT_DIR="$OTHER_DIR6/.git" GIT_WORK_TREE="$OTHER_DIR6"
  install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR6"
)
assert_eq "tracked engine kept despite another repo's GIT_DIR" "yes" "$(has_generic "$TARGET_DIR6")"
rm -rf "$TARGET_DIR6" "$OTHER_DIR6"

# ============================================================================
# Test 6 (#17242): an old install reinstalled from the REAL hooks is left with a
# working guard: the installed dispatcher takes the daemon's decision, and
# without a deciding daemon denies instead of allowing.
# ============================================================================
echo ""
echo "=== reinstall over an old install leaves a working guard (#17242) ==="

REAL_ROOT="$(mktemp -d)"
mkdir -p "$REAL_ROOT/defaults/hooks"
cp "$REPO_ROOT/defaults/hooks/guard-destructive.sh" "$REAL_ROOT/defaults/hooks/"
printf '#!/bin/sh\ncat >/dev/null\necho DAEMON-DECIDED\nexit 10\n' > "$REAL_ROOT/daemon"
chmod +x "$REAL_ROOT/daemon"
TARGET_DIR7="$(mktemp -d)"
old_install "$TARGET_DIR7"
install_hooks_and_cli "$REAL_ROOT" "$TARGET_DIR7" true
run_installed() { # <daemon>
  printf '{"tool_input":{"command":"ls"},"cwd":"%s"}\n' "$TARGET_DIR7" |
    env -u LOOM_GUARD_WIRING_FAILOPEN LOOM_DAEMON_SELF_BIN="$1" bash "$TARGET_DIR7/$DISPATCHER" 2>/dev/null
}
assert_eq "the engine is gone" "no" "$(has_generic "$TARGET_DIR7")"
assert_eq "the daemon decides" "DAEMON-DECIDED" "$(run_installed "$REAL_ROOT/daemon")"
assert_eq "a missing daemon denies" "yes" \
  "$(run_installed "$REAL_ROOT/no-daemon" | grep -q '"permissionDecision":"deny"' && echo yes || echo no)"
rm -rf "$TARGET_DIR7" "$REAL_ROOT"

# ============================================================================
# Summary
# ============================================================================
echo ""
echo "=========================================="
echo -e "Results: ${PASS} passed, ${FAIL} failed, ${TOTAL} total"
echo "=========================================="

if [[ $FAIL -gt 0 ]]; then
  exit 1
fi
exit 0
