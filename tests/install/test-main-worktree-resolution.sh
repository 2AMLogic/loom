#!/usr/bin/env bash
# Test suite for the installer's main-worktree path resolution.
#
# Usage: ./tests/install/test-main-worktree-resolution.sh
#
# Regression guard for #17626. install-loom.sh (two sites) and
# uninstall-loom.sh resolve "the main repository root" from the FIRST
# `worktree ` record of `git worktree list --porcelain` when the target sits
# inside a linked worktree. The listing used to be piped into `grep -m1`;
# under `set -o pipefail` an early-exiting grep can SIGPIPE git once the
# listing outgrows the pipe buffer, and the assignment then fails. The three
# sites now feed grep from a captured string instead.
#
# This suite pins BOTH halves of that contract:
#   1. Static: each site keeps the captured form (no producer pipe into an
#      early-exiting consumer), so the race cannot be reintroduced.
#   2. Dynamic: the expression extracted from each site, evaluated in a repo
#      whose MAIN worktree path contains spaces, returns that whole path when
#      run from inside a linked worktree, and empty outside any repository.
#
# Self-contained, no network. Exit code 0 = all tests pass, 1 = failures.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

source "$SCRIPT_DIR/lib/assert.sh"

INSTALL_SH="$REPO_ROOT/scripts/install-loom.sh"
UNINSTALL_SH="$REPO_ROOT/scripts/uninstall-loom.sh"

# extract_expr <file> <varname> -> the command substitution body of the site's
# assignment (everything between `NAME=$(` and the closing `)`), so the
# installer's own text is what gets evaluated, never a copy of it.
extract_expr() {
  local file="$1" name="$2" expr
  expr="$(sed -n -E "s/^[[:space:]]*${name}=\\$\((.*)\)[[:space:]]*\$/\1/p" "$file")"
  [[ -n "$expr" ]] || { echo "FATAL: no '${name}=\$(...)' assignment found in $file" >&2; exit 2; }
  printf '%s\n' "$expr"
}

# eval_expr <expr> <varname> <dir> -> the site's value with <varname> pointing
# at <dir>, evaluated from inside <dir> the way the installer runs.
eval_expr() {
  local expr="$1" name="$2" dir="$3"
  ( cd "$dir" && eval "${name}=\"\$dir\"; printf '%s' \"\$(${expr})\"" )
}

# --- 1. Static pins -----------------------------------------------------------
# <file> <expected number of captured-form sites>
for spec in "$INSTALL_SH 2" "$UNINSTALL_SH 1"; do
  f="${spec% *}"; want="${spec##* }"
  assert_eq "$f resolves the main worktree from a captured listing" \
    "$want" "$(grep -cF "grep -m1 '^worktree ' <<< \"\$(git -C " "$f")"
  assert_eq "$f no longer pipes the worktree listing into an early-exiting consumer" \
    "0" "$(grep -cE 'worktree list --porcelain[^|]*\|[[:space:]]*(head|grep)' "$f")"
done

# --- 2. Fixtures ---------------------------------------------------------------
WORK_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "$WORK_DIR"
}
trap cleanup EXIT

export GIT_CONFIG_GLOBAL="$WORK_DIR/gitconfig"
git config --global user.email t@t
git config --global user.name t
git config --global init.defaultBranch main

# The MAIN worktree lives under a path with spaces: `cut -d' ' -f2-` must keep
# everything after the first space of the `worktree <path>` record.
MAIN="$WORK_DIR/repo with spaces"
git init -q "$MAIN"
git -C "$MAIN" commit -q --allow-empty -m init
LINKED="$WORK_DIR/linked wt"
git -C "$MAIN" worktree add -q --detach "$LINKED" HEAD
# A second linked worktree, so "the first record" is never "the only record".
git -C "$MAIN" worktree add -q --detach "$WORK_DIR/another wt" HEAD
NO_REPO="$WORK_DIR/not a repo"
mkdir -p "$NO_REPO"

EXPECTED="$(cd "$MAIN" && pwd -P)"

# --- 3. Dynamic: evaluate each site's own expression ---------------------------
expr="$(extract_expr "$INSTALL_SH" "LOCAL_MAIN_WT")"
assert_eq "install-loom.sh local mode returns the main worktree path with spaces" \
  "$EXPECTED" "$(eval_expr "$expr" LOCAL_TARGET "$LINKED")"
assert_eq "install-loom.sh local mode yields an empty path outside a git repository" \
  "" "$(eval_expr "$expr" LOCAL_TARGET "$NO_REPO")"

expr="$(extract_expr "$INSTALL_SH" "MAIN_WORKTREE")"
assert_eq "install-loom.sh returns the main worktree path with spaces from a linked worktree" \
  "$EXPECTED" "$(eval_expr "$expr" TARGET_PATH "$LINKED")"
assert_eq "install-loom.sh yields an empty path outside a git repository" \
  "" "$(eval_expr "$expr" TARGET_PATH "$NO_REPO")"

expr="$(extract_expr "$UNINSTALL_SH" "MAIN_WORKTREE")"
assert_eq "uninstall-loom.sh returns the main worktree path with spaces from a linked worktree" \
  "$EXPECTED" "$(eval_expr "$expr" TARGET_PATH "$LINKED")"
assert_eq "uninstall-loom.sh yields an empty path outside a git repository" \
  "" "$(eval_expr "$expr" TARGET_PATH "$NO_REPO")"

echo
echo "==================================="
echo "Results: $PASS/$TOTAL passed, $FAIL failed"
if [[ "$FAIL" -ne 0 ]]; then
  exit 1
fi
