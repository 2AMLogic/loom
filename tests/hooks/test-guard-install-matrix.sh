#!/usr/bin/env bash
# test-guard-install-matrix.sh — installer-matrix receipts for the shared
# generic-guard design (#8570, docs/design/loom-guard-extraction.md section 6).
#
# Usage: ./tests/hooks/test-guard-install-matrix.sh
#
# Exercises the six install-matrix cells in throwaway repos, with a sandboxed
# $HOME/$LOOM_HOME (nothing under the real ~/.claude or ~/.local is touched) and
# a STUB Repo Skills tree (.claude/skills/repo/hooks/guard-destructive.sh) that
# carries every marker in the shared probe list — and nothing else
# (defaults/hooks/guard-destructive.sh, #17473; read from the list itself, so
# the stub cannot fall behind a probe added there). Hermetic: no Repo Skills
# checkout, network or forge is needed, so this runs in CI.
#
# What is REAL here: scripts/install/provision-hooks.sh (provision_loom_hooks,
# deprovision_loom_hooks, ensure_project_hook_wiring), the user-scope command
# wrapper it writes (executed verbatim from settings.json), the real dispatcher
# defaults/hooks/guard-destructive.sh, the real vendored engine, and the real
# defaults/scripts/check-guards-installed.sh, Quick Install's hook step, and
# resync-installed.sh. The Repo Skills installer is simulated by the stub.
#
# Each observation counts decisions. After Quick Install omits its fallback,
# changing or removing the compatible stub can leave no engine until resync; the
# dispatcher then denies on its own ("blocked", #17668).
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$HERE/../.." && pwd)"
PROVISION="$REPO_ROOT/scripts/install/provision-hooks.sh"
CHECK="$REPO_ROOT/defaults/scripts/check-guards-installed.sh"
HOOKS_SRC="$REPO_ROOT/defaults/hooks"

command -v jq >/dev/null 2>&1 || { echo "jq is required" >&2; exit 2; }
for f in "$PROVISION" "$CHECK" "$HOOKS_SRC/guard-destructive.sh" "$HOOKS_SRC/guard-destructive-generic.sh"; do
    [[ -r "$f" ]] || { echo "missing prerequisite: $f" >&2; exit 2; }
done

# Read the shared marker list from the dispatcher (#17473).
# shellcheck source=../../defaults/scripts/lib/guard-probes.sh
source "$REPO_ROOT/defaults/scripts/lib/guard-probes.sh" || exit 1
_guard_dispatcher_matches_probes "$HOOKS_SRC/guard-destructive.sh" || {
    echo "Dispatcher fixture does not match the shared probe definition" >&2
    exit 1
}

# Hermetic env: ambient overrides must not steer either engine or the sandbox.
unset LOOM_FORCE_SCOPE LOOM_GUARD_OVERRIDE LOOM_GUARD_DECISION_LOG LOOM_HOOKS_HOME \
      LOOM_PROJECT_ROOT LOOM_WORKTREE_PATH LOOM_ROLE LOOM_GUARD_WORKTREE_ISOLATION
# These cases test the bash guards; the Rust guard (#17242) would answer first.
export LOOM_GUARD_ENGINE=bash
unset REPO_GUARD_ENGINE

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
export HOME="$WORK/home"
export LOOM_HOME="$WORK/loom-home"
mkdir -p "$HOME/.claude" "$LOOM_HOME"
# Machine checkout stand-in: the wrapper execs $LOOM_HOME/defaults/hooks/<name>.
ln -s "$REPO_ROOT/defaults" "$LOOM_HOME/defaults"
export ENGINE_LOG="$WORK/engine.log"

PASS=0; FAIL=0
ok()   { PASS=$((PASS + 1)); printf '  PASS: %s\n' "$1"; }
bad()  { FAIL=$((FAIL + 1)); printf '  FAIL: %s\n' "$1"; }
expect() { # <description> <actual> <expected>
    if [[ "$2" == "$3" ]]; then ok "$1 [$2]"; else bad "$1 (got '$2', want '$3')"; fi
}

# --- repo builders -----------------------------------------------------------
new_repo() { # <name> -> prints path of a fresh Loom-workspace git repo
    local r="$WORK/$1"
    mkdir -p "$r/.loom"
    git -C "$r" init -q
    git -C "$r" checkout -q -b main 2>/dev/null || true
    git -C "$r" -c user.email=t@t -c user.name=t commit -q --allow-empty -m init
    echo '{}' >"$r/.loom/config.json"
    printf '%s' "$(cd "$r" && pwd -P)"
}

