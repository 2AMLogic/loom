#!/usr/bin/env bash
# compare-guard-engines.sh — run one command corpus through two generic-guard
# engines and report where their verdicts differ (#8570, loom-guard extraction).
#
# Engine A ("vendored") is Loom's defaults/hooks/guard-destructive-generic.sh.
# Engine B ("canonical") is the Repo Skills guard (hooks/repo/guard-destructive.sh
# in rjwalters/repo, or an installed .claude/skills/repo/hooks/ copy).
#
# This is a COMPARISON TOOL, not a CI suite: it is deliberately not a `test-*.sh`
# and not in ci-wired.txt. CI has no Repo Skills checkout, and a tool that
# "passed" without its second engine would be exactly the skipped-comparison
# false green the design forbids. Instead the missing engine is a distinct exit.
#
# Usage:
#   tests/hooks/compare-guard-engines.sh [--canonical <path>] [--corpus <tsv>] [--quiet]
#
# The canonical guard path comes from --canonical, else $LOOM_GUARD_CANONICAL. It
# is never guessed, so the receipt always names exactly what was compared.
#
# Exit codes:
#   0 - every row: both engines gave the expected verdict (or agreed, if `any`)
#   1 - at least one gap or divergence (see the per-row STATUS column)
#   2 - usage error / missing prerequisite (jq, vendored guard, corpus)
#   3 - INCOMPLETE: the canonical guard was not supplied/readable. The vendored
#       column is still reported against `expect`, but nothing is compared and
#       this is NOT a pass.
#
# STATUS values: ok | vendored-gap | canonical-gap | both-gap | diverge (expect=any)
#                | incomplete (canonical not measured)
# Classifying a flagged row (protection gap / false-positive fix / reason-text
# difference / product-specific) is a human step recorded in
# docs/design/loom-guard-extraction.md; this tool only supplies the evidence.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$HERE/../.." && pwd)"
VENDORED="${LOOM_GUARD_OVERRIDE:-$REPO_ROOT/defaults/hooks/guard-destructive-generic.sh}"
CANONICAL="${LOOM_GUARD_CANONICAL:-}"
CORPUS="$HERE/fixtures/guard-engine-compat-corpus.tsv"
QUIET=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --canonical) CANONICAL="${2:-}"; shift 2 ;;
        --corpus)    CORPUS="${2:-}"; shift 2 ;;
        --quiet)     QUIET=1; shift ;;
        -h|--help)   sed -n '2,/^set -uo/p' "${BASH_SOURCE[0]}" | sed '$d'; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done

command -v jq >/dev/null 2>&1 || { echo "jq is required" >&2; exit 2; }
[[ -r "$VENDORED" ]] || { echo "vendored guard not readable: $VENDORED" >&2; exit 2; }
[[ -r "$CORPUS" ]] || { echo "corpus not readable: $CORPUS" >&2; exit 2; }

# Corpus format, fixture tree and the verdict probe are shared with
# run-guard-corpus.sh (#17181): tests/hooks/lib/guard-corpus.sh.
# shellcheck source=lib/guard-corpus.sh
. "$HERE/lib/guard-corpus.sh"
# Row fields, assigned by gc_parse_line.
# shellcheck disable=SC2034  # note: parsed, not reported
expect="" area="" cmd="" mounts="" cwd="" envs="" status="" source="" note="" config=""
if ! problems="$(gc_validate_file "$CORPUS")"; then
    echo "$problems" >&2; echo "corpus invalid: $CORPUS" >&2; exit 2
fi
# Hermetic env: ambient guard overrides must not skew either engine.
gc_hermetic_env

WORK="$(gc_fixture_root)"
trap 'rm -rf "$WORK"' EXIT
gc_build_fixture "$WORK/fix-default"
fixture_for() { # <config-json> — builds a per-config fixture once, then uses it
    local fx="$WORK/fix-default"
    if [[ -n "$1" ]]; then
        fx="$WORK/fix-$(printf '%s' "$1" | cksum | cut -d' ' -f1)"
        [[ -d "$fx" ]] || gc_build_fixture "$fx" "$1"
    fi
    gc_use_fixture "$fx"
}

verdict() { # <guard> — for the row parsed into the caller's variables
    gc_verdict "bash $(printf '%q' "$1")" "$cmd" "$mounts" "$cwd" "$envs"
}

sha() { sha256sum "$1" | cut -c1-12; }
gitrev() { git -C "$(dirname "$1")" rev-parse --short=12 HEAD 2>/dev/null || echo "not-in-git"; }

INCOMPLETE=0
why=""
if [[ -z "$CANONICAL" ]]; then
    INCOMPLETE=1; why="no canonical guard supplied (--canonical / LOOM_GUARD_CANONICAL)"
elif [[ ! -r "$CANONICAL" ]]; then
    INCOMPLETE=1; why="canonical guard not readable: $CANONICAL"
fi

echo "# receipt"
echo "vendored : $VENDORED sha256=$(sha "$VENDORED") repo-head=$(gitrev "$VENDORED")"
if [[ "$INCOMPLETE" -eq 0 ]]; then
    echo "canonical: $CANONICAL sha256=$(sha "$CANONICAL") repo-head=$(gitrev "$CANONICAL")"
else
    echo "canonical: NOT MEASURED ($why)"
fi
echo "corpus   : $CORPUS"
printf '%-13s %-7s %-12s %-12s %s\n' STATUS EXPECT VENDORED CANONICAL "AREA | COMMAND"

bad=0; n=0
while IFS= read -r line || [[ -n "$line" ]]; do
    [[ -z "${line// }" || "$line" == \#* ]] && continue
    gc_parse_line "$line"
    # pending-verdict rows have no settled expectation: compare engines only.
    [[ "$status" == pending-verdict ]] && expect=any
    fixture_for "$config"
    n=$((n + 1))
    v="$(verdict "$VENDORED")"
    if [[ "$INCOMPLETE" -eq 1 ]]; then
        c="not-measured"
    else
        c="$(verdict "$CANONICAL")"
    fi
    if [[ "$expect" == any ]]; then
        if [[ "$INCOMPLETE" -eq 1 ]]; then status="incomplete"
        elif [[ "$v" == "$c" ]]; then status="ok"; else status="diverge"; fi
    else
        vok=0; cok=0
        [[ "$v" == "$expect" ]] && vok=1
        [[ "$c" == "$expect" ]] && cok=1
        if [[ "$INCOMPLETE" -eq 1 ]]; then
            if [[ "$vok" -eq 1 ]]; then status="incomplete"; else status="vendored-gap"; fi
        elif [[ "$vok" -eq 1 && "$cok" -eq 1 ]]; then status="ok"
        elif [[ "$vok" -eq 0 && "$cok" -eq 1 ]]; then status="vendored-gap"
        elif [[ "$vok" -eq 1 && "$cok" -eq 0 ]]; then status="canonical-gap"
        else status="both-gap"; fi
    fi
    [[ "$status" == ok ]] || bad=$((bad + 1))
    if [[ "$QUIET" -eq 0 || "$status" != ok ]]; then
        printf '%-13s %-7s %-12s %-12s %s | %s\n' "$status" "$expect" "$v" "$c" "$area" "$cmd"
    fi
done <"$CORPUS"

echo "# rows=$n flagged=$bad"
if [[ "$INCOMPLETE" -eq 1 ]]; then
    echo "# INCOMPLETE EVIDENCE: canonical engine not measured — this is not a pass." >&2
    exit 3
fi
if [[ "$bad" -eq 0 ]]; then exit 0; else exit 1; fi
