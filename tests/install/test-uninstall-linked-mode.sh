#!/usr/bin/env bash
# Test suite for linked install mode safety (#16391, parent #16387).
#
# Usage: ./tests/install/test-uninstall-linked-mode.sh
#
# Background: a linked consumer holds some Loom-managed directories as
# directory symlinks into a shared, read-only host install (`.loom/scripts ->
# /opt/agent-tools/loom/stable/scripts`). `[[ -f "$repo/.loom/scripts/x.sh" ]]`
# is TRUE through such a link, so every deletion path that trusted a
# `[[ -f ]]` test -- uninstall's manifest loop, its --clean sweep, its legacy
# heuristic fallback, the installer's stale-file sweep and its retired-file
# sweep -- would have deleted x.sh INSIDE the host install, for every consumer
# on the host.
#
# The rules this suite pins:
#   * no file or directory behind a symlinked managed directory is ever
#     removed, queued or walked -- only the symlink itself is unlinked;
#   * `.loom/install-metadata.json` "installed_links" is the record of those
#     links (helpers in scripts/install/manifest.sh); uninstall unlinks every
#     recorded link, live OR dangling, unless pinned in .loom/resync-ignore;
#   * the uninstaller still reads "installed_files" correctly when a sibling
#     "installed_links" array is present;
#   * copy-mode behaviour is unchanged;
#   * an "installed_links" target or "installed_files" path containing `[`,
#     `]`, `"` or `\` is read whole by every reader tier -- jq, python3 alone,
#     awk alone (#16787) -- and the real uninstaller unlinks a consumer whose
#     host install lives under `Loom [stable]` with no jq on PATH.
#
# Every case runs the REAL production code (uninstall-loom.sh --yes --local,
# loom_sweep_stale_files, loom_remove_retired_files, the manifest.sh helpers)
# against an external host tree, read-only (0555/0444) for most cases and
# writable for the ones that prove no deletion is even attempted -- a
# read-only dir also makes `rm` fail, which alone cannot tell "never tried"
# from "tried and was refused". Every case asserts the tree is byte-identical
# afterwards.
#
# Retired-file cases override LOOM_RETIRED_FILES with a one-row table naming
# this suite's own sentinel: the symlink-ancestor guard is what is under test,
# not the digest table (whose parity is pinned by scripts/test-installer.sh
# Section 5b and loom-daemon/src/init/retired.rs), and that keeps the suite
# independent of a historical git blob being reachable in a shallow checkout.
#
# Exit code 0 = all tests pass, 1 = failures detected.

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
UNINSTALL_SH="$REPO_ROOT/scripts/uninstall-loom.sh"
MANIFEST_SH="$REPO_ROOT/scripts/install/manifest.sh"
STALE_SH="$REPO_ROOT/scripts/install/stale-files.sh"
RETIRED_SH="$REPO_ROOT/scripts/install/retired-files.sh"

source "$SCRIPT_DIR/lib/assert.sh"