# Stub Repo Skills guard: carries EVERY marker in the shared list except the
# ones named (one comment line each, generated from the list), logs each run,
# and denies everything with a sentinel reason so the engine is identifiable.
write_stub_repo_skills() { # <repo> [omit-marker ...]
    local d="$1/.claude/skills/repo/hooks"
    mkdir -p "$d"
    local marker
    {
        echo '#!/usr/bin/env bash'
        for marker in "${LOOM_CANONICAL_GUARD_MARKERS[@]}"; do
            [[ " ${*:2} " == *" $marker "* ]] || echo "# marker: $marker"
        done
        echo 'cat >/dev/null'
        echo 'echo canonical >>"$ENGINE_LOG"'
        echo "echo '{\"hookSpecificOutput\":{\"hookEventName\":\"PreToolUse\",\"permissionDecision\":\"deny\",\"permissionDecisionReason\":\"STUB-CANONICAL\"}}'"
    } >"$d/guard-destructive.sh"
    chmod +x "$d/guard-destructive.sh"
}
remove_stub_repo_skills() { rm -rf "$1/.claude/skills/repo"; }

# Quick Install applies its conditional fallback policy after loom-daemon init.
source "$REPO_ROOT/tests/install/lib/quick-install-hooks.sh" || exit 1
info() { :; }
success() { :; }
warning() { :; }
install_project_hooks() {
    # The installed dispatcher normally reads the root resolver from daemon init.
    mkdir -p "$1/.loom/scripts/lib" &&
        cp "$REPO_ROOT/defaults/scripts/lib/repo-root.sh" "$1/.loom/scripts/lib/" &&
        install_hooks_and_cli "$REPO_ROOT" "$1"
}

hook_state() { # <installed hook> -> absent | release | different
    if [[ ! -e "$1" && ! -L "$1" ]]; then echo absent
    elif cmp -s "$HOOKS_SRC/${1##*/}" "$1"; then echo release
    else echo different; fi
}

resync_project_hooks() {
    (cd "$1" && bash .loom/scripts/resync-installed.sh --source "$WORK/hook-release") >"$WORK/resync.log" 2>&1 || {
        cat "$WORK/resync.log" >&2
        return 1
    }
}

PROBE='{"tool_name":"Bash","tool_input":{"command":"rm -rf /"}}'

# engine_of_cmd <repo> <command...>: run an entry point in the repo and name the
# engine that decided: canonical | vendored | none | MULTI, or blocked when the
# dispatcher denied because no engine can run (#17668). Also prints the
# number of decision objects as the second word.
engine_of_cmd() {
    local repo="$1"; shift
    : >"$ENGINE_LOG"
    # The probe is fed by redirection, never by pipeline: a deferring entry point
    # exits 0 without reading stdin, and under pipefail a writer that lost the
    # race to that exit died of SIGPIPE and masked the hook's own status (#17579).
    jq -c --arg d "$repo" '. + {cwd:$d}' <<<"$PROBE" >"$WORK/probe.json" || { echo "invalid probe"; return; }
    local out
    out="$(cd "$repo" && "$@" <"$WORK/probe.json" 2>/dev/null)" || {
        echo "hook command failed"; return
    }
    local n runs
    n="$(printf '%s' "$out" | jq -s 'length' 2>/dev/null)" || { echo "invalid hook output"; return; }
    runs="$(grep -c canonical "$ENGINE_LOG" 2>/dev/null || true)"
    if [[ "$n" -eq 0 && "$runs" -eq 0 ]]; then echo "none 0"; return; fi
    if [[ "$n" -gt 1 || "$runs" -gt 1 ]]; then echo "MULTI $n"; return; fi
    if printf '%s' "$out" | grep -q STUB-CANONICAL; then echo "canonical 1"; return; fi
    if [[ "$out" == *"No generic command guard can run"* ]]; then echo "blocked 1"; return; fi
    if printf '%s' "$out" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1; then
        echo "vendored 1"; return
    fi
    echo "unexpected hook output ($n decisions, $runs canonical runs)"
}

# The user-scope wrapper exactly as provision_loom_hooks wrote it to settings.json.
user_scope_cmd() {
    jq -r '[.hooks.PreToolUse[]?.hooks[]?.command | select(contains("guard-destructive.sh"))][0] // empty' \
        "$HOME/.claude/settings.json" 2>/dev/null
}
engine_user_scope() { # <repo>
    local cmd; cmd="$(user_scope_cmd)"
    [[ -n "$cmd" ]] || { echo "none 0"; return; }
    engine_of_cmd "$1" bash -c "$cmd"
}
engine_project() { engine_of_cmd "$1" bash "$1/.loom/hooks/guard-destructive.sh"; }

