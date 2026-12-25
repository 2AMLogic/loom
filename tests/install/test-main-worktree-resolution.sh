#!/usr/bin/env bash
# Test suite for the installer's main-worktree path resolution.
#
# Usage: ./tests/install/test-main-worktree-resolution.sh
#
# Regression guard for #17626. install-loom.sh (two sites) and
# uninstall-loom.sh resolve "the main repository root" of their target. They
# used to read it from the FIRST `worktree ` record of `git worktree list
# --porcelain`, first through a pipe into `grep -m1` (under `set -o pipefail`
# an early-exiting grep can SIGPIPE git once the listing outgrows the pipe
# buffer), then from a captured listing. That record is not a checkout for a
# submodule or a `git init --separate-git-dir` repo: it names the metadata
# directory, and local mode would have written .gitignore into it. The three
# sites now call _find_main_checkout_root (defaults/scripts/lib/repo-root.sh),
# which asks git whether the target is a linked worktree.
#
# This suite pins BOTH halves of that contract:
#   1. Static: each site calls the shared resolver and sources it, and no
#      producer is piped into an early-exiting consumer.
#   2. Dynamic: the expression extracted from each site returns the whole
#      main checkout path (spaces included) from a linked worktree, the
#      checkout itself from a primary checkout whose .git is a file, and
#      empty outside any repository.
#   3. End to end: a local-mode dry run against a submodule names the
#      submodule checkout's .gitignore.
#
# Self-contained, no network. Exit code 0 = all tests pass, 1 = failures.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

source "$SCRIPT_DIR/lib/assert.sh"

# The resolver the extracted expressions call, from the file the installers
# source it from.
source "$REPO_ROOT/defaults/scripts/lib/repo-root.sh"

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
  assert_eq "$f resolves the main checkout through the shared resolver" \
    "$want" "$(grep -cE '=\$\(_find_main_checkout_root "\$[A-Z_]+" \|\| true\)$' "$f")"
  assert_eq "$f sources the resolver it calls" \
    "1" "$(grep -cF 'source "$LOOM_ROOT/defaults/scripts/lib/repo-root.sh"' "$f")"
  assert_eq "$f no longer reads the main checkout from the first worktree record" \
    "0" "$(grep -cF "grep -m1 '^worktree '" "$f")"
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

# Primary checkouts whose .git is a FILE: metadata kept elsewhere. Git's first
# worktree record names that metadata directory for both.
SEP="$WORK_DIR/separate checkout"
git init -q --separate-git-dir "$WORK_DIR/separate meta" "$SEP"
git -C "$SEP" commit -q --allow-empty -m init
git init -q "$WORK_DIR/component src"
git -C "$WORK_DIR/component src" commit -q --allow-empty -m init
git init -q "$WORK_DIR/consumer"
git -C "$WORK_DIR/consumer" -c protocol.file.allow=always submodule add -q "$WORK_DIR/component src" component >/dev/null 2>&1
SUB="$WORK_DIR/consumer/component"
SUB_LINKED="$WORK_DIR/component linked"
git -C "$SUB" worktree add -q --detach "$SUB_LINKED" HEAD
mkdir -p "$MAIN/sub dir"
[[ -f "$SEP/.git" && -f "$SUB/.git" ]] || { echo "FATAL: fixture checkouts do not carry a .git file" >&2; exit 2; }
SEP_EXPECTED="$(cd "$SEP" && pwd -P)"
SUB_EXPECTED="$(cd "$SUB" && pwd -P)"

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

for spec in "install-loom.sh local mode|$INSTALL_SH|LOCAL_MAIN_WT|LOCAL_TARGET" \
            "install-loom.sh|$INSTALL_SH|MAIN_WORKTREE|TARGET_PATH" \
            "uninstall-loom.sh|$UNINSTALL_SH|MAIN_WORKTREE|TARGET_PATH"; do
  IFS='|' read -r label file var target_var <<< "$spec"
  expr="$(extract_expr "$file" "$var")"
  assert_eq "$label keeps a --separate-git-dir primary checkout, not its metadata directory" \
    "$SEP_EXPECTED" "$(eval_expr "$expr" "$target_var" "$SEP")"
  assert_eq "$label keeps a submodule's primary checkout, not its metadata directory" \
    "$SUB_EXPECTED" "$(eval_expr "$expr" "$target_var" "$SUB")"
  assert_eq "$label resolves a linked worktree of a submodule to the submodule checkout" \
    "$SUB_EXPECTED" "$(eval_expr "$expr" "$target_var" "$SUB_LINKED")"
  assert_eq "$label still resolves a subdirectory of the main checkout to its root" \
    "$EXPECTED" "$(eval_expr "$expr" "$target_var" "$MAIN/sub dir")"