WORK="$(mktemp -d)"
cleanup() {
  # The host trees are deliberately read-only during the cases; open the whole
  # scratch directory up so it can actually be removed.
  chmod -R u+w "$WORK" 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT

# Keep the uninstaller's machine-level shim cleanup (Step 5b) away from this
# host's real ~/.local/bin: it only ever removes dangling loom-tools symlinks,
# but a test has no business looking there at all.
export LOOM_DAEMON_BIN_DIR="$WORK/no-such-bin"

# make_host — the shared host install every case points at. Holds sentinel
# files whose names Loom really ships (so the ownership intersection in both
# sweeps does not filter them out for an unrelated reason), plus the retired
# basename release.md. Read-only (0555/0444) unless "writable" is passed --
# see the writable-host cases below for why both matter. Prints nothing.
make_host() {
  local host="$1"
  mkdir -p "$host/scripts/lib" "$host/roles" "$host/docs" "$host/bin" "$host/commands" "$host/hooks"
  printf '# host script\n'        > "$host/scripts/check-host-sleep.sh"
  printf '# host lib\n'           > "$host/scripts/lib/host-only.sh"
  printf '# host role\n'          > "$host/roles/builder.md"
  printf '# host doc\n'           > "$host/docs/build-gate.md"
  printf '#!/bin/sh\necho host\n' > "$host/bin/loom"
  # Retired basename (#3572): the real table would want this gone.
  printf '# retired release skill\n' > "$host/commands/release.md"
  printf '# host command\n'      > "$host/commands/builder.md"
  printf '# host hook\n'          > "$host/hooks/post-tool.sh"
  chmod -R a-w "$host"
  if [[ "${2:-}" == "writable" ]]; then
    chmod -R u+w "$host"
  fi
}

# fingerprint <dir> — every entry (files, dirs, links) with file contents, so
# a removed empty directory or an altered byte both show up.
fingerprint() {
  local dir="$1" f
  (cd "$dir" && find . | sort | while IFS= read -r f; do
    if [[ -f "$f" && ! -L "$f" ]]; then
      printf '%s %s\n' "$f" "$(sha256sum "$f" | awk '{print $1}')"
    else
      printf '%s\n' "$f"
    fi
  done)
}

# new_target <dir> — a minimal git repo Loom can be uninstalled from.
new_target() {
  local target="$1"
  mkdir -p "$target"
  git -C "$target" init -q
  git -C "$target" config user.email "test@example.com"
  git -C "$target" config user.name "test"
}

commit_all() { git -C "$1" add -A && git -C "$1" commit -q -m init; }

# link_target <target> — a linked consumer: every managed directory is a
# symlink into the host tree, recorded in install-metadata.json alongside an
# EMPTY installed_files. `<host>` is substituted with the real host path.
link_target() {
  local target="$1" host="$2"
  new_target "$target"
  mkdir -p "$target/.loom" "$target/.claude/commands"
  ln -s "$host/scripts"  "$target/.loom/scripts"
  ln -s "$host/roles"    "$target/.loom/roles"
  ln -s "$host/docs"     "$target/.loom/docs"
  ln -s "$host/bin"      "$target/.loom/bin"
  ln -s "$host/commands" "$target/.claude/commands/loom"
  cat > "$target/.loom/install-metadata.json" <<EOF
{
  "loom_version": "0.0.0-linked",
  "loom_commit": "test",
  "installed_files": [],
  "installed_links": [
    {"path": ".loom/scripts", "target": "$host/scripts"},
    {"path": ".loom/roles", "target": "$host/roles"},
    {"path": ".loom/docs", "target": "$host/docs"},
    {"path": ".loom/bin", "target": "$host/bin"},
    {"path": ".claude/commands/loom", "target": "$host/commands"}
  ]
}
EOF
  printf '{"version": 2}\n' > "$target/.loom/manifest.json"
  commit_all "$target"
}

LINKS=(.loom/scripts .loom/roles .loom/docs .loom/bin .claude/commands/loom)

# assert_host_untouched <label> — the host fingerprint equals the snapshot.
HOST_SNAPSHOT=""
assert_host_untouched() {
  assert_eq "$1: external host tree is byte-identical (nothing deleted through a link)" \
    "$HOST_SNAPSHOT" "$(fingerprint "$WORK/host")"
}

# assert_links_gone <label> <target> — every managed link is gone, as a link
# and as a path, and nothing was created in its place.
assert_links_gone() {
  local label="$1" target="$2" l all_gone=yes
  for l in "${LINKS[@]}"; do
    if [[ -L "$target/$l" || -e "$target/$l" ]]; then all_gone=no; fi
  done
  assert_eq "$label: all managed directory symlinks unlinked" "yes" "$all_gone"
}

# ============================================================================
# Tests 1-2: the manifest-based uninstall, plain and --clean, against a linked
# consumer. --clean is the worst case: its documented contract is "including
# unknown files", and pre-#16391 that sweep walked straight through the link.
# ============================================================================
echo ""
echo "=== manifest-based --local uninstall on a linked consumer ==="
make_host "$WORK/host"
HOST_SNAPSHOT="$(fingerprint "$WORK/host")"

for MODE in "" "--clean"; do
  T="$WORK/t1${MODE:+-clean}"
  link_target "$T" "$WORK/host"
  OUT="$("$UNINSTALL_SH" --yes --local $MODE "$T" 2>&1)"
  RC=$?
  assert_eq "--local $MODE: exit 0" "0" "$RC"
  assert_links_gone "--local $MODE" "$T"
  assert_host_untouched "--local $MODE"
  assert_eq "--local $MODE: install-metadata.json removed" "no" \
    "$([[ -f "$T/.loom/install-metadata.json" ]] && echo yes || echo no)"
  # The links were tracked, so their removal must be staged, not just done.
  assert_eq "--local $MODE: staged deletions cover every link" "5" \
    "$(git -C "$T" status --porcelain -- "${LINKS[@]}" | grep -c '^D  ')"
  assert_eq "--local $MODE: output names the symlinks as unlinked" "yes" \
    "$(printf '%s' "$OUT" | grep -qF 'directory symlinks will be unlinked (what they point at is left untouched)' && echo yes || echo no)"
  rm -rf "$T"
done

# ============================================================================
# Test 3: transition manifest -- a previous installed_files entry sits beneath
# a directory that is NOW a symlink (the shape an upgrade from copy mode to
# linked mode leaves behind). `[[ -f ]]` is true for each one through the
# link; none may be removed. Also pins that installed_files is still read
# correctly next to a sibling installed_links array (the old greedy parse
# swallowed the link objects and lost the file list).
# ============================================================================
echo ""
echo "=== transition manifest: installed_files entries beneath now-symlinked dirs ==="
T="$WORK/t3"
link_target "$T" "$WORK/host"
cat > "$T/.loom/install-metadata.json" <<EOF
{
  "loom_version": "0.0.0-linked",
  "loom_commit": "test",
  "installed_files": [".loom/scripts/check-host-sleep.sh",".claude/commands/loom/builder.md"],
  "installed_links": [
    {"path": ".loom/scripts", "target": "$WORK/host/scripts"},
    {"path": ".claude/commands/loom", "target": "$WORK/host/commands"}
  ]
}
EOF
commit_all "$T"
OUT="$("$UNINSTALL_SH" --yes --local --clean "$T" 2>&1)"
assert_links_gone "transition" "$T"
assert_host_untouched "transition"
assert_eq "transition: the behind-a-link entries are reported as skipped, not silently" "yes" \
  "$(printf '%s' "$OUT" | grep -qF 'installed_files entries sit behind a symlinked Loom directory' && echo yes || echo no)"
rm -rf "$T"

# ============================================================================
# Test 4: a DANGLING managed link (host version retired). `[[ -d ]]` and
# `[[ -f ]]` are both false for it, so pre-#16391 nothing ever saw it and it
# lingered forever; the Step 7 sweep could not remove it either.
# ============================================================================
echo ""
echo "=== dangling managed symlink is removed cleanly ==="
T="$WORK/t4"
link_target "$T" "$WORK/host"
rm "$T/.loom/docs"
ln -s "$WORK/host/retired-version/docs" "$T/.loom/docs"
commit_all "$T"
OUT="$("$UNINSTALL_SH" --yes --local "$T" 2>&1)"
assert_eq "dangling: exit 0" "0" "$?"
assert_eq "dangling: the dangling link is gone" "no" "$([[ -L "$T/.loom/docs" ]] && echo yes || echo no)"
assert_links_gone "dangling" "$T"
assert_host_untouched "dangling"
rm -rf "$T"

# ============================================================================
# Test 5: a link the repo declared its own in .loom/resync-ignore survives.
# ============================================================================
echo ""
echo "=== .loom/resync-ignore pins a managed link ==="
T="$WORK/t5"
link_target "$T" "$WORK/host"
printf '# keep our own link\nscripts\n' > "$T/.loom/resync-ignore"
commit_all "$T"
OUT="$("$UNINSTALL_SH" --yes --local --clean "$T" 2>&1)"
assert_eq "pinned: .loom/scripts symlink survives" "yes" "$([[ -L "$T/.loom/scripts" ]] && echo yes || echo no)"
assert_eq "pinned: it still points where it did" "$WORK/host/scripts" "$(readlink "$T/.loom/scripts")"
assert_eq "pinned: the unpinned links are still removed" "yes" \
  "$([[ ! -L "$T/.loom/roles" && ! -L "$T/.loom/docs" && ! -L "$T/.loom/bin" && ! -L "$T/.claude/commands/loom" ]] && echo yes || echo no)"
assert_eq "pinned: preservation is named in the output" "yes" \
  "$(printf '%s' "$OUT" | grep -qF 'preserving .loom/scripts symlink (declared repo-owned in .loom/resync-ignore)' && echo yes || echo no)"
assert_host_untouched "pinned"
rm -rf "$T"

# ============================================================================
# Tests 6a-6b: the LEGACY heuristic fallback (no installed_files field) on a
# linked consumer. It maps every file under defaults/ to a target path and
# `rm -f`s the ones that exist -- and through the links, they all "exist".
# The host tree deliberately ships same-named files to make that certain.
# ============================================================================
echo ""
echo "=== legacy heuristic fallback on a linked consumer ==="
for MODE in "" "--clean"; do
  T="$WORK/t6${MODE:+-clean}"
  link_target "$T" "$WORK/host"
  # Pre-manifest metadata: no installed_files, so no installed_links either --
  # the links are discovered on disk alone.
  printf '{"loom_version": "0.0.0", "loom_commit": "old"}\n' > "$T/.loom/install-metadata.json"
  commit_all "$T"
  OUT="$("$UNINSTALL_SH" --yes --local $MODE "$T" 2>&1)"
  assert_eq "legacy $MODE: exit 0" "0" "$?"
  assert_links_gone "legacy $MODE" "$T"
  assert_host_untouched "legacy $MODE"
  rm -rf "$T"
done

# ============================================================================
# Test 7: copy mode is unchanged -- a real-directory consumer still has its
# manifest-listed files removed.
# ============================================================================
echo ""
echo "=== copy-mode consumer: manifest-listed files are still removed ==="
T="$WORK/t7"
new_target "$T"
mkdir -p "$T/.loom/scripts" "$T/.loom/roles"
printf '# copy\n' > "$T/.loom/scripts/check-host-sleep.sh"
printf '# role\n' > "$T/.loom/roles/builder.md"
printf '{"installed_files": [".loom/scripts/check-host-sleep.sh",".loom/roles/builder.md"]}\n' > "$T/.loom/install-metadata.json"
commit_all "$T"
"$UNINSTALL_SH" --yes --local "$T" >/dev/null 2>&1
assert_eq "copy mode: exit 0" "0" "$?"
assert_eq "copy mode: listed script removed" "no" "$([[ -f "$T/.loom/scripts/check-host-sleep.sh" ]] && echo yes || echo no)"
assert_eq "copy mode: listed role removed" "no" "$([[ -f "$T/.loom/roles/builder.md" ]] && echo yes || echo no)"
rm -rf "$T"

# ============================================================================
# Tests 7b-7d: a WRITABLE host tree. The read-only host above proves the
# uninstaller never even reaches for a file behind a link; it also happens to
# make `rm` fail, so by itself it cannot tell "never tried" from "tried and
# was refused". These cases use a host the uninstaller COULD write to, in the
# two shapes where pre-#16391 code actually deleted the host's file: a
# manifest whose installed_files names a path behind the link (with the link
# array absent, and with it ordered BEFORE installed_files -- both read
# correctly by the old parser), and the legacy heuristic fallback.
# ============================================================================
echo ""
echo "=== writable host: nothing behind a link is deleted ==="
make_host "$WORK/rw-host" writable
RW_SNAPSHOT="$(fingerprint "$WORK/rw-host")"

# 7b: installed_files names a file behind the link; no installed_links at all.
T="$WORK/t7b"
new_target "$T"
mkdir -p "$T/.loom"
ln -s "$WORK/rw-host/scripts" "$T/.loom/scripts"
printf '{"installed_files": [".loom/scripts/check-host-sleep.sh"]}\n' > "$T/.loom/install-metadata.json"
commit_all "$T"
"$UNINSTALL_SH" --yes --local "$T" >/dev/null 2>&1
assert_eq "writable host, files-only manifest: exit 0" "0" "$?"
assert_eq "writable host, files-only manifest: the host file behind the link survives, byte-identical" "# host script" \
  "$(cat "$WORK/rw-host/scripts/check-host-sleep.sh" 2>/dev/null)"
assert_eq "writable host, files-only manifest: whole host tree unchanged" "$RW_SNAPSHOT" "$(fingerprint "$WORK/rw-host")"
assert_eq "writable host, files-only manifest: the link itself is still unlinked" "no" "$([[ -L "$T/.loom/scripts" ]] && echo yes || echo no)"
rm -rf "$T"

# 7c: same, with installed_links ordered BEFORE installed_files.
T="$WORK/t7c"
new_target "$T"
mkdir -p "$T/.loom"
ln -s "$WORK/rw-host/scripts" "$T/.loom/scripts"
cat > "$T/.loom/install-metadata.json" <<EOF
{"installed_links": [{"path": ".loom/scripts", "target": "$WORK/rw-host/scripts"}], "installed_files": [".loom/scripts/check-host-sleep.sh"]}
EOF
commit_all "$T"
"$UNINSTALL_SH" --yes --local --clean "$T" >/dev/null 2>&1
assert_eq "writable host, links-first manifest + --clean: exit 0" "0" "$?"
assert_eq "writable host, links-first manifest: host tree unchanged" "$RW_SNAPSHOT" "$(fingerprint "$WORK/rw-host")"
assert_links_gone "writable host, links-first manifest" "$T"
rm -rf "$T"

# 7d: legacy heuristic (no manifest), --clean.
T="$WORK/t7d"
new_target "$T"
mkdir -p "$T/.loom" "$T/.claude/commands"
ln -s "$WORK/rw-host/scripts" "$T/.loom/scripts"
ln -s "$WORK/rw-host/commands" "$T/.claude/commands/loom"
printf '{"loom_version": "0.0.0", "loom_commit": "old"}\n' > "$T/.loom/install-metadata.json"
commit_all "$T"
"$UNINSTALL_SH" --yes --local --clean "$T" >/dev/null 2>&1
assert_eq "writable host, legacy heuristic + --clean: exit 0" "0" "$?"
assert_eq "writable host, legacy heuristic: host tree unchanged" "$RW_SNAPSHOT" "$(fingerprint "$WORK/rw-host")"
assert_links_gone "writable host, legacy heuristic" "$T"
rm -rf "$T"

# ============================================================================
# Tests 8-10: the helpers in scripts/install/manifest.sh, driven directly.
# ============================================================================
echo ""
echo "=== manifest.sh linked-mode helpers ==="
# links_as_lines — a helper's NUL-delimited path/target pairs as "path=target"
# lines, for the line-oriented assertions below (single-record fixtures only).
links_as_lines() {
  local p t
  while IFS= read -r -d '' p && IFS= read -r -d '' t; do
    printf '%s=%s\n' "$p" "$t"
  done
}
export -f links_as_lines
HELPER_OUT="$(bash -c '
  set -euo pipefail
  source "$1"
  R="$2/repo"
  mkdir -p "$R/.loom/real" "$R/.claude/commands"
  ln -s "$2/host/scripts" "$R/.loom/scripts"
  ln -s "$2/gone" "$R/.loom/dangling"
  echo "ancestor:$( _has_symlink_ancestor_under "$R" .loom/scripts/lib/x.sh && echo yes || echo no)"
  echo "ancestor-real:$( _has_symlink_ancestor_under "$R" .loom/real/x.sh && echo yes || echo no)"
  echo "ancestor-file:$( _has_symlink_ancestor_under "$R" CLAUDE.md && echo yes || echo no)"
  echo "ancestor-norm:$( _has_symlink_ancestor_under "$R" ./.loom/scripts/x/ && echo yes || echo no)"
  echo "emit:$(_emit_installed_links_manifest "$R" .loom/scripts .loom/real .loom/dangling)"
  echo "emit-none:$(_emit_installed_links_manifest "$R" .loom/real .loom/roles)"
  printf "{\"installed_files\": [\".loom/a\"], \"installed_links\": [{\"path\": \".loom/scripts\", \"target\": \"%s/host/scripts\"}]}\n" "$2" > "$2/meta.json"
  echo "links:$(_parse_installed_links "$2/meta.json" | links_as_lines)"
  echo "files:$(_parse_installed_files "$2/meta.json" | tr "\0" " ")"
' _ "$MANIFEST_SH" "$WORK")"
while IFS= read -r line; do
  key="${line%%:*}"; val="${line#*:}"
  case "$key" in
    ancestor)       assert_eq "_has_symlink_ancestor_under sees the symlinked parent" "yes" "$val" ;;
    ancestor-real)  assert_eq "_has_symlink_ancestor_under: real directories -> no" "no" "$val" ;;
    ancestor-file)  assert_eq "_has_symlink_ancestor_under: top-level file -> no" "no" "$val" ;;
    ancestor-norm)  assert_eq "_has_symlink_ancestor_under: ./ and trailing / normalised" "yes" "$val" ;;
    emit)           assert_eq "_emit_installed_links_manifest records live and dangling links in argument order" \
                      "[{\"path\":\".loom/scripts\",\"target\":\"$WORK/host/scripts\"},{\"path\":\".loom/dangling\",\"target\":\"$WORK/gone\"}]" "$val" ;;
    emit-none)      assert_eq "_emit_installed_links_manifest: nothing linked -> []" "[]" "$val" ;;
    links)          assert_eq "_parse_installed_links (jq): one NUL-delimited path/target pair" ".loom/scripts=$WORK/host/scripts" "$val" ;;
    files)          assert_eq "_parse_installed_files reads its own array beside installed_links" ".loom/a " "$val" ;;
  esac
