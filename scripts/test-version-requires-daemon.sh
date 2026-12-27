#!/usr/bin/env bash
# test-version-requires-daemon.sh - Unit tests for the requires_daemon half
# of scripts/version.sh (#17974).
#
# The post-merge bump owns this repo's install stamp: besides loom_version,
# `version.sh set` raises `requires_daemon` in .loom/install-metadata.json to
# the REQUIRES_DAEMON constant and never lowers it, because the Loom source
# repo is never resynced by a daemon and nothing else moved that floor.
#
# Builds a disposable scratch tree shaped like the files version.sh touches,
# with `cargo` and `npm` stubbed on PATH (the real ones regenerate lockfiles
# over the network), then runs the real scripts/version.sh against it.
#
# Usage: bash scripts/test-version-requires-daemon.sh
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VERSION_SH="$REPO_ROOT/scripts/version.sh"

RED='\033[0;31m'
GREEN='\033[0;32m'
NC='\033[0m'

passed=0
failed=0

pass() { echo -e "${GREEN}✓${NC} $1"; passed=$((passed + 1)); }
fail() { echo -e "${RED}✗${NC} $1"; failed=$((failed + 1)); }

check() {
  if [ "$2" = "$3" ]; then
    pass "$1"
  else
    fail "$1 (expected: $3, got: $2)"
  fi
}

SCRATCH="$(mktemp -d)"
trap 'rm -rf "$SCRATCH"' EXIT

# --- stubs: `cargo update` and `npm install` only move the lockfile entries
# the self-check reads, to whatever VERSION now says ------------------------
STUB_BIN="$SCRATCH/bin"
mkdir -p "$STUB_BIN"

cat > "$STUB_BIN/cargo" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
v="$(tr -d '[:space:]' < VERSION)"
awk -v v="$v" '
  $0 == "name = \"loom-daemon\"" { print; print "version = \"" v "\""; getline; next }
  { print }
' Cargo.lock > Cargo.lock.tmp
mv Cargo.lock.tmp Cargo.lock
STUB

cat > "$STUB_BIN/npm" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
v="$(tr -d '[:space:]' < ../VERSION)"
awk -v v="$v" '
  /"version": "/ && n < 2 { sub(/"version": "[^"]*"/, "\"version\": \"" v "\""); n++ }
  { print }
' package-lock.json > package-lock.json.tmp
mv package-lock.json.tmp package-lock.json
STUB
chmod +x "$STUB_BIN/cargo" "$STUB_BIN/npm"

# make_repo <requires-constant-line-or-empty> <install-metadata-json-or-empty>
make_repo() {
  local constant="$1" metadata="$2" dir="$SCRATCH/repo"
  rm -rf "$dir"
  mkdir -p "$dir/scripts" "$dir/mcp-loom" "$dir/loom-daemon/src" "$dir/.loom"
  cp "$VERSION_SH" "$dir/scripts/version.sh"
  printf '{"name":"loom","version":"1.0.0"}\n' > "$dir/package.json"
  printf '{"name":"mcp-loom","version":"1.0.0"}\n' > "$dir/mcp-loom/package.json"
  printf '[workspace.package]\nversion = "1.0.0"\n' > "$dir/Cargo.toml"
  printf '[workspace.dependencies]\nserde = { version = "1" }\n' >> "$dir/Cargo.toml"
  printf '1.0.0\n' > "$dir/VERSION"
  printf '[[package]]\nname = "loom-daemon"\nversion = "1.0.0"\n' > "$dir/Cargo.lock"
  printf '{\n  "name": "mcp-loom",\n  "version": "1.0.0",\n  "packages": {\n    "": {\n      "name": "mcp-loom",\n      "version": "1.0.0"\n    }\n  }\n}\n' \
    > "$dir/mcp-loom/package-lock.json"
  printf '//! install compat\n%s\n' "$constant" > "$dir/loom-daemon/src/install_compat.rs"
  if [ -n "$metadata" ]; then
    printf '%s\n' "$metadata" > "$dir/.loom/install-metadata.json"
  fi
  echo "$dir"
}

stamp() { jq -c '{loom_version, requires_daemon}' "$1/.loom/install-metadata.json"; }

run_set() {
  local dir="$1" to="$2"
  (
    cd "$dir"
    PATH="$STUB_BIN:$PATH" bash scripts/version.sh set "$to" 2>&1
  )
}

CONSTANT='pub const REQUIRES_DAEMON: &str = "0.20.189";'
OLD_STAMP='{"loom_version": "1.0.0", "requires_daemon": "0.20.34", "install_date": "2026-04-21"}'

# T1: check accepts a stale floor. The next bump raises it.
dir="$(make_repo "$CONSTANT" "$OLD_STAMP")"
check_status=0
bash "$dir/scripts/version.sh" check || check_status=$?
check "T1: matching versions pass check with a stale requires_daemon" "$check_status" "0"
check "T1: check leaves the install stamp intact" "$(cat "$dir/.loom/install-metadata.json")" "$OLD_STAMP"
out="$(run_set "$dir" 1.0.1)"
check "T1: the bump succeeds" "$?" "0"
check "T1: the floor is raised to REQUIRES_DAEMON" "$(stamp "$dir")" \
  '{"loom_version":"1.0.1","requires_daemon":"0.20.189"}'
