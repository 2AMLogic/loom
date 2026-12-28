#!/usr/bin/env bash
# Cross-tool guard test (#13269): the Champion's pin/facts writes and the merge
# handoff's shell steps must pass BOTH Loom's hooks and the Repo Skills guard.
#
# Why: the fleet runs Loom's guards and Repo Skills' canonical
# guard-destructive.sh together, but each tool only tested against its own. #13181
# passed Loom's tests and was still refused by Repo Skills' guard on 53 repos
# (#13200); loom-ui merged nothing for ~3 days. This suite replays the Champion's
# real commands, as PreToolUse JSON, through every hook with a Loom-managed
# worktree present, and fails on any deny/ask from either tool.
#
# The replayed command strings are not hand-copied in isolation: each template is
# asserted to still appear verbatim in the Champion docs, so a doc change that
# moves the write cannot leave this test stale.
#
# The Repo Skills guard comes from $LOOM_GUARD_CANONICAL (same contract as
# compare-guard-engines.sh). When it is absent the Loom half still runs, but the
# suite exits 3 — INCOMPLETE, not a pass. CI fetches a pinned, sha256-checked
# copy (see the "Fetch pinned Repo Skills guard" step in ci.yml).
#
# Usage: LOOM_GUARD_CANONICAL=<path> ./tests/hooks/test-guard-cross-tool-champion.sh
#
# Exit: 0 all pass; 1 a replayed command was denied/asked or a template drifted;
#       3 INCOMPLETE (canonical guard not supplied/readable).

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

CANONICAL="${LOOM_GUARD_CANONICAL:-}"
HOOKS="$REPO_ROOT/defaults/hooks"
DOC_MERGE="$REPO_ROOT/defaults/.claude/commands/loom/champion-pr-merge.md"
DOC_TARGETED="$REPO_ROOT/defaults/.claude/commands/loom/champion-targeted.md"

INCOMPLETE=0
if [[ -z "$CANONICAL" ]]; then
    INCOMPLETE=1; WHY="no canonical guard supplied (LOOM_GUARD_CANONICAL)"
elif [[ ! -r "$CANONICAL" ]]; then
    INCOMPLETE=1; WHY="canonical guard not readable: $CANONICAL"
fi

# Templates, exactly as written in the docs ("<number>" and "N" are the docs'
# placeholders for the PR number). Each line is one shell command.
TEMPLATES="$(mktemp)"
cat >"$TEMPLATES" <<'T'
CHAMPION_KEY=$(git rev-parse --path-format=absolute --git-common-dir | { sha256sum 2>/dev/null || shasum -a 256; } | cut -c1-12)
CHAMPION_GIT_DIR=$(git rev-parse --path-format=absolute --git-common-dir) && [ -n "$CHAMPION_GIT_DIR" ] || exit 1
CHAMPION_KEY=$(printf '%s\n' "$CHAMPION_GIT_DIR" | { sha256sum 2>/dev/null || shasum -a 256; } | cut -c1-12); [ -n "$CHAMPION_KEY" ] || exit 1
CHAMPION_GIT_DIR=$(git rev-parse --path-format=absolute --git-common-dir) || CHAMPION_GIT_DIR=
mkdir -p -m 700 /tmp/loom-champion "/tmp/loom-champion/$CHAMPION_KEY" || exit 1
PR_FACTS="/tmp/loom-champion/$CHAMPION_KEY/facts-pr-<number>.json"
MERGEABLE=$(jq -r '.mergeable' "/tmp/loom-champion/$CHAMPION_KEY/facts-pr-<number>.json")
if [ -e "/tmp/loom-champion/$CHAMPION_KEY/pin-pr-N" ] || [ -L "/tmp/loom-champion/$CHAMPION_KEY/pin-pr-N" ]; then rm -- "/tmp/loom-champion/$CHAMPION_KEY/pin-pr-N" || exit 1; fi
printf '%s %s\n' "$EVALUATED_SHA" "$PPID" > "/tmp/loom-champion/$CHAMPION_KEY/pin-pr-N" || exit 1
PF="/tmp/loom-champion/$CHAMPION_KEY/pin-pr-$PR_NUMBER"; PIN=; PIN_PID=; { read -r PIN PIN_PID < "$PF"; } 2>/dev/null
{ [ -n "$(find "$PF" -mmin -60)" ] || { [ "${PIN_PID:-0}" -gt 1 ] && kill -0 "$PIN_PID" && [ -n "$(find "$PF" -mmin -1440)" ]; } || PIN=; } 2>/dev/null
T

# Replay the directory setup, cleanup and conditional write together as in Step 1.
PIN_BLOCK=$(awk '/^   CHAMPION_GIT_DIR=/{on=1} on{sub(/^   /,""); print} on && /^echo "EVALUATED_SHA=/{exit}' "$DOC_TARGETED")
[[ "$PIN_BLOCK" == *'echo "EVALUATED_SHA=${EVALUATED_SHA:-none}"' ]] || { echo "FAIL: could not extract pin setup"; exit 1; }