done <<< "$HELPER_OUT"

# The awk fallback of both parsers (no jq on PATH), and the installer-side
# linked-mode exclusion.
mkdir -p "$WORK/nojq-bin"
for b in awk sed grep readlink cat find sort tr dirname; do ln -sf "$(command -v "$b")" "$WORK/nojq-bin/$b"; done
HELPER_OUT="$(PATH="$WORK/nojq-bin" "$BASH" -c '
  set -euo pipefail
  source "$1"
  echo "links:$(_parse_installed_links "$2/meta.json" | links_as_lines)"
  echo "files:$(_parse_installed_files "$2/meta.json" | tr "\0" " ")"
  echo "nolinks:$(_parse_installed_links /dev/null)"
  echo "linked-scripts:$(LINKED_MODE=true LOOM_ROOT="$3" TARGET_PATH="$2/repo" _emit_installed_files_manifest | grep -c "\".loom/scripts/")"
  echo "copy-scripts:$(LOOM_ROOT="$3" TARGET_PATH="$2/repo" _emit_installed_files_manifest | grep -c "\".loom/scripts/")"
  echo "ownership-scripts:$(LINKED_MODE=true LOOM_ROOT="$3" TARGET_PATH="$2/repo" _emit_loom_ownership_set | grep -c "^.loom/scripts/")"
