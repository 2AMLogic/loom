#!/usr/bin/env bash
# Exercise the upgrade from the last release with its own probe list (#17473).
# The Lint job has the release history needed for this copy-mode upgrade.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
repo="$scratch/consumer"
mkdir -p "$repo/.loom" "$repo/.claude/skills/repo/hooks" "$scratch/home"
git -C "$repo" init -q
git -C "$repo" -c user.name=fixture -c user.email=fixture@example.test commit -q --allow-empty -m install
git -C "$root" archive v0.20.146 defaults/scripts/resync-installed.sh defaults/scripts/lib \
    defaults/hooks/guard-destructive{,-generic}.sh | tar -x -C "$repo/.loom" --strip-components=1

cd "$repo"
mkdir -p defaults/hooks defaults/scripts
cp "$root"/defaults/hooks/guard-destructive{,-generic}.sh defaults/hooks/
cp "$root/defaults/scripts/resync-installed.sh" defaults/scripts/

# A compatible canonical guard gives an explicit decision on a harmless probe.
# shellcheck source=../../defaults/scripts/lib/guard-probes.sh
source "$root/defaults/scripts/lib/guard-probes.sh" || exit 1
_guard_dispatcher_matches_probes "$root/defaults/hooks/guard-destructive.sh" || {
    echo "Dispatcher fixture does not match the shared probe definition" >&2
    exit 1
}
printf '%s\n' '{"tool_name":"Bash","tool_input":{"command":"pwd"}}' > request.json
printf '%s\n' '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow"}}' > expected.json
{
    printf '# %s\n' "${LOOM_CANONICAL_GUARD_MARKERS[@]}"
    echo 'cat expected.json'
} > .claude/skills/repo/hooks/guard-destructive.sh

# Observe the installed dispatcher immediately after its atomic rename, while
# the old resync is still in its hooks loop. Only that rename triggers a probe.
fixture_env=(env -i HOME="$scratch/home" PATH="$PATH" LOOM_PROJECT_ROOT="$repo" LOOM_GUARD_ENGINE=bash)
"${fixture_env[@]}" bash <<'SH'
mv() {
    command mv "$@" || return 1
    [[ "${!#}" == "$LOOM_PROJECT_ROOT/.loom/hooks/guard-destructive.sh" ]] || return 0
    cmp defaults/hooks/guard-destructive.sh .loom/hooks/guard-destructive.sh || return 1
    [[ ! -e .loom/hooks/guard-destructive-generic.sh ]] || return 1
    bash .loom/hooks/guard-destructive.sh < request.json > during.json
}
export -f mv
exec bash .loom/scripts/resync-installed.sh
SH
cmp expected.json during.json
cmp defaults/hooks/guard-destructive.sh .loom/hooks/guard-destructive.sh
[[ ! -e .loom/hooks/guard-destructive-generic.sh ]]
"${fixture_env[@]}" bash .loom/hooks/guard-destructive.sh < request.json > after.json
cmp expected.json after.json
echo 'The canonical guard decided once at dispatcher replacement and once after resync completed.'