# Replay the full facts operation directly from the doc, including its
# cleanup and write pipeline, in the same shell as its documented callers.
FACTS_BLOCK=$(awk '/^### 0\. PR facts:/{on=1} on&&/^```bash$/{inb=1;next} inb&&/^```$/{exit} inb{print}' "$DOC_MERGE")
[[ "$FACTS_BLOCK" == *$'\nread_pr_facts' ]] || { echo "FAIL: could not extract PR facts operation"; exit 1; }

NUM=4242
expand() { # <template> -> command with the docs' placeholders replaced by digits
    local c="$1"
    c="${c//<number>/$NUM}"
    c="${c//pin-pr-N/pin-pr-$NUM}"
    printf '%s' "$c"
}

# --- 1. Drift: every template still appears verbatim in the Champion docs ----
echo -e "${YELLOW}--- Template drift: replayed commands still appear in the Champion docs ---${NC}"
while IFS= read -r tpl; do
    [[ -z "$tpl" ]] && continue
    TOTAL=$((TOTAL + 1))
    if grep -qF -- "$tpl" "$DOC_MERGE" "$DOC_TARGETED"; then
        PASS=$((PASS + 1)); echo -e "${GREEN}PASS${NC}: in docs: ${tpl:0:100}"
    else
        FAIL=$((FAIL + 1)); echo -e "${RED}FAIL${NC}: template no longer in champion-pr-merge.md / champion-targeted.md: $tpl"
    fi
done <"$TEMPLATES"

# --- 2. Replay through every hook --------------------------------------------
# Fixture: a main checkout with a real linked, .loom-managed worktree — the
# state in which a worktree-write-confining guard is armed.
REPO="$(make_wt_repo_linked)"
cleanup_cross_tool() {
    rm -rf "$REPO" "$TEMPLATES"
    # This EXIT trap replaces the harness's; keep its abort report (#14020).
    _guard_harness_on_exit "$1" "$2"
}
trap 'cleanup_cross_tool "$?" "$BASH_COMMAND"' EXIT

# Print the permission decision (allow/ask/deny) a hook gives a Bash command.
decision() { # <hook> <command> <cwd>
    local out
    out="$(make_input "$2" "$3" | bash "$1" 2>/dev/null)" || true
    if [[ -z "$out" ]]; then echo allow; return; fi
    printf '%s' "$out" | jq -r '.hookSpecificOutput.permissionDecision // "allow"' 2>/dev/null || echo allow
}

replay() { # <label> <hook> <command> <cwd>
    local label="$1" hook="$2" cmd="$3" cwd="$4" d
    TOTAL=$((TOTAL + 1))
    d="$(decision "$hook" "$cmd" "$cwd")"
    if [[ "$d" == allow ]]; then
        PASS=$((PASS + 1)); echo -e "${GREEN}PASS${NC}: [$label] allow: ${cmd:0:90}"
    else
        FAIL=$((FAIL + 1)); echo -e "${RED}FAIL${NC}: [$label] $d: $cmd"
    fi
}

echo -e "${YELLOW}--- Replay through Loom's hooks and the Repo Skills guard (cwd: main checkout and worktree) ---${NC}"
COMMANDS="$(mktemp)"
{
  while IFS= read -r tpl; do
    [[ -z "$tpl" ]] && continue
    expand "$tpl"
    printf '\0'
  done <"$TEMPLATES"
  expand "$PIN_BLOCK"
  printf '\0'
  expand "$FACTS_BLOCK"
  printf '\0'
  expand "$FACTS_BLOCK || exit 1"
  printf '\0'
  expand "for number in $NUM; do
$FACTS_BLOCK || continue
done"
  printf '\0'
} >"$COMMANDS"

for cwd in "$REPO" "$REPO/.loom/worktrees/issue-1"; do
    where="main"; [[ "$cwd" != "$REPO" ]] && where="worktree"
    while IFS= read -r -d '' cmd; do
        for hook in guard-worktree-paths.sh guard-destructive-generic.sh guard-destructive.sh; do
            replay "loom:$hook@$where" "$HOOKS/$hook" "$cmd" "$cwd"
        done
        if [[ "$INCOMPLETE" -eq 0 ]]; then
            replay "repo-skills@$where" "$CANONICAL" "$cmd" "$cwd"
        fi
    done <"$COMMANDS"
done
rm -f "$COMMANDS"

if [[ "$INCOMPLETE" -eq 1 ]]; then
    echo -e "${RED}INCOMPLETE${NC}: Repo Skills guard not measured ($WHY) — this is not a pass." >&2
    echo "  Total: $TOTAL  Passed: $PASS  Failed: $FAIL (Loom half only)"
    _GUARD_HARNESS_FINISHED=1   # deliberate non-zero exit, not an abort (#14020)
    [[ "$FAIL" -gt 0 ]] && exit 1
    exit 3
fi
print_summary