check_installed() { # <repo> -> exit code of check-guards-installed.sh
    bash "$CHECK" --root "$1" --quiet >/dev/null 2>&1; echo $?
}
loom_entries() { # count of Loom-owned (/defaults/hooks/) commands in user settings
    jq '[.. | objects | .command? // empty | select(contains("/defaults/hooks/"))] | length' \
        "$HOME/.claude/settings.json" 2>/dev/null || echo 0
}

# shellcheck source=scripts/install/provision-hooks.sh
source "$PROVISION"
provision() { provision_loom_hooks "$HOME/.claude" >/dev/null 2>&1; }
deprovision() { deprovision_loom_hooks "$HOME/.claude" >/dev/null 2>&1; }
reset_user_scope() { rm -f "$HOME/.claude/settings.json"; rm -f "$HOME/.claude/settings.json".bak* 2>/dev/null; }

echo "=== Fixture contract: the stub is exactly the shared marker list (#17473) ==="
R0="$WORK/contract"
mkdir -p "$R0"
write_stub_repo_skills "$R0"
expect "stub with nothing omitted is compatible per the shared predicate" \
    "$(_canonical_guard_compatible "$R0/.claude/skills/repo/hooks/guard-destructive.sh" && echo compatible || echo incompatible)" "compatible"

echo "=== Helper contract: engine_of_cmd reports the hook's own exit status (#17579) ==="
# The user-scope wrapper defers by exiting 0 without ever reading stdin. The
# helper must not treat that as failure. Whether a piped writer reaches a pipe
# the consumer already closed is the scheduler's decision, so the deferral is
# counted over repeats instead of observed once.
DEFERRALS_FAILED=0
for _ in $(seq 20); do
    [[ "$(engine_of_cmd "$R0" bash -c 'exit 0')" == "none 0" ]] || DEFERRALS_FAILED=$((DEFERRALS_FAILED + 1))
done
expect "helper: an entry point that exits 0 without reading stdin is not a failure (20 deferrals)" "$DEFERRALS_FAILED" "0"
expect "helper: an entry point that really exits non-zero is still reported as failed" \
    "$(engine_of_cmd "$R0" bash -c 'cat >/dev/null; exit 3')" "hook command failed"

echo "=== Cell 1: /loom only, full install (user-scope wiring, machine checkout) ==="
R1="$(new_repo cell1)"
reset_user_scope
provision
N1="$(loom_entries)"
[[ "$N1" -gt 0 ]] && ok "install wired $N1 Loom-owned hook commands" || bad "install wired no Loom hooks"
expect "install: one engine (vendored fallback)" "$(engine_user_scope "$R1")" "vendored 1"
expect "install: check-guards-installed (no project copies, machine copy present)" "$(check_installed "$R1")" "0"
provision
expect "update: re-provision is idempotent (entry count unchanged)" "$(loom_entries)" "$N1"
expect "update: still one engine" "$(engine_user_scope "$R1")" "vendored 1"
write_stub_repo_skills "$R1"
expect "rollback-forward: compatible Repo Skills appears, still exactly one engine" "$(engine_user_scope "$R1")" "canonical 1"
remove_stub_repo_skills "$R1"
expect "rollback: Repo Skills artifact removed, dispatcher falls back to vendored" "$(engine_user_scope "$R1")" "vendored 1"
jq '.userPref = {"keep": true}' "$HOME/.claude/settings.json" >"$WORK/s.json" && mv "$WORK/s.json" "$HOME/.claude/settings.json"
deprovision
expect "uninstall: no Loom-owned hook commands remain" "$(loom_entries)" "0"
expect "uninstall: user-owned settings key preserved" "$(jq -r '.userPref.keep' "$HOME/.claude/settings.json")" "true"
expect "uninstall: user-scope wrapper gone, so no engine is wired" "$(engine_user_scope "$R1")" "none 0"

