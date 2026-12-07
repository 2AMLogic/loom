#!/usr/bin/env bash
# run-guard-corpus.sh — drive a guard over the parity corpus (#17177, #17181).
#
# The Rust guard replaces guard-destructive-generic.sh only when it matches, or
# is stricter than, the expected verdict on every corpus case. This runner is
# the measuring stick: it takes the guard as a COMMAND, so the same corpus runs
# against the bash guard today and the Rust guard later
# (`--guard 'loom-daemon guard'`). Format: tests/hooks/lib/guard-corpus.sh.
#
# Usage:
#   tests/hooks/run-guard-corpus.sh [--guard CMD] [--corpus TSV] [--jobs N]
#        [--quiet] [--stricter-ok] [--area AREA] [--source SRC] [--check]
#
#   --guard CMD     shell command run once per case with the hook JSON on stdin
#                   (default: bash <repo>/defaults/hooks/guard-destructive-generic.sh)
#   --corpus TSV    corpus file (default: tests/hooks/fixtures/guard-engine-compat-corpus.tsv)
#   --jobs N        parallel workers (default 8)
#   --quiet         print only cases that are not a plain pass
#   --stricter-ok   a verdict stricter than expected (deny > ask > allow) passes;
#                   the switch-over criterion for the Rust guard
#   --area / --source  run only rows whose area / source equals the value
#   --skip-suite-rows  skip rows harvested from a test suite (source *.sh):
#                   those verdicts are already asserted by the suites in CI
#   --results FILE  also write one "<RESULT>\t<raw corpus row>" line per case
#   --check         validate the corpus (columns, verdicts, tokens, no raw
#                   catastrophic phrase) and exit without running a guard
#
# Per-case RESULT: pass | stricter | FAIL | known-bug (status=open-bug, still
# wrong) | fixed (status=open-bug, now right: promote the row to ok) |
# pending (status=pending-verdict, never judged) | error (the guard crashed).
#
# Exit codes: 0 no FAIL/error on an ok row; 1 at least one; 2 usage error or
# invalid corpus.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$HERE/../.." && pwd)"
# shellcheck source=lib/guard-corpus.sh
. "$HERE/lib/guard-corpus.sh"
# Row fields, assigned by gc_parse_line.
# shellcheck disable=SC2034  # note: parsed, not reported
expect="" area="" cmd="" mounts="" cwd="" envs="" status="" source="" note="" config=""

# --- worker mode: verdict for each row file given --------------------------
if [[ "${1:-}" == --_worker ]]; then
    shift
    gc_hermetic_env
    for f in "$@"; do
        gc_parse_line "$(cat "$f")"
        if [[ -n "${config:-}" ]]; then
            gc_use_fixture "$GC_WORK/fix-$(printf '%s' "$config" | cksum | cut -d' ' -f1)"
        else
            gc_use_fixture "$GC_WORK/fix-default"
        fi
        printf '%s\t%s\n' "${f##*/}" "$(gc_verdict "$GC_GUARD" "$cmd" "${mounts:-}" "${cwd:-}" "${envs:-}")"
    done
    exit 0
fi

GUARD="bash $REPO_ROOT/defaults/hooks/guard-destructive-generic.sh"
CORPUS="$HERE/fixtures/guard-engine-compat-corpus.tsv"
JOBS=8 QUIET=0 STRICTER=0 CHECK=0 ONLY_AREA="" ONLY_SOURCE="" RESULTS="" SKIP_SUITE=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --guard) GUARD="${2:-}"; shift 2 ;;
        --corpus) CORPUS="${2:-}"; shift 2 ;;
        --jobs) JOBS="${2:-8}"; shift 2 ;;
        --quiet) QUIET=1; shift ;;
        --stricter-ok) STRICTER=1; shift ;;
        --area) ONLY_AREA="${2:-}"; shift 2 ;;
        --source) ONLY_SOURCE="${2:-}"; shift 2 ;;
        --check) CHECK=1; shift ;;
        --skip-suite-rows) SKIP_SUITE=1; shift ;;
        --results) RESULTS="${2:-}"; shift 2 ;;
        -h|--help) sed -n '2,/^set -uo/p' "${BASH_SOURCE[0]}" | sed '$d'; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done
command -v jq >/dev/null 2>&1 || { echo "jq is required" >&2; exit 2; }
[[ -r "$CORPUS" ]] || { echo "corpus not readable: $CORPUS" >&2; exit 2; }
[[ -n "$GUARD" ]] || { echo "--guard needs a command" >&2; exit 2; }

if ! problems="$(gc_validate_file "$CORPUS")"; then
    echo "$problems" >&2
    echo "corpus invalid: $CORPUS" >&2
    exit 2
