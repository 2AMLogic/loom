#!/usr/bin/env bash
# ci-partition-integration-tests.sh — deterministically partition Cargo
# integration test targets (`kind` contains `"test"`) into N disjoint slices
# so each `Rust Integration Tests (k/N)` CI leg compiles and runs only its
# 1/N slice of integration test binaries instead of compiling all ~184 binaries
# on every shard.
#
# Usage: scripts/ci-partition-integration-tests.sh <partition> <total>
# Outputs `--test` and `<target-name>` on alternating lines on stdout.
# Callers should capture into a variable first so `set -e` observes non-zero
# exits (unlike process substitution `< <(...)`, which discards exit status):
#   raw_args="$(scripts/ci-partition-integration-tests.sh "$k" "$n")"
#   [[ -n "$raw_args" ]]
#   mapfile -t test_args <<<"$raw_args"
#
# Contract:
#   - Enumerates every workspace target with `"test"` in `kind` and
#     `test != false` via `cargo metadata --format-version 1 --no-deps`.
#   - Fails closed if two workspace packages share an integration test target
#     name (so `--test <name>` is never ambiguous).
#   - Sorts target names lexicographically and assigns 0-based index `i` to
#     partition `(i % total) + 1`, so the union across 1..=total is guaranteed
#     to equal the exact full target set with zero omissions and zero duplicates.
set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "usage: $0 <partition 1..N> <total N>=1>" >&2
  exit 2
fi

partition="$1"
total="$2"
if ! [[ "$partition" =~ ^[1-9][0-9]*$ && "$total" =~ ^[1-9][0-9]*$ ]] || (( partition > total )); then
  echo "ci-partition-integration-tests: invalid partition ${partition}/${total}" >&2
  exit 2
fi

meta="$(cargo metadata --format-version 1 --no-deps)"

dup_count="$(jq -r '
  [ .packages[].targets[]
    | select((.kind | index("test")) != null and (.test // true))
    | .name ]
  | length - (unique | length)
' <<<"$meta")"
if [[ "$dup_count" != "0" ]]; then
  echo "ci-partition-integration-tests: duplicate integration test target name across workspace packages" >&2
  exit 1
fi

targets="$(jq -r '
  [ .packages[].targets[]
    | select((.kind | index("test")) != null and (.test // true))
    | .name ]
  | sort | .[]
' <<<"$meta")"

if [[ -z "$targets" ]]; then
  echo "ci-partition-integration-tests: no integration test targets found in workspace" >&2
  exit 1
fi

jq -R -s -r --argjson p "$partition" --argjson n "$total" '
  split("\n") | map(select(length > 0))
  | to_entries[]
  | select((.key % $n) + 1 == $p)
  | "--test\n" + .value
' <<<"$targets"