echo "=== Cell 2: /loom only, quick install (per-repo .loom/hooks copy + project settings) ==="
R2="$(new_repo cell2)"
reset_user_scope
install_project_hooks "$R2" || exit 1
ensure_project_hook_wiring "$R2" >/dev/null 2>&1
# PROJECT_HOOKS_WIRED is the number of project-level entries asserted, not a boolean.
[[ "${PROJECT_HOOKS_WIRED:-0}" -gt 0 ]] && ok "install: project wiring recorded (${PROJECT_HOOKS_WIRED} entries)" || bad "install: no project wiring recorded"
expect "install: one engine (vendored fallback)" "$(engine_project "$R2")" "vendored 1"
expect "install: check-guards-installed" "$(check_installed "$R2")" "0"
chmod -x "$R2/.loom/hooks/guard-destructive-generic.sh"
CHECK2_NONEXEC_ENGINE="$(check_installed "$R2")"
chmod +x "$R2/.loom/hooks/guard-destructive-generic.sh"
mv "$R2/.loom/hooks/guard-destructive-generic.sh" "$WORK/generic.saved"
ZERO_ENGINE="$(engine_project "$R2")"
CHECK2_ZERO="$(check_installed "$R2")"
mv "$WORK/generic.saved" "$R2/.loom/hooks/guard-destructive-generic.sh"
expect "zero-engine case: dispatcher denies on its own (one decision, no crash)" "$ZERO_ENGINE" "blocked 1"
expect "zero-engine case: check-guards-installed reports the missing engine (exit 2, #8570)" "$CHECK2_ZERO" "2"
echo "  RECEIPT: check-guards-installed exit with the vendored engine file non-executable (0 expected: the dispatcher only needs it readable) = $CHECK2_NONEXEC_ENGINE"
mv "$R2/.loom/hooks/guard-destructive.sh" "$WORK/dispatcher.saved"
expect "wired dispatcher copy missing, machine checkout present: DEGRADED, not BROKEN (exit 0)" "$(check_installed "$R2")" "0"
EMPTY_LOOM_HOME="$WORK/empty-loom-home"; mkdir -p "$EMPTY_LOOM_HOME"
expect "negative control: wired dispatcher missing AND no machine checkout is BROKEN (exit 2)" \
    "$(LOOM_HOME="$EMPTY_LOOM_HOME" check_installed "$R2")" "2"
mv "$WORK/dispatcher.saved" "$R2/.loom/hooks/guard-destructive.sh"
install_project_hooks "$R2" || exit 1
expect "update: reinstalling hooks keeps one engine" "$(engine_project "$R2")" "vendored 1"
rm -rf "$R2/.loom/hooks"
expect "uninstall: per-repo hooks removed, project settings still wire them, machine checkout present: DEGRADED (exit 0)" "$(check_installed "$R2")" "0"
expect "uninstall: same, but no machine checkout: BROKEN (exit 2)" "$(LOOM_HOME="$WORK/empty-loom-home" check_installed "$R2")" "2"

echo "=== Cell 3: /repo only (no Loom) ==="
R3="$WORK/cell3"
mkdir -p "$R3"
git -C "$R3" init -q
write_stub_repo_skills "$R3"
expect "install: Repo Skills guard decides alone" "$(engine_of_cmd "$R3" bash "$R3/.claude/skills/repo/hooks/guard-destructive.sh")" "canonical 1"
expect "install: check-guards-installed treats a non-Loom repo as a clean no-op" "$(check_installed "$R3")" "0"
reset_user_scope
expect "no Loom wiring present, so no Loom engine can double-fire" "$(engine_user_scope "$R3")" "none 0"
remove_stub_repo_skills "$R3"
expect "uninstall: Repo Skills guard removed" "$(hook_state "$R3/.claude/skills/repo/hooks/guard-destructive.sh")" "absent"

echo "=== Cell 4: both, /repo installed first, then /loom ==="
R4="$(new_repo cell4)"
reset_user_scope
write_stub_repo_skills "$R4"
# Stage the scripts that daemon init supplies, including the installed smoke suite.
cp -R "$REPO_ROOT/defaults/scripts" "$R4/.loom/" || exit 1
install_project_hooks "$R4" || exit 1
ensure_project_hook_wiring "$R4" >/dev/null 2>&1
dispatcher="$R4/.loom/hooks/guard-destructive.sh"
vendored="$R4/.loom/hooks/guard-destructive-generic.sh"
expect "Quick Install installed the release dispatcher" "$(hook_state "$dispatcher")" "release"
expect "Quick Install omitted the vendored fallback" "$(hook_state "$vendored")" "absent"
expect "install /loom after /repo: one engine, the compatible Repo Skills guard" "$(engine_project "$R4")" "canonical 1"
expect "install: check-guards-installed" "$(check_installed "$R4")" "0"

# Check the summary as well as the status to catch a premature exit 0 at the
# omitted fixture. Later, independent resync groups must still run.
if (cd "$R4" && bash .loom/scripts/tests/test-resync-installed.sh) >"$WORK/smoke.log" 2>&1 &&
    grep -E '^Results: [0-9]+/[0-9]+ passed$' "$WORK/smoke.log"; then
    ok "installed resync smoke suite passed in the dispatcher-only layout"