' _ "$MANIFEST_SH" "$WORK" "$REPO_ROOT")"
while IFS= read -r line; do
  key="${line%%:*}"; val="${line#*:}"
  case "$key" in
    links)          assert_eq "_parse_installed_links without jq (awk fallback)" ".loom/scripts=$WORK/host/scripts" "$val" ;;
    files)          assert_eq "_parse_installed_files without jq (awk fallback)" ".loom/a " "$val" ;;
    nolinks)        assert_eq "_parse_installed_links: no metadata file -> nothing" "" "$val" ;;
    linked-scripts) assert_eq "LINKED_MODE=true: installed-files manifest omits paths behind a managed link" "0" "$val" ;;
    copy-scripts)   assert_eq "copy mode: installed-files manifest unchanged (scripts still listed)" \
                      "$(LOOM_ROOT="$REPO_ROOT" TARGET_PATH="$WORK/repo" bash -c 'source "$1"; _emit_installed_files_manifest' _ "$MANIFEST_SH" | grep -c '".loom/scripts/')" "$val" ;;
    ownership-scripts) assert_eq "ownership set stays whole under LINKED_MODE=true" \
                      "$(LOOM_ROOT="$REPO_ROOT" TARGET_PATH="$WORK/repo" bash -c 'source "$1"; _emit_loom_ownership_set' _ "$MANIFEST_SH" | grep -c '^.loom/scripts/')" "$val" ;;
  esac