done

# --- 4. End to end: the local-mode dry run ---------------------------------------
# Local mode writes .gitignore at the resolved root, and --dry-run reports that
# path before the only writes it performs.
dry_run="$(bash "$INSTALL_SH" --local --dry-run "$SUB" 2>&1)" || true
assert_eq "local-mode dry run on a submodule names the submodule checkout's .gitignore" \
  "1" "$(grep -cF "$SUB_EXPECTED/.gitignore" <<< "$dry_run")"
assert_eq "local-mode dry run on a submodule never names the metadata directory" \
  "0" "$(grep -cF ".git/modules" <<< "$dry_run")"

# --- 5. Targets inside git metadata, and caller checkout overrides ---------------
BARE="$WORK_DIR/bare.git"
git init -q --bare "$BARE"

expr="$(extract_expr "$INSTALL_SH" "LOCAL_MAIN_WT")"
for spec in "the .git directory|$MAIN/.git|$EXPECTED" \
            ".git/hooks|$MAIN/.git/hooks|$EXPECTED" \
            "linked worktree metadata|$(git -C "$LINKED" rev-parse --absolute-git-dir)|$EXPECTED" \
            "submodule metadata|$WORK_DIR/consumer/.git/modules/component|$SUB_EXPECTED" \
            "separate git dir metadata|$WORK_DIR/separate meta|" \
            "a bare repository|$BARE|"; do
  IFS='|' read -r label dir want <<< "$spec"
  assert_eq "install-loom.sh local mode resolves $label" \
    "$want" "$(eval_expr "$expr" LOCAL_TARGET "$dir")"
done

LINKED_GIT_DIR="$(git -C "$LINKED" rev-parse --absolute-git-dir)"
dry_run="$(cd "$LINKED" && GIT_DIR="$LINKED_GIT_DIR" GIT_WORK_TREE="$LINKED" \
  bash "$INSTALL_SH" --local --dry-run "$LINKED" 2>&1)" || true
assert_eq "dry run with GIT_DIR and GIT_WORK_TREE set names the main checkout's .gitignore" \
  "1" "$(grep -cF "$EXPECTED/.gitignore" <<< "$dry_run")"

dry_run="$(bash "$INSTALL_SH" --local --dry-run "$MAIN/.git/hooks" 2>&1)" || true
assert_eq "dry run on .git/hooks names the checkout's .gitignore" \
  "1" "$(grep -cF "$EXPECTED/.gitignore" <<< "$dry_run")"

META_REPO="$WORK_DIR/metadata target"
git init -q "$META_REPO"
rc=0; bash "$INSTALL_SH" --yes --local "$META_REPO/.git" >/dev/null 2>&1 || rc=$?
assert_eq "local install on a .git directory succeeds" "0" "$rc"
rc=0; git -C "$META_REPO" check-ignore -q .loom/scripts/check-shutdown.sh || rc=$?
assert_eq "local install on a .git directory makes the checkout ignore Loom paths" "0" "$rc"

for dir in "$BARE" "$WORK_DIR/separate meta"; do
  for mode in --local ""; do
    rc=0; out="$(bash "$INSTALL_SH" --yes ${mode:+"$mode"} "$dir" 2>&1)" || rc=$?
    assert_eq "install ${mode:-(full)} refuses $dir" "1" "$((rc != 0))"
    if [[ -n "$mode" ]]; then
      assert_eq "install $mode on $dir says no checkout was found" \
        "1" "$(grep -cF "No checkout can be identified" <<< "$out")"
    fi
    assert_eq "install ${mode:-(full)} writes no .gitignore into $dir" \
      "0" "$([[ -e "$dir/.gitignore" ]] && echo 1 || echo 0)"
  done
done

echo
echo "==================================="
echo "Results: $PASS/$TOTAL passed, $FAIL failed"
if [[ "$FAIL" -ne 0 ]]; then
  exit 1
fi
