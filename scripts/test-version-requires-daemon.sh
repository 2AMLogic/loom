#!/usr/bin/env bash
# A version bump must preserve the source floor and all other bytes outside
# the version sites (#17974). Run with a checkout of 2AMLogic/2am as the
# optional argument to exercise its real publisher with an in-memory provider.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VERSION_SH="$REPO_ROOT/scripts/version.sh"

if [ "$#" -gt 1 ]; then
  echo "Usage: $0 [path-to-2am-checkout]" >&2
  exit 2
fi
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

# make_repo <install-metadata-json-or-empty>
make_repo() {
  local metadata="$1" dir="$SCRATCH/repo"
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
  printf 'pub const REQUIRES_DAEMON: &str = "1.0.1";\n' > "$dir/loom-daemon/src/install_compat.rs"
  if [ -n "$metadata" ]; then
    printf '%s\n' "$metadata" > "$dir/.loom/install-metadata.json"
  fi
  echo "$dir"
}

bump() {
  (
    cd "$1"
    PATH="$STUB_BIN:$PATH" bash scripts/version.sh bump patch
    bash scripts/version.sh check
  )
}

# Exercise the provisional floor from the review. The publisher accepts a
# bump over this parent only if the floor stays at the parent's value.
stamp='{"loom_version":"1.0.0", "requires_daemon":"0.20.189", "install_date":"2026-04-21"}'
dir="$(make_repo "$stamp")"
cp -R "$dir" "$SCRATCH/parent"
bump "$dir"
cmp "$dir/.loom/install-metadata.json" <(printf '%s\n' "${stamp/1.0.0/1.0.1}")

if [ "$#" -eq 1 ]; then
  publisher="$1/infra/cloudflare/github-write/src/publish/version-bump.js"
  node --input-type=module - "$publisher" "$SCRATCH/parent" "$dir" <<'JS'
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [publisher, before, after] = process.argv.slice(2);
const { validateRequest, publishVersionBump } = await import(pathToFileURL(resolve(publisher)));
const parent = "a".repeat(40);
const sha = "b".repeat(40);
const provider = {
  head: parent,
  getRef: () => provider.head,
  readFile: (_, path) => readFileSync(resolve(before, path)),
  createCommit: () => ({ sha }),
  updateRef: (_, next) => { provider.head = next; },
};
const paths = [
  "VERSION", "package.json", "mcp-loom/package.json", "mcp-loom/package-lock.json",
  "Cargo.toml", "Cargo.lock", ".loom/install-metadata.json",
];
const files = paths.map(path => ({
  path, content_b64: readFileSync(resolve(after, path)).toString("base64"),
}));
const request = { parent, version: "1.0.1", message: "chore: bump version to 1.0.1", files };
const checked = validateRequest(Buffer.from(JSON.stringify(request)));
await publishVersionBump(provider, checked);
assert.equal(provider.head, sha);
console.log("Publisher accepted the version-only bump");
JS
fi

# A floor already raised by a PR, a higher floor, and a legacy stamp must
# also survive a bump byte for byte outside loom_version.
for stamp in \
  '{"requires_daemon": "1.0.1", "loom_version": "1.0.0"}' \
  '{"loom_version": "1.0.0", "requires_daemon": "1.0.2"}' \
  '{"loom_version": "1.0.0"}'; do
  dir="$(make_repo "$stamp")"
  bump "$dir"
  cmp "$dir/.loom/install-metadata.json" <(printf '%s\n' "${stamp/1.0.0/1.0.1}")
done

dir="$(make_repo "")"
bump "$dir"
test ! -e "$dir/.loom/install-metadata.json"
echo "Version bump preserved the source floor"