done <<< "$HELPER_OUT"

# ============================================================================
# Tests 11-12: the installer's stale-entry sweep (upgrade path), the exact
# routine install-loom.sh runs. The previous install linked .loom/scripts and
# .loom/docs; the upgrade narrows the link set to .loom/scripts only, so
# .loom/docs is a stale link while .loom/scripts stays current -- and the
# installed_files entry behind the current link must not be swept either.
# ============================================================================
echo ""
echo "=== stale-entry sweep on a previously linked consumer ==="
info() { echo "ℹ $*"; }
success() { echo "✓ $*"; }
warning() { echo "⚠ Warning: $*"; }
# shellcheck source=scripts/install/stale-files.sh
source "$STALE_SH"
OWNERSHIP_SET="$(LOOM_ROOT="$REPO_ROOT" TARGET_PATH="$WORK/none" _emit_loom_ownership_set)"

T="$WORK/t11"
new_target "$T"
mkdir -p "$T/.loom/roles"
ln -s "$WORK/host/scripts" "$T/.loom/scripts"
ln -s "$WORK/host/docs" "$T/.loom/docs"
printf '# stale copy of a shipped role\n' > "$T/.loom/roles/builder.md"
cat > "$T/.loom/install-metadata.json" <<EOF
{
  "installed_files": [".loom/scripts/check-host-sleep.sh",".loom/roles/builder.md"],
  "installed_links": [
    {"path": ".loom/scripts", "target": "$WORK/host/scripts"},
    {"path": ".loom/docs", "target": "$WORK/host/docs"}
  ]
}
EOF
commit_all "$T"
BEFORE_LINKS="$(readlink "$T/.loom/scripts")"
NEW_LINKS_JSON="[{\"path\":\".loom/scripts\",\"target\":\"$WORK/host/scripts\"}]"
OUT="$(cd "$WORK" && loom_sweep_stale_files "$T" "$T" "[]" "$NEW_LINKS_JSON" "$OWNERSHIP_SET" yes 2>&1)"
assert_eq "stale sweep: exit 0" "0" "$?"
assert_eq "stale sweep: the copy-mode stale file (not behind a link) is still removed" "no" \
  "$([[ -f "$T/.loom/roles/builder.md" ]] && echo yes || echo no)"