else
    cat "$WORK/smoke.log" >&2
    bad "installed resync smoke suite failed in the dispatcher-only layout"
fi

write_stub_repo_skills "$R4" '--comment|--search' '--arg|--argjson'
expect "update: incompatible Repo Skills leaves no engine before resync, so commands are denied" "$(engine_project "$R4")" "blocked 1"
expect "update: check-guards-installed reports the rejected Repo Skills guard" "$(check_installed "$R4")" "2"
# Limit the source to the release hooks so the consumer needs no forge remote.
mkdir -p "$WORK/hook-release/defaults"
ln -s "$HOOKS_SRC" "$WORK/hook-release/defaults/hooks" || exit 1
resync_project_hooks "$R4" || exit 1
expect "resync restored the release fallback" "$(hook_state "$vendored")" "release"
expect "after resync: vendored engine handles the request" "$(engine_project "$R4")" "vendored 1"
write_stub_repo_skills "$R4" 'gh-comment-body-literal-at'
expect "update: build lacking probe (d) uses the restored fallback" "$(engine_project "$R4")" "vendored 1"
write_stub_repo_skills "$R4"
expect "update: compatible build again: canonical, one engine" "$(engine_project "$R4")" "canonical 1"
resync_project_hooks "$R4" || exit 1
expect "resync removed the redundant fallback" "$(hook_state "$vendored")" "absent"
remove_stub_repo_skills "$R4"
expect "uninstall /repo: no engine before resync, so commands are denied" "$(engine_project "$R4")" "blocked 1"
expect "uninstall /repo: check-guards-installed reports the missing engine" "$(check_installed "$R4")" "2"
resync_project_hooks "$R4" || exit 1
expect "after resync: vendored coverage restored" "$(engine_project "$R4")" "vendored 1"
expect "dispatcher matches the release after recovery" "$(hook_state "$dispatcher")" "release"

echo "=== Cell 5: both, /loom installed first, then /repo ==="
R5="$(new_repo cell5)"
reset_user_scope
install_project_hooks "$R5" || exit 1
ensure_project_hook_wiring "$R5" >/dev/null 2>&1
HASH5="$(sha256sum "$R5/.claude/settings.json" | cut -c1-16)"
expect "install /loom alone: vendored" "$(engine_project "$R5")" "vendored 1"
write_stub_repo_skills "$R5"
expect "install /repo after /loom: one engine, canonical" "$(engine_project "$R5")" "canonical 1"
expect "install /repo does not rewrite Loom's settings wiring (simulated installer: nothing writes it)" "$(sha256sum "$R5/.claude/settings.json" | cut -c1-16)" "$HASH5"
expect "install: check-guards-installed" "$(check_installed "$R5")" "0"
install_project_hooks "$R5" || exit 1
expect "Quick Install update removed the existing fallback" "$(hook_state "$R5/.loom/hooks/guard-destructive-generic.sh")" "absent"
expect "update /loom with /repo present: one engine" "$(engine_project "$R5")" "canonical 1"
remove_stub_repo_skills "$R5"
expect "uninstall /repo after Quick Install removed the fallback: no engine, so commands are denied" "$(engine_project "$R5")" "blocked 1"

echo "=== Cell 6: transition (per-repo copy AND user-scope wiring present, #4200 dedup) ==="
R6="$(new_repo cell6)"
reset_user_scope
install_project_hooks "$R6" || exit 1
ensure_project_hook_wiring "$R6" >/dev/null 2>&1
provision
expect "user-scope wrapper defers to the project copy (no decision, so no double fire)" "$(engine_user_scope "$R6")" "none 0"
expect "project entry decides alone: vendored, one engine" "$(engine_project "$R6")" "vendored 1"
write_stub_repo_skills "$R6"
expect "with Repo Skills present: user-scope still defers" "$(engine_user_scope "$R6")" "none 0"
expect "with Repo Skills present: project entry runs canonical once" "$(engine_project "$R6")" "canonical 1"
rm -rf "$R6/.loom/hooks"
expect "per-repo copy stripped: user-scope wrapper takes over, one engine (canonical)" "$(engine_user_scope "$R6")" "canonical 1"
remove_stub_repo_skills "$R6"
expect "per-repo copy stripped, no Repo Skills: vendored via machine checkout" "$(engine_user_scope "$R6")" "vendored 1"

echo
echo "Results: $PASS passed, $FAIL failed"
[[ "$FAIL" -eq 0 ]]