check "T1: every other key is kept" \
  "$(jq -r '.install_date' "$dir/.loom/install-metadata.json")" "2026-04-21"
check "T1: the output says so" "$(printf '%s' "$out" | grep -c 'requires_daemon raised to 0.20.189')" "1"

# T2: a floor at or above the constant is kept, never lowered.
for recorded in 0.20.189 0.20.193 v0.20.193 ' 0.20.193 ' '  v00.020.0189  ' \
  $'\t\u00a0v0.20.193\u2003\n' 0.20.18446744073709551615; do
  dir="$(make_repo "$CONSTANT" "$(jq -cn --arg floor "$recorded" \
    '{loom_version:"1.0.0", requires_daemon:$floor}')")"
  out="$(run_set "$dir" 1.0.1)"
  check "T2 ($recorded): the bump succeeds" "$?" "0"
  check "T2 ($recorded): the floor is not lowered" "$(stamp "$dir")" \
    "$(jq -cn --arg floor "$recorded" '{loom_version:"1.0.1", requires_daemon:$floor}')"
  check "T2 ($recorded): nothing claims a raise" "$(printf '%s' "$out" | grep -c 'raised to')" "0"
done

# T3: no floor on record (a stamp from before the contract) is written.
for missing in '{"loom_version": "1.0.0"}' '{"loom_version": "1.0.0", "requires_daemon": null}' \
  '{"loom_version": "1.0.0", "requires_daemon": ""}' \
  '{"loom_version": "1.0.0", "requires_daemon": "0.20.18446744073709551616"}'; do
  dir="$(make_repo "$CONSTANT" "$missing")"
  run_set "$dir" 1.0.1 > /dev/null
  check "T3 ($missing): the floor is written" "$(stamp "$dir")" '{"loom_version":"1.0.1","requires_daemon":"0.20.189"}'
done

# T4: a constant it cannot read leaves the stamp's floor alone, and the
# release is not blocked.
for constant in '' 'pub const REQUIRES_DAEMON: &str = "soon";' 'pub const OTHER: &str = "0.20.189";'; do
  dir="$(make_repo "$constant" "$OLD_STAMP")"
  out="$(run_set "$dir" 1.0.1)"
  check "T4 (constant '$constant'): the bump still succeeds" "$?" "0"
  check "T4 (constant '$constant'): the floor is left as recorded" "$(stamp "$dir")" \
    '{"loom_version":"1.0.1","requires_daemon":"0.20.34"}'
done

# T5: without an install stamp (a checkout that is not dogfooded) nothing is
# invented.
dir="$(make_repo "$CONSTANT" '')"
out="$(run_set "$dir" 1.0.1)"
check "T5: the bump succeeds" "$?" "0"
check "T5: no install metadata is created" "$([ -e "$dir/.loom/install-metadata.json" ] && echo yes || echo no)" "no"

# T6: the read this shares with the installer: the real constant's line is
# found by the sed, so the real tree would be raised, not skipped.
# The script finds its root from its own path, so it is sourced as `$0`.
real="$(bash -c '
  source "$0" list > /dev/null
  requires_daemon_from_source
' "$REPO_ROOT/scripts/version.sh")"
real_constant="$(sed -n 's/^pub const REQUIRES_DAEMON: &str = "\([0-9][0-9.]*\)";$/\1/p' \
  "$REPO_ROOT/loom-daemon/src/install_compat.rs")"
check "T6: the real tree's constant is read" "$real" "$real_constant"
check "T6: and it is a version" "$([[ "$real" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] && echo yes || echo no)" "yes"

# T7: main's stamp keeps the last release's floor while the next patch is
# still provisional. The real post-merge bump publishes that new minimum.
dir="$(make_repo 'pub const REQUIRES_DAEMON: &str = "1.0.1";' \
  '{"loom_version":"1.0.0","requires_daemon":"0.20.189"}')"
check_status=0
bash "$dir/scripts/version.sh" check || check_status=$?
check "T7: pre-release version check passes" "$check_status" "0"
check "T7: the released floor is still recorded" "$(stamp "$dir")" \
  '{"loom_version":"1.0.0","requires_daemon":"0.20.189"}'
(
  cd "$dir"
  PATH="$STUB_BIN:$PATH" bash scripts/version.sh bump patch > /dev/null
)
check "T7: the patch bump publishes the new floor" "$(stamp "$dir")" \
  '{"loom_version":"1.0.1","requires_daemon":"1.0.1"}'

echo
if [ "$failed" -gt 0 ]; then
  echo -e "${RED}$failed test(s) failed, $passed passed${NC}"
  exit 1
fi
echo -e "${GREEN}All $passed tests passed${NC}"