assert_eq "stale sweep: its removal is staged in git" "1" "$(git -C "$T" status --porcelain | grep -c '^D  .loom/roles/builder.md')"
assert_eq "stale sweep: the current link survives, pointing where it did" "$BEFORE_LINKS" "$(readlink "$T/.loom/scripts")"
assert_eq "stale sweep: the installed_files entry behind the current link is NOT swept (link target intact)" "yes" \
  "$([[ -f "$WORK/host/scripts/check-host-sleep.sh" ]] && echo yes || echo no)"
assert_eq "stale sweep: the stale installed_links entry (.loom/docs) has only its symlink removed" "no" \
  "$([[ -L "$T/.loom/docs" || -e "$T/.loom/docs" ]] && echo yes || echo no)"
assert_eq "stale sweep: the stale link removal is staged in git" "1" "$(git -C "$T" status --porcelain | grep -c '^D  .loom/docs')"
assert_host_untouched "stale sweep"
assert_eq "stale sweep: only the stale link is listed, the current one is not" "yes" \
  "$(printf '%s' "$OUT" | grep -qF -- '- .loom/docs' && ! printf '%s' "$OUT" | grep -qF -- '- .loom/scripts' && echo yes || echo no)"
rm -rf "$T"

# A stale-link entry whose path is now a REAL directory is left alone: a real
# directory is never removed by the sweep, link or no link.
T="$WORK/t12"
new_target "$T"
mkdir -p "$T/.loom/docs"
printf 'real\n' > "$T/.loom/docs/keep.md"
cat > "$T/.loom/install-metadata.json" <<EOF
{"installed_files": [], "installed_links": [{"path": ".loom/docs", "target": "$WORK/host/docs"}]}
EOF
commit_all "$T"
(cd "$WORK" && loom_sweep_stale_files "$T" "$T" "[]" "[]" "$OWNERSHIP_SET" yes >/dev/null 2>&1)
assert_eq "stale sweep: a stale link entry that is now a real directory is untouched" "yes" \
  "$([[ -d "$T/.loom/docs" && -f "$T/.loom/docs/keep.md" && ! -L "$T/.loom/docs" ]] && echo yes || echo no)"
rm -rf "$T"

# A link that is NOT a Loom-managed directory is never a stale-link candidate.
T="$WORK/t12b"
new_target "$T"
mkdir -p "$T/.loom"
ln -s "$WORK/host/scripts" "$T/.loom/worktrees"
cat > "$T/.loom/install-metadata.json" <<EOF
{"installed_files": [], "installed_links": [{"path": ".loom/worktrees", "target": "$WORK/host/scripts"}]}
EOF
commit_all "$T"
(cd "$WORK" && loom_sweep_stale_files "$T" "$T" "[]" "[]" "$OWNERSHIP_SET" yes >/dev/null 2>&1)
assert_eq "stale sweep: a non-managed path in installed_links is left alone" "yes" "$([[ -L "$T/.loom/worktrees" ]] && echo yes || echo no)"
rm -rf "$T"
unset -f info success warning