fi
if [[ "$CHECK" -eq 1 ]]; then
    echo "corpus ok: $CORPUS ($problems)"
    exit 0
fi

GC_WORK="$(gc_fixture_root)"
trap 'rm -rf "$GC_WORK"' EXIT
export GC_WORK GC_GUARD="$GUARD"
mkdir -p "$GC_WORK/rows"
gc_build_fixture "$GC_WORK/fix-default"

n=0
while IFS= read -r line || [[ -n "$line" ]]; do
    [[ -z "${line// }" || "$line" == \#* ]] && continue
    gc_parse_line "$line"
    [[ -n "$ONLY_AREA" && "$area" != "$ONLY_AREA" ]] && continue
    [[ -n "$ONLY_SOURCE" && "${source:-}" != "$ONLY_SOURCE" ]] && continue
    [[ "$SKIP_SUITE" -eq 1 && "${source:-}" == *.sh ]] && continue
    n=$((n + 1))
    printf '%s\n' "$line" >"$GC_WORK/rows/$(printf '%05d' "$n")"
    if [[ -n "${config:-}" ]]; then
        fx="$GC_WORK/fix-$(printf '%s' "$config" | cksum | cut -d' ' -f1)"
        [[ -d "$fx" ]] || gc_build_fixture "$fx" "$config"
    fi
done <"$CORPUS"
[[ "$n" -gt 0 ]] || { echo "no rows selected" >&2; exit 2; }

(cd "$GC_WORK/rows" && ls) | sed "s|^|$GC_WORK/rows/|" \
    | xargs -n 25 -P "$JOBS" bash "${BASH_SOURCE[0]}" --_worker >"$GC_WORK/verdicts"

echo "# guard : $GUARD"
echo "# corpus: $CORPUS"
printf '%-10s %-6s %-6s %-18s %-10s %-14s %s\n' RESULT EXPECT GOT AREA SOURCE CWD COMMAND

areas=""
bump() { # <area> <field>
    local v="GC_T_$(printf '%s' "$1" | tr -c 'A-Za-z0-9' '_')_$2"
    eval "$v=\$(( \${$v:-0} + 1 ))"
}
fails=0
[[ -z "$RESULTS" ]] || : >"$RESULTS"
sort "$GC_WORK/verdicts" >"$GC_WORK/verdicts.sorted"
while IFS=$'\t' read -r id got; do
    gc_parse_line "$(cat "$GC_WORK/rows/$id")"
    status="${status:-ok}"
    if [[ "$expect" == any ]]; then res=pass
    elif [[ "$status" == pending-verdict ]]; then res=pending
    elif [[ "$got" == "$expect" ]]; then
        if [[ "$status" == open-bug ]]; then res=fixed; else res=pass; fi
    elif [[ "$STRICTER" -eq 1 && "$(gc_rank "$got")" -gt "$(gc_rank "$expect")" ]]; then
        if [[ "$status" == open-bug ]]; then res=fixed; else res=stricter; fi
    # A crash is an error whatever the row's status: a known-bug row must not
    # hide a guard that no longer runs.
    elif [[ "$got" == error ]]; then res=error
    elif [[ "$status" == open-bug ]]; then res=known-bug
    else res=FAIL
    fi
    case "$res" in FAIL|error) fails=$((fails + 1)) ;; esac
    [[ -z "$RESULTS" ]] || printf '%s\t%s\n' "$res" "$(cat "$GC_WORK/rows/$id")" >>"$RESULTS"
    _gc_in "$area" "$areas" || areas="$areas $area"
    bump "$area" rows; bump "$area" "$(printf '%s' "$res" | tr 'A-Z-' 'a-z_')"
    if [[ "$QUIET" -eq 0 || "$res" != pass ]]; then
        printf '%-10s %-6s %-6s %-18s %-10s %-14s %s\n' "$res" "$expect" "$got" "$area" \
            "${source:--}" "${cwd:-plain}${mounts:+/$mounts}" "$cmd"
    fi
done <"$GC_WORK/verdicts.sorted"

echo "#"
printf '# %-20s %5s %5s %8s %5s %9s %5s %7s %5s\n' AREA rows pass stricter FAIL known-bug fixed pending error
for a in $areas; do
    k="$(printf '%s' "$a" | tr -c 'A-Za-z0-9' '_')"
    line=""
    for fld in rows pass stricter fail known_bug fixed pending error; do
        eval "v=\${GC_T_${k}_${fld}:-0}"
        line="$line $v"
    done
    # shellcheck disable=SC2086
    printf '# %-20s %5s %5s %8s %5s %9s %5s %7s %5s\n' "$a" $line
done
echo "# total rows=$n FAIL+error=$fails"
[[ "$fails" -eq 0 ]]