# ============================================================================
# Tests 13-14: the retired-file sweep (content-gated) against a linked
# .claude/commands/loom holding the retired basename release.md.
# ============================================================================
echo ""
echo "=== retired-file sweep against a linked .claude/commands/loom ==="
info() { echo "ℹ $*"; }
success() { echo "✓ $*"; }
warning() { echo "⚠ Warning: $*"; }
# shellcheck source=scripts/install/retired-files.sh
source "$RETIRED_SH"
# One-row table naming this suite's sentinel content (see the header); read by
# loom_remove_retired_files at call time.
# shellcheck disable=SC2034
LOOM_RETIRED_FILES=".claude/commands/loom/release.md $(_loom_sha256 "$WORK/host/commands/release.md")"

T="$WORK/t13"
new_target "$T"
mkdir -p "$T/.claude/commands"
ln -s "$WORK/host/commands" "$T/.claude/commands/loom"
commit_all "$T"
OUT="$(cd "$WORK" && loom_remove_retired_files "$T" "$T" yes 2>&1)"
assert_eq "retired: exit 0" "0" "$?"
assert_eq "retired: the symlink is still there (not the sweep's to touch)" "yes" "$([[ -L "$T/.claude/commands/loom" ]] && echo yes || echo no)"
assert_eq "retired: skip is named in the output, not silent" "yes" \
  "$(printf '%s' "$OUT" | grep -qF 'skipping .claude/commands/loom/release.md (reached through a symlinked directory' && echo yes || echo no)"
assert_host_untouched "retired"

# Control: the same basename in a real directory IS removed, so the gate above
# is the symlink guard and not a broken hash table.
rm "$T/.claude/commands/loom"
mkdir -p "$T/.claude/commands/loom"
cp "$WORK/host/commands/release.md" "$T/.claude/commands/loom/release.md"
commit_all "$T"
OUT="$(cd "$WORK" && loom_remove_retired_files "$T" "$T" yes 2>&1)"
assert_eq "retired (control): the same file in a real directory is removed" "no" \
  "$([[ -f "$T/.claude/commands/loom/release.md" ]] && echo yes || echo no)"
rm -rf "$T"
unset -f info success warning

# ============================================================================
# Tests 15-16 (#16787): install-metadata.json entries whose path or target
# contains `[`, `]`, `"` or `\` are read whole. The manifest.sh helpers used
# to carry a private awk fallback that cut the links array at the first `]`
# and a target at the first `"`, so a host install under `Loom [stable]`
# parsed to ONE link with an EMPTY target and every later entry was dropped;
# they now share the structural reader verify-install.sh uses.
# ============================================================================
echo ""
echo "=== bracketed and quoted paths through every reader tier (#16787) ==="

# make_tier_bin <dir> [<tool>...] — a PATH holding bash, the text tools
# sourcing manifest.sh needs, and whichever extra tools are named. jq and
# python3 are on it only when named.
make_tier_bin() {
  local dir="$1"; shift
  local b
  mkdir -p "$dir"
  for b in bash awk sed grep cat find sort tr dirname readlink "$@"; do
    ln -sf "$(command -v "$b")" "$dir/$b"
  done
}

SPECIAL="$WORK/special"
mkdir -p "$SPECIAL"
sed "s|@BASE@|$SPECIAL|g" > "$SPECIAL/meta.json" <<'EOF'
{
  "installed_files": [".loom/a [x] \"y\".md", ".loom/b", "", 42],
  "installed_links": [
    {"path": ".loom/docs", "target": "@BASE@/Loom [stable]/docs", "role": "docs"},
    {"path": ".loom/roles", "target": "@BASE@/Loom [stable]/roles", "role": "roles"},
    {"path": ".loom/hooks", "target": "@BASE@/say \"hi\" \\ there/hooks"},
    {"path": "", "target": "@BASE@/ignored"},
    {"path": ".loom/bin", "role": "no target"}
  ]
}
EOF
printf '%s\0%s\0' \
  ".loom/docs" "$SPECIAL/Loom [stable]/docs" \
  ".loom/roles" "$SPECIAL/Loom [stable]/roles" \
  ".loom/hooks" "$SPECIAL/say \"hi\" \\ there/hooks" \
  ".loom/bin" "" > "$SPECIAL/links.expected"
printf '%s\0' ".loom/a [x] \"y\".md" ".loom/b" > "$SPECIAL/files.expected"

# tier : extra tools on its PATH : what `command -v` must find there. Every
# tier gets bash and the text tools sourcing manifest.sh needs; a tier that
# sees jq reads with jq, one that sees only python3 falls through to python3,
# and the last has neither, so it reaches the awk parser.
for TIER in "jq:jq:jq=yes python3=no" \
            "python3-only:python3:jq=no python3=yes" \
            "awk-only::jq=no python3=no"; do
  IFS=: read -r NAME EXTRA WANT_TOOLS <<< "$TIER"
  TIER_BIN="$WORK/tier-bin-$NAME"
  TIER_OUT="$WORK/tier-out-$NAME"
  mkdir -p "$TIER_OUT"
  # shellcheck disable=SC2086  # the tool list is deliberately word-split
  make_tier_bin "$TIER_BIN" $EXTRA
  assert_eq "${NAME} tier: the PATH holds exactly the readers named" "$WANT_TOOLS" \
    "$(PATH="$TIER_BIN" bash -c 'echo "jq=$(command -v jq >/dev/null 2>&1 && echo yes || echo no) python3=$(command -v python3 >/dev/null 2>&1 && echo yes || echo no)"')"
  PATH="$TIER_BIN" bash -c '
    set -euo pipefail
    source "$1"
    _parse_installed_links "$2" > "$3/links.got"
    _parse_installed_files "$2" > "$3/files.got"
  ' _ "$MANIFEST_SH" "$SPECIAL/meta.json" "$TIER_OUT"
  assert_eq "${NAME}: installed_links is byte-identical to the metadata (brackets, quotes, backslash; empty and target-less entries)" \
    "identical" "$(cmp -s "$SPECIAL/links.expected" "$TIER_OUT/links.got" && echo identical || echo differs)"
  assert_eq "${NAME}: installed_files is byte-identical to the metadata" \
    "identical" "$(cmp -s "$SPECIAL/files.expected" "$TIER_OUT/files.got" && echo identical || echo differs)"
done

# The real uninstaller with no jq on PATH, once through the python3 tier and
# once through the awk tier. The managed-link half is the issue's own scenario
# (a consumer linked into a host install under `Loom [stable]`); the copy-mode
# half is the discriminating one for the consumer's NUL-delimited read, since
# REMOVE_FILES comes from the metadata alone, while a live managed symlink is
# also found on disk whatever the metadata parsed to.
echo ""
echo "=== real uninstaller without jq: Loom [stable] links, and copy-mode files ==="
make_host "$WORK/stable/Loom [stable]"
STABLE_SNAPSHOT="$(fingerprint "$WORK/stable/Loom [stable]")"
NOJQ_FULL="$WORK/nojq-full"
mkdir -p "$NOJQ_FULL"
IFS=: read -r -a _path_dirs <<< "$PATH"
for d in "${_path_dirs[@]}"; do
  [[ -d "$d" ]] || continue
  for f in "$d"/*; do
    [[ -x "$f" && ! -d "$f" ]] || continue
    case "${f##*/}" in jq|python*) continue ;; esac
    [[ -e "$NOJQ_FULL/${f##*/}" ]] || ln -s "$f" "$NOJQ_FULL/${f##*/}"
  done
done
for TIER in python3 awk; do
  rm -f "$NOJQ_FULL/python3"
  [[ "$TIER" == "python3" ]] && ln -sf "$(command -v python3)" "$NOJQ_FULL/python3"

  T="$WORK/t16-links-$TIER"
  link_target "$T" "$WORK/stable/Loom [stable]"
  OUT="$(PATH="$NOJQ_FULL" "$UNINSTALL_SH" --yes --local "$T" 2>&1)"
  assert_eq "uninstall without jq (${TIER} tier): exit 0" "0" "$?"
  assert_eq "uninstall without jq (${TIER} tier): no command missing from the restricted PATH" "no" \
    "$(printf '%s' "$OUT" | grep -q 'command not found' && echo yes || echo no)"
  assert_links_gone "uninstall without jq (${TIER} tier)" "$T"
  assert_eq "uninstall without jq (${TIER} tier): host install under Loom [stable] is byte-identical" \
    "$STABLE_SNAPSHOT" "$(fingerprint "$WORK/stable/Loom [stable]")"
  rm -rf "$T"

  T="$WORK/t16-files-$TIER"
  new_target "$T"
  mkdir -p "$T/.loom/scripts" "$T/.loom/roles"
  printf '# copy\n' > "$T/.loom/scripts/check-host-sleep.sh"
  printf '# role\n' > "$T/.loom/roles/builder.md"
  printf '{"installed_files": [".loom/scripts/check-host-sleep.sh",".loom/roles/builder.md"]}\n' > "$T/.loom/install-metadata.json"
  commit_all "$T"
  OUT="$(PATH="$NOJQ_FULL" "$UNINSTALL_SH" --yes --local "$T" 2>&1)"
  assert_eq "copy mode without jq (${TIER} tier): exit 0" "0" "$?"
  assert_eq "copy mode without jq (${TIER} tier): listed script removed" "no" "$([[ -f "$T/.loom/scripts/check-host-sleep.sh" ]] && echo yes || echo no)"
  assert_eq "copy mode without jq (${TIER} tier): listed role removed" "no" "$([[ -f "$T/.loom/roles/builder.md" ]] && echo yes || echo no)"
  rm -rf "$T"
done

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
