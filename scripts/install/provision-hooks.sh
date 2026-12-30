#!/usr/bin/env bash
# scripts/install/provision-hooks.sh — user-scope Loom guard-hook wiring
# (Epic #3835 Phase 5, #4262).
#
# Sibling of provision-skills.sh / provision-dispatcher.sh. Where those establish
# the machine-level `loom` dispatcher and the user-scope `/loom:*` skills, this
# wires the Loom PreToolUse / UserPromptSubmit / Stop / SubagentStop guard HOOKS (plus the
# SessionStart gh front, #10516) into the
# operator's user-scope `~/.claude/settings.json`, pointing at hook scripts that
# execute from the SINGLE machine-level checkout instead of a per-repo
# `.loom/hooks/` copy that drifts stale (the recurring resync-installed.sh pain).
#
# Source this file with:
#     source "$LOOM_ROOT/scripts/install/provision-hooks.sh"
# then call `provision_loom_hooks [claude_dir]` (user-scope wiring) and/or
# `ensure_project_hook_wiring <target>` (the pre-Phase-6 project-level fallback
# described under "Why the project-level fallback exists" below).
#
# Deliberately self-contained (defines its own output helpers) so the test suite
# can source it without pulling in the full installer.
#
# ── Why user-scope (design decision 1) ────────────────────────────────────────
# The epic's end state is "hook scripts machine-level". A user-scope entry in
# ~/.claude/settings.json fires in every repo the operator opens, resolving the
# hook script from the machine checkout — so a fresh consumer repo needs NO
# per-repo `.loom/hooks/` copy and NO project-level settings.json hook entry to
# get the guards. The project-level entries `loom-daemon init` used to write are
# no longer added on fresh installs (the defaults settings.json drops its `hooks`
# block); existing project-level entries on already-installed repos are left
# untouched (Phase 6 / #4254 migration territory).
#
# ── The fail-open command wrapper (design decisions 2/3/4) ────────────────────
# Because a user-scope hook fires in EVERY repo — including non-Loom ones — each
# wired command is a self-gating one-liner (see [`_phook_cmd`]) that:
#   1. Resolves the main repo root worktree-aware (`git rev-parse
#      --git-common-dir`/..), so guards still fire from inside `.loom/worktrees/*`.
#   2. WORKSPACE GATE (AC3): exit 0 (silent no-op) unless that root holds
#      `.loom-project/project.json` OR `.loom/config.json` — i.e. is a Loom
#      workspace (migrated or legacy). Non-Loom repos, and the case where the
#      machine checkout is absent, no-op cleanly.
#   3. TRANSITION DEDUP (design decision 3): if the repo still carries a per-repo
#      `.loom/hooks/<name>` copy (pre-Phase-6), exit 0 and let the project-level
#      entry run that copy — the project copy WINS until Phase 6 strips it, so a
#      transition repo runs each guard exactly ONCE (no double-fire, no
#      duplicated decision-log lines).
#   4. Otherwise exec `$LOOM_HOOKS_HOME/defaults/hooks/<name>` when that is
#      executable (the running daemon's own release, unpacked from its binary
#      and exported to every session it spawns: hooks track the daemon by
#      construction, 2am#4501, see loom-daemon/src/hooks_home.rs),
#      else the machine-checkout hook
#      `${LOOM_HOME:-$HOME/.local/share/loom}/defaults/hooks/<name>`, passing the
#      resolved repo root through `LOOM_PROJECT_ROOT` (so guard-destructive.sh's
#      dispatcher resolves the consuming repo's canonical Repo-Skills guard from
#      a checkout-shaped SCRIPT_DIR), and fail open (exit 0) if it is missing.
# `$HOME` / `$LOOM_HOME` are expanded per-user at hook-invocation time (the
# command is shell-executed), so a single wired command is correct for every
# operator — this is the dogfood repo's proven worktree-aware wrapper pattern.
#
# ── Ownership + idempotence (the #4200 lesson) ────────────────────────────────
# Every wired command carries the substring `/defaults/hooks/<name>` — the same
# machine-level marker `loom-daemon init`'s scaffolding.rs recognizes
# (MACHINE_HOOK_MARKER). Dedup and removal both key on that substring, which
# survives any requoting Claude Code applies to settings.json, so a re-run never
# duplicates an entry and deprovision never orphans one.
#
# ── Why the project-level fallback exists (issue #4401) ───────────────────────
# The user-scope wiring above is only HALF a guard-hook execution path. Two
# preconditions must ALSO hold for it to actually fire:
#   (a) a machine checkout must exist at ${LOOM_HOME:-$HOME/.local/share/loom}
#       (established by provision_loom_dispatcher on the FULL install path only), and
#   (b) the repo must carry NO per-repo `.loom/hooks/<name>` copy — otherwise the
#       TRANSITION DEDUP step above makes the wrapper defer to the project-level
#       entry that runs that copy.
# `install.sh --quick` satisfies NEITHER: it never provisions a machine checkout,
# and `install_hooks_and_cli` writes a fresh `.loom/hooks/*.sh` copy set on every
# run. Meanwhile the 0.16.0 `defaults/.claude/settings.json` carries no `hooks`
# block, and a `--confirm-reinstall`'s chained `uninstall-loom.sh` jq-strips every
# `.loom/hooks/`-prefixed command out of the project `.claude/settings.json`. Net
# result before #4401: copies present → user-scope defers; project entries gone →
# ZERO guards ran on a supported update path (the #4401 report).
#
# `ensure_project_hook_wiring` closes that hole from the other side: whenever a
# target still carries per-repo `.loom/hooks/<name>` copies, it (re)asserts the
# matching project-level entries so the copies the quick path just wrote are
# actually reachable. Since #15741 an entry is the launcher-form command
# `_phook_project_cmd` emits. It is a no-op on a
# post-Phase-6 (migrated, copy-free) repo, where the user-scope wiring is the one
# true path. Exactly one path fires in either case — never both, never neither.
#
# NOTE this is deliberately re-asserted on EVERY install rather than made to
# "survive" an uninstall: `uninstall-loom.sh` strips on the `.loom/hooks/` command
# prefix, not on provenance, so no project-level entry can be made strip-proof.
# Re-adding after init is the only durable shape (curator addendum, #4401).

# Emit a hooks-provision status line (plain text so sourcing tests can assert).
_phook_ok()   { echo "  [loom-hooks] $*"; }
_phook_warn() { echo "  [loom-hooks] WARNING: $*" >&2; }

# Retention bound for settings.json.loom-backup-* files (#5387) — nothing
# pruned these before, so a machine that runs `install.sh` repeatedly (six
# times in one reported session) accumulated one near-identical backup per
# run with no bound. Keep only the most recent N.
_PHOOK_BACKUP_RETENTION=5

# _phook_backup_settings <settings_file>
#
# Back up <settings_file> to a timestamped sibling
# (`<settings_file>.loom-backup-<UTC timestamp>`) before a caller mutates it,
# shared by both provision_loom_hooks() and deprovision_loom_hooks() (#5387).
# Two guards against unbounded accumulation:
#   1. Dedup: if the most recent existing `*.loom-backup-*` file (found by
#      lexical sort — the `%Y%m%dT%H%M%SZ` timestamp format sorts
#      chronologically as a string) is byte-identical to <settings_file>,
#      skip writing a new backup and reuse it. Covers the common case:
#      repeated installs with no settings change between them.
#   2. Bounded retention: after writing a genuinely new backup, prune older
#      ones beyond the most recent $_PHOOK_BACKUP_RETENTION. Covers settings
#      that DO change between installs, where dedup alone never skips.
#
# Prints the path of the backup that now represents <settings_file>'s
# pre-mutation content (newly written, or reused) on stdout.
#   Returns 0 — a NEW backup was written.
#   Returns 2 — SKIPPED: identical to the most recent existing backup.
#   Returns 1 — hard failure (cp failed); nothing printed. Callers decide
#     whether that is fatal (provision refuses to mutate; deprovision is
#     best-effort and proceeds regardless).
_phook_backup_settings() {
    local settings="$1"
    local dir base latest
    dir="$(dirname "$settings")"
    base="$(basename "$settings")"
    latest="$(find "$dir" -maxdepth 1 -name "${base}.loom-backup-*" 2>/dev/null | sort | tail -1)"

    if [[ -n "$latest" ]] && cmp -s "$settings" "$latest" 2>/dev/null; then
        printf '%s' "$latest"
        return 2
    fi

    local backup
    backup="${settings}.loom-backup-$(date -u +%Y%m%dT%H%M%SZ)"
    cp "$settings" "$backup" 2>/dev/null || return 1

    # Prune older backups beyond the retention bound (oldest first — the
    # timestamp format sorts lexically in chronological order).
    local total excess
    total="$(find "$dir" -maxdepth 1 -name "${base}.loom-backup-*" 2>/dev/null | wc -l | tr -d ' ')"
    excess=$((total - _PHOOK_BACKUP_RETENTION))
    if [[ "$excess" -gt 0 ]]; then
        find "$dir" -maxdepth 1 -name "${base}.loom-backup-*" 2>/dev/null | sort | head -n "$excess" \
            | while IFS= read -r old; do rm -f "$old" 2>/dev/null; done
    fi

    printf '%s' "$backup"
    return 0
}

# Set on every return (success or soft-failure) so the caller can VERIFY what was
# written rather than trust a success message (the #4053 "expose enough for the
# caller to verify" contract, matching provision-dispatcher.sh's
# PROVISIONED_DISPATCHER_BIN). Assigned as GLOBALS (no `local`) so they survive
# the function return. Consumed by callers/tests, not this file.
# shellcheck disable=SC2034
PROVISIONED_HOOKS_SETTINGS=""
# shellcheck disable=SC2034
PROVISIONED_HOOKS_BACKUP=""
# Same contract for the project-level fallback (`ensure_project_hook_wiring`,
# #4401): the resolved project settings path and how many per-repo hook copies it
# asserted entries for (0 on a migrated, copy-free repo).
# shellcheck disable=SC2034
PROJECT_HOOKS_SETTINGS=""
# shellcheck disable=SC2034
PROJECT_HOOKS_WIRED=0

# The Loom guard-hook wiring set. Parallel arrays (matcher strings contain `|`,
# so a delimited single array is unsafe). Order mirrors defaults/.claude/
# settings.json, plus the Edit|Write worktree guard (design decision 4) that
# fresh consumers never had wired before.
#
# `mcp__loom__.*` (#9108) is the MCP namespace matcher. It is a WILDCARD, not an
# enumerated tool list, on purpose: mcp-loom's tool set is discovered at runtime,
# so an enumerated matcher would silently stop covering a tool added later —
# and a matcher that matches nothing does not error, it just never fires. Before
# it, MCP tool calls were the one tool class outside every PreToolUse matcher,
# while `get_agent_metrics` turned its raw arguments into a shell command line
# (fixed server-side in #9107; this matcher is the second, independent layer).
#
# `SessionStart` / `gh-front-env.sh` (#10516) is not a guard: it puts the agent
# `gh` front first on an interactive session's PATH via `$CLAUDE_ENV_FILE`
# (inherited by Task subagents). Matcher "" covers startup/resume/clear/compact;
# the hook is fail-open and stdout-silent, and `LOOM_GH_SHIM=0` opts out. It is
# the one entry wired with a `timeout` (10 s, #13959): a hung binary lookup,
# version preflight or `gh-shim session-env` call is killed by the client
# instead of stalling session start for the 30-50 s the unresolved worst case
# was reported at. The hook is fail-open, so a killed run costs only the PATH
# line — the same degradation as any other resolution failure.
#
# `roll-pause.sh` (#10830) is wired three times, match-all: PreToolUse parks a
# daemon-dispatched agent's tool calls at a roll's safe point, and PostToolUse /
# PostToolUseFailure close its in-flight ledger. It exits at once unless
# LOOM_DAEMON_ITEM_ID is set, so attended sessions pay one `bash` start per call.
#
# `guard-uncommitted-work.sh` (#8372) is wired twice, Stop AND SubagentStop,
# match-all: a Builder that runs as a Task subagent ends on SubagentStop, and
# that is the session that owns a worktree. It is an opt-in CANARY — the daemon
# behind the stub is silent unless the workspace sets
# `guards.uncommittedWorkConsumerCanary: true` — so wiring it everywhere enables
# nothing by itself. Each (type, name) pair dedups independently on the
# `defaults/hooks/<name>` marker, so the two entries never collapse or duplicate.
_PHOOK_TYPES=(PreToolUse PreToolUse PreToolUse PreToolUse UserPromptSubmit UserPromptSubmit Stop SessionStart PreToolUse PostToolUse PostToolUseFailure Stop SubagentStop)
_PHOOK_MATCHERS=(Bash Bash "Edit|Write" "mcp__loom__.*" "" "" "" "" "*" "*" "*" "" "")
_PHOOK_NAMES=(
    guard-destructive.sh
    guard-loom-workflow.sh
    guard-worktree-paths.sh
    guard-mcp-tools.sh
    skill-router.sh
    methodology-inject.sh
    guard-background-subagents.sh
    gh-front-env.sh
    roll-pause.sh
    roll-pause.sh
    roll-pause.sh
    guard-uncommitted-work.sh
    guard-uncommitted-work.sh
)
# Parallel array (#13959): per-entry `timeout` seconds for the emitted hook
# object (the client kills a hung hook after this many), or "" to emit no
# timeout field at all. Only the SessionStart gh front carries one today — see
# its comment above. Keep indexed with the three arrays above; the Rust-side
# drift test (loom-daemon/src/init/hook_wiring.rs) compares all four.
_PHOOK_TIMEOUTS=("" "" "" "" "" "" "" "10" "" "" "" "" "")

# PreToolUse hooks that are NOT guards (#15741): a missing copy must allow. Only
# `roll-pause.sh` (#10830) — it parks a tool call for a roll and is a no-op
# otherwise, and its entry is match-all, so failing closed there would block
# every tool call in the checkout. `_phook_project_cmd` exports
# LOOM_GUARD_WIRING_FAILOPEN=1 inside exactly these hooks' own `bash -c`, the one
# committed exception hook-wiring.sh's policy allows ("No guard entry may set it
# this way"). Mirrors `FAIL_OPEN` in loom-daemon/src/init/hook_wiring.rs, whose
# drift test generates every table row through `_phook_project_cmd`.
_PHOOK_FAILOPEN=(roll-pause.sh)

# Emit the fail-open, workspace-gated, transition-deferring command wrapper for a
# single hook script <name>. A single-quoted `bash -c '...'` body with NO
# embedded single quotes (all internal quoting is double quotes) so it survives
# JSON round-tripping cleanly. See the header for the four steps this encodes.
#
# TRANSITION DEDUP (#4806): the deferral to a present per-repo `.loom/hooks/
# <name>` copy is CONDITIONAL, not unconditional — it only steps aside when the
# project's `.claude/settings.json` actually references that copy (i.e. there is
# something for it to defer TO). Without this guard, a repo that carries stale
# `.loom/hooks/` copies but has had its project-level `hooks` block deleted
# (accident or #4401-style installer gap) would silently run ZERO guard hooks:
# the user-scope wrapper steps aside for an entry that was never wired. The
# `[ -f ... ]` check matters — `$(<missing-file)` writes an error to stderr,
# which would leak into hook output.
# shellcheck disable=SC2016  # literal $-expansion is intentional (a fixed marker string, not evaluated here)
_PHOOK_WRAPPER_MARKER='ROOT=$(cd "$(git rev-parse --git-common-dir'
_phook_cmd() {
    local name="$1"
    # shellcheck disable=SC2016  # literal $-expansions are intentional (per-user, at hook time)
    printf '%s' "bash -c 'ROOT=\$(cd \"\$(git rev-parse --git-common-dir 2>/dev/null)/..\" 2>/dev/null && pwd); [ -n \"\$ROOT\" ] || exit 0; { [ -f \"\$ROOT/.loom-project/project.json\" ] || [ -f \"\$ROOT/.loom/config.json\" ]; } || exit 0; [ -x \"\$ROOT/.loom/hooks/${name}\" ] && [ -f \"\$ROOT/.claude/settings.json\" ] && case \"\$(<\"\$ROOT/.claude/settings.json\")\" in *\".loom/hooks/${name}\"*) exit 0 ;; esac; H=\"\${LOOM_HOOKS_HOME:+\$LOOM_HOOKS_HOME/defaults/hooks/${name}}\"; [ -x \"\$H\" ] || H=\"\${LOOM_HOME:-\$HOME/.local/share/loom}/defaults/hooks/${name}\"; [ -x \"\$H\" ] && LOOM_PROJECT_ROOT=\"\$ROOT\" exec \"\$H\" || exit 0'"
}

# _phook_project_cmd <event> <name>
#
# Emit the PROJECT-level settings.json command for hook script <name> wired
# under <event> (#15741): the launcher form every Loom hook entry routes
# through (defaults/hooks/hook-wiring.sh, #7761) — the shape this repo's own
# .claude/settings.json carries. A single-quoted `bash -c '...'` body with NO
# embedded single quotes (all internal quoting is double quotes) so it
# survives JSON round-tripping. Every `$` is expanded by the hook's own shell
# at hook time, never here. Nothing here depends on a `${CLAUDE_PROJECT_DIR}`
# text substitution by the client, so a project path containing a space is
# safe without quoting the path itself (#6544).
#
# The body is the ladder hook-wiring.sh documents, plus an inline copy of its
# fallback for a host whose .loom/hooks/ lags the launcher (#7761 rollout
# safety):
#   1. Resolve from CLAUDE_PROJECT_DIR or the cwd. In a primary checkout Git
#      reports its toplevel even with external metadata. In a linked worktree
#      read core.worktree through the explicit common Git directory. Git resolves
#      relative values against that directory. With no recorded path, use the
#      parent of a conventional .git directory or the common directory itself.
#      Outside Git the project anchor itself is the fallback.
#   2. Exec `.loom/hooks/hook-wiring.sh <event> <name>` when the launcher is
#      readable; it owns every rung from there, stdin passed through.
#   3. Else run the copy itself — directly when executable, via `bash` when
#      only readable — so a lost +x bit costs no coverage. Both pass
#      LOOM_PROJECT_ROOT=$W so the hook's logs go to the consumer whatever
#      directory the hook itself was loaded from (#16394).
#   4. Else a workspace with neither a .loom/hooks/ directory nor a .loom/hooks
#      symlink is not a Loom workspace: allow, silently. A DANGLING symlink
#      (`-L` but not `-d`: a linked install whose target is gone) is NOT that
#      case — the workspace expects guards and has none — so it falls through
#      to 5 with $T holding the link's `readlink -n` target for the stderr
#      report and $J the same, JSON-escaped for `\`, `"`, and all
#      U+0001..U+001F control characters by bash builtins alone, for the
#      decision (#16394, #16677). `readlink -n` prints the target and nothing
#      else, so $T carries it byte for byte. A plain `readlink` appends a
#      newline of its own; stripping it again drops the target's last byte on
#      macOS, whose readlink(1) appends none to a target that already ends in
#      one (#16817).
#   5. Else report the broken install on stderr and allow — except that a
#      PreToolUse GUARD denies (exit 0 plus a permissionDecision document, the
#      only channel a PreToolUse hook has), which LOOM_GUARD_WIRING_FAILOPEN=1
#      downgrades to the same warn-and-allow.
# The deny document is emitted with printf, not jq: a host missing jq must
# still get the decision.
#
# The command must never carry the substring `defaults/hooks/`: the project
# dedup below reads that as the MACHINE-level wrapper and would append a
# second project entry (pinned by test-provision-hooks.sh, Test 21).
#
# Keep byte-identical to `project_command` in
# loom-daemon/src/init/hook_wiring.rs: the daemon's workspace resync writes the
# same entries, and its drift test generates every table row through this
# function and compares.
_phook_project_cmd_with_resolve() {
    local resolve="$1" gate="$2" event="$3" name="$4"
    # shellcheck disable=SC2016  # every $-expansion runs in the hook's own shell, at hook time
    local launch='L=$W/.loom/hooks/hook-wiring.sh; [ -r "$L" ] && LOOM_PROJECT_ROOT=$W exec bash "$L" '
    # shellcheck disable=SC2016
    local run='; G=$W/.loom/hooks/'
    # shellcheck disable=SC2016
    local inline='; [ -x "$G" ] && LOOM_PROJECT_ROOT=$W exec "$G"; [ -r "$G" ] && LOOM_PROJECT_ROOT=$W exec bash "$G"; '
    local report='echo "[loom] BROKEN GUARD INSTALL: '
    # shellcheck disable=SC2016
    local missing=' is not installed in this Loom workspace ($W/.loom/hooks/'
    # shellcheck disable=SC2016
    local dangling='${T:+; .loom/hooks is a DANGLING SYMLINK whose target is missing: $T}'
    local repair='; re-run scripts/install-loom.sh." >&2; '
    local failopen='' deny=''
    if [[ "$event" == "PreToolUse" ]]; then
        # shellcheck disable=SC2016
        local decision='[ "${LOOM_GUARD_WIRING_FAILOPEN:-0}" = "1" ] && exit 0; printf %s "{\"hookSpecificOutput\":{\"hookEventName\":\"'
        local verdict='\",\"permissionDecision\":\"deny\",\"permissionDecisionReason\":\"Loom hook '
        local absent=' is not installed in this workspace (no .loom/hooks/hook-wiring.sh and no .loom/hooks/'
        local expects='), but this workspace has a .loom/hooks/ entry, so it carries per-repo hook copies and expects this one.'
        # shellcheck disable=SC2016
        local note='${J:+ .loom/hooks is a DANGLING SYMLINK whose target is missing: $J -- restore that install or re-run scripts/install-loom.sh.}'
        local rest=' A missing guard is a broken install, not an opt-out, and this session runs without permission prompts. Repair: re-run scripts/install-loom.sh (or .loom/scripts/check-guards-installed.sh), then restart Claude Code. Set LOOM_GUARD_WIRING_FAILOPEN=1 in the environment to downgrade this deny to a warning.\"}}"; '
        deny="${decision}${event}${verdict}${name}${absent}${name}${expects}${note}${rest}"
        local f
        for f in "${_PHOOK_FAILOPEN[@]}"; do
            [[ "$f" == "$name" ]] && failopen='export LOOM_GUARD_WIRING_FAILOPEN=1; '
        done
    fi
    local body
    body="${failopen}${resolve}${launch}${event} ${name}${run}${name}${inline}${gate}${report}${name}${missing}${name})${dangling}${repair}${deny}exit 0"
    printf "bash -c '%s'" "$body"
}

# The dangling-symlink gate: current (#16817), and as emitted by #16677,
# #16394..#16679 and earlier. They differ only in how the link's target is
# read and $J (its JSON-escaped form) is built:
#   current   `readlink -n`, so the target reaches $T byte for byte; `\`, `"`
#             and every U+0001..U+001F control character escaped;
#   #16677    the same escaping over a plain `readlink` whose appended newline
#             was stripped again — which on macOS, whose readlink(1) appends
#             none to a target that already ends in one, dropped the target's
#             last byte (#16817);
#   #16394    a plain `readlink`; `\` and `"` only.
# shellcheck disable=SC2016
_PHOOK_GATE='[ -d "$W/.loom/hooks" ] || [ -L "$W/.loom/hooks" ] || exit 0; T=""; J=""; if [ -L "$W/.loom/hooks" ] && ! [ -d "$W/.loom/hooks" ]; then T=$(readlink -n "$W/.loom/hooks" 2>/dev/null; printf .); T=${T%.}; J=${T//\\/\\\\}; J=${J//\"/\\\"}; for c in 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f 10 11 12 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f; do printf -v C "\\x$c"; J=${J//"$C"/\\u00$c}; done; fi; '
# shellcheck disable=SC2016
_PHOOK_GATE_16677='[ -d "$W/.loom/hooks" ] || [ -L "$W/.loom/hooks" ] || exit 0; T=""; J=""; if [ -L "$W/.loom/hooks" ] && ! [ -d "$W/.loom/hooks" ]; then T=$(readlink "$W/.loom/hooks" 2>/dev/null; printf .); printf -v C "\\x0a"; T=${T%.}; T=${T%"$C"}; J=${T//\\/\\\\}; J=${J//\"/\\\"}; for c in 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f 10 11 12 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f; do printf -v C "\\x$c"; J=${J//"$C"/\\u00$c}; done; fi; '
# shellcheck disable=SC2016
_PHOOK_GATE_16394='[ -d "$W/.loom/hooks" ] || [ -L "$W/.loom/hooks" ] || exit 0; T=""; J=""; if [ -L "$W/.loom/hooks" ] && ! [ -d "$W/.loom/hooks" ]; then T=$(readlink "$W/.loom/hooks" 2>/dev/null); J=${T//\\/\\\\}; J=${J//\"/\\\"}; fi; '
# Workspace lookup for current commands and the two older resolver generations.
# shellcheck disable=SC2016
_PHOOK_RESOLVE='P=${CLAUDE_PROJECT_DIR:-$PWD}; R=$(CDPATH=; unset GIT_DIR GIT_COMMON_DIR GIT_WORK_TREE; cd -- "$P" 2>/dev/null && D=$(git rev-parse --git-common-dir 2>/dev/null) && [ -n "$D" ] && D=$(cd -P -- "$D" 2>/dev/null && pwd -P) && [ -n "$D" ] && X=$([ "$D" -ef "$(git rev-parse --git-dir 2>/dev/null)" ] && git rev-parse --show-toplevel 2>/dev/null || { M=$(git --git-dir="$D" config --get core.worktree 2>/dev/null) && [ -n "$M" ] && git --git-dir="$D" -c core.worktree="$M" rev-parse --show-toplevel 2>/dev/null; } || printf %s "${D%/.git}") && { A=$PWD; while [ -n "$A" ] && ! [ "$A" -ef "$X" ]; do A=${A%/*}; done; printf %s "${A:-$X}"; }); W=${R:-$P}; '
# shellcheck disable=SC2016
_PHOOK_RESOLVE_16679='P=${CLAUDE_PROJECT_DIR:-$PWD}; R=$(CDPATH=; cd -- "$P" 2>/dev/null && D=$(git rev-parse --git-common-dir 2>/dev/null) && [ -n "$D" ] && cd -- "$D/.." 2>/dev/null && pwd); W=${R:-$P}; '
# shellcheck disable=SC2016
_PHOOK_RESOLVE_16394='R=$(git rev-parse --git-common-dir 2>/dev/null); R=${R:+$(cd "$R/.." 2>/dev/null && pwd)}; W=${R:-${CLAUDE_PROJECT_DIR:-$PWD}}; '

_phook_project_cmd() {
    _phook_project_cmd_with_resolve "$_PHOOK_RESOLVE" "$_PHOOK_GATE" "$1" "$2"
}

# _phook_prior_project_cmd_16394 <event> <name>
#
# The launcher command emitted under #16394 (v0.20.78), verbatim: the cwd-based
# Git lookup and the unhardened JSON escaping (control characters left
# unencoded, #16677). Kept so `ensure_project_hook_wiring` upgrades those
# entries in place. Byte-identical to `prior_project_commands(...)[1]` in
# loom-daemon/src/init/hook_wiring.rs.
_phook_prior_project_cmd_16394() {
    _phook_project_cmd_with_resolve "$_PHOOK_RESOLVE_16394" "$_PHOOK_GATE_16394" "$1" "$2"
}

# _phook_prior_16679_project_cmd <event> <name>
#
# The launcher command emitted by #16679: the CLAUDE_PROJECT_DIR-anchored Git
# lookup, but still the unhardened JSON escaping. Kept so
# `ensure_project_hook_wiring` upgrades those entries in place. Byte-identical
# to `prior_project_commands(...)[2]` in loom-daemon/src/init/hook_wiring.rs.
_phook_prior_16679_project_cmd() {
    _phook_project_cmd_with_resolve "$_PHOOK_RESOLVE_16679" "$_PHOOK_GATE_16394" "$1" "$2"
}

# _phook_prior_16677_project_cmd <event> <name>
#
# The launcher command emitted by #16677: the first generation to escape every
# control character of a dangling link's target. It read the target with a
# plain `readlink` and stripped the newline the tool appends — which on macOS,
# whose readlink(1) appends none to a target that already ends in one, dropped
# the target's last byte (#16817). Kept so `ensure_project_hook_wiring`
# upgrades those entries in place. Byte-identical to
# `prior_project_commands(...)[3]` in loom-daemon/src/init/hook_wiring.rs.
_phook_prior_16677_project_cmd() {
    _phook_project_cmd_with_resolve "$_PHOOK_RESOLVE_16679" "$_PHOOK_GATE_16677" "$1" "$2"
}

# #16817 used the current dangling-link gate with the common-dir-parent lookup.
_phook_prior_16817_project_cmd() {
    _phook_project_cmd_with_resolve "$_PHOOK_RESOLVE_16679" "$_PHOOK_GATE" "$1" "$2"
}

# _phook_prior_project_cmd <event> <name>
#
# The launcher command `_phook_project_cmd` emitted before #16394, verbatim.
# Nothing is written from it any more; `ensure_project_hook_wiring` passes it
# to `_phook_merge_one` as a complete command an earlier Loom writer emitted,
# so an install wired with it is upgraded in place instead of left on the gate
# that let a dangling `.loom/hooks` symlink allow silently. Byte-identical to
# `prior_project_command` in loom-daemon/src/init/hook_wiring.rs.
_phook_prior_project_cmd() {
    local event="$1" name="$2"
    # shellcheck disable=SC2016  # every $-expansion runs in the hook's own shell, at hook time
    local resolve='R=$(git rev-parse --git-common-dir 2>/dev/null); R=${R:+$(cd "$R/.." 2>/dev/null && pwd)}; W=${R:-${CLAUDE_PROJECT_DIR:-$PWD}}; '
    # shellcheck disable=SC2016
    local launch='L=$W/.loom/hooks/hook-wiring.sh; [ -r "$L" ] && LOOM_PROJECT_ROOT=$W exec bash "$L" '
    # shellcheck disable=SC2016
    local run='; G=$W/.loom/hooks/'
    # shellcheck disable=SC2016
    local report='; [ -x "$G" ] && exec "$G"; [ -r "$G" ] && exec bash "$G"; [ -d "$W/.loom/hooks" ] || exit 0; echo "[loom] BROKEN GUARD INSTALL: '
    # shellcheck disable=SC2016
    local missing=' is not installed in this Loom workspace ($W/.loom/hooks/'
    local repair='); re-run scripts/install-loom.sh." >&2; '
    local failopen='' deny=''
    if [[ "$event" == "PreToolUse" ]]; then
        # shellcheck disable=SC2016
        local decision='[ "${LOOM_GUARD_WIRING_FAILOPEN:-0}" = "1" ] && exit 0; printf %s "{\"hookSpecificOutput\":{\"hookEventName\":\"'
        local verdict='\",\"permissionDecision\":\"deny\",\"permissionDecisionReason\":\"Loom hook '
        local absent=' is not installed in this workspace (no .loom/hooks/hook-wiring.sh and no .loom/hooks/'
        local downgrade='), but .loom/hooks/ exists, so this workspace does carry per-repo hook copies and expects this one. A missing guard is a broken install, not an opt-out, and this session runs without permission prompts. Repair: re-run scripts/install-loom.sh (or .loom/scripts/check-guards-installed.sh), then restart Claude Code. Set LOOM_GUARD_WIRING_FAILOPEN=1 in the environment to downgrade this deny to a warning.\"}}"; '
        deny="${decision}${event}${verdict}${name}${absent}${name}${downgrade}"
        local f
        for f in "${_PHOOK_FAILOPEN[@]}"; do
            [[ "$f" == "$name" ]] && failopen='export LOOM_GUARD_WIRING_FAILOPEN=1; '
        done
    fi
    local body
    body="${failopen}${resolve}${launch}${event} ${name}${run}${name}${report}${name}${missing}${name}${repair}${deny}exit 0"
    printf "bash -c '%s'" "$body"
}

# ── Operator presence (#11563, #11713, #12121) ────────────────────────────────
# Presence is derived by the daemon from session transcripts and lease records
# (#12121), so there is no hook to wire. This only STRIPS the wiring older
# installs left behind: the three presence-beat.sh hook entries and the
# LOOM_OPERATOR_PRESENCE=1 env entry, touching nothing else. Idempotent; a
# no-op when already converged. (Any other env value, e.g. 0, is left alone.)
_phook_presence_apply() {
    local settings="$1"
    _phook_presence_edit "$settings" '
        (if .hooks then .hooks |= (to_entries | map(.value |= (map(.hooks |= map(select((.command // "") | contains("defaults/hooks/presence-beat.sh") | not))) | map(select((.hooks | length) > 0)))) | map(select((.value | length) > 0)) | from_entries) else . end)
        | if (.hooks // {}) == {} then del(.hooks) else . end
        | if (.env.LOOM_OPERATOR_PRESENCE // "") == "1" then del(.env.LOOM_OPERATOR_PRESENCE) else . end
        | if (.env // {}) == {} then del(.env) else . end'
}

# _phook_presence_edit <settings_file> <jq filter>: apply the filter only when it
# changes the file (back up first), so a converged host is byte-stable.
_phook_presence_edit() {
    local settings="$1" filter="$2" tmp
    [[ -s "$settings" ]] || return 0
    tmp="$(mktemp 2>/dev/null)" || return 1
    if jq "$filter" "$settings" >"$tmp" 2>/dev/null; then
        if [[ "$(jq -S . "$tmp")" == "$(jq -S . "$settings")" ]]; then rm -f "$tmp"; return 0; fi
        _phook_backup_settings "$settings" >/dev/null
        mv "$tmp" "$settings" 2>/dev/null || { rm -f "$tmp"; return 1; }
        _phook_ok "updated operator presence settings in $settings"
        return 0
    fi
    rm -f "$tmp"
    return 1
}

# provision_operator_presence [claude_dir]
#
# Standalone pass for resync-installed.sh: strips the retired presence-beat.sh
# wiring (#12121) from the user-scope settings without re-running the full
# guard-hook wiring. Best-effort, never fatal.
provision_operator_presence() {
    local claude_dir="${1:-$HOME/.claude}" settings
    settings="$claude_dir/settings.json"
    [[ -s "$settings" ]] || return 0
    command -v jq >/dev/null 2>&1 || { _phook_warn "jq not available; cannot strip operator presence wiring."; return 1; }
    if ! jq empty "$settings" >/dev/null 2>&1; then
        _phook_warn "$settings is not valid JSON; leaving it untouched."
        return 1
    fi
    _phook_presence_apply "$settings"
}

# provision_loom_hooks [claude_dir]
#
# Idempotently merge the Loom guard-hook wiring into the user-scope
# ~/.claude/settings.json. Best-effort — never fatal. Returns 1 on a soft
# failure (invalid existing JSON, jq missing, unwritable dir) so the caller can
# note it, but the installer must NOT abort on a non-zero return.
provision_loom_hooks() {
    local claude_dir="${1:-$HOME/.claude}"
    local settings="$claude_dir/settings.json"

    # Publish the resolved destination up front so EVERY return path communicates
    # where things live (the caller gates on the return code).
    # shellcheck disable=SC2034
    PROVISIONED_HOOKS_SETTINGS="$settings"
    # shellcheck disable=SC2034
    PROVISIONED_HOOKS_BACKUP=""

    if ! command -v jq >/dev/null 2>&1; then
        _phook_warn "jq not available; cannot wire user-scope hooks."
        return 1
    fi

    if ! mkdir -p "$claude_dir" 2>/dev/null; then
        _phook_warn "could not create $claude_dir; skipping hook wiring."
        return 1
    fi

    # Refuse to touch an existing file that is not valid JSON — a blind write
    # would clobber the operator's settings. A missing OR empty file is fine
    # (we start from {}).
    if [[ -s "$settings" ]]; then
        if ! jq empty "$settings" >/dev/null 2>&1; then
            _phook_warn "$settings is not valid JSON; leaving it untouched."
            return 1
        fi
    fi

    # Back up before the first mutation (only when there is existing content to
    # preserve). Deduped against the most recent existing backup and bounded to
    # the most recent N via _phook_backup_settings (#5387) — repeated runs with
    # no settings change no longer add a new timestamped file each time.
    if [[ -s "$settings" ]]; then
        local backup backup_rc
        backup="$(_phook_backup_settings "$settings")"
        backup_rc=$?
        if [[ "$backup_rc" -eq 0 ]]; then
            # shellcheck disable=SC2034
            PROVISIONED_HOOKS_BACKUP="$backup"
            _phook_ok "backed up existing settings -> $(basename "$backup")"
        elif [[ "$backup_rc" -eq 2 ]]; then
            # shellcheck disable=SC2034
            PROVISIONED_HOOKS_BACKUP="$backup"
            _phook_ok "settings unchanged since last backup ($(basename "$backup")); skipping duplicate backup"
        else
            _phook_warn "could not back up $settings; refusing to mutate it."
            return 1
        fi
    fi

    # Seed a missing/empty file with an empty object so jq has a base document.
    if [[ ! -s "$settings" ]]; then
        printf '{}\n' > "$settings" 2>/dev/null || {
            _phook_warn "could not initialize $settings."
            return 1
        }
    fi

    local soft_fail=0 i
    for i in "${!_PHOOK_NAMES[@]}"; do
        local htype="${_PHOOK_TYPES[$i]}"
        local matcher="${_PHOOK_MATCHERS[$i]}"
        local name="${_PHOOK_NAMES[$i]}"
        local tmo="${_PHOOK_TIMEOUTS[$i]}"
        local cmd
        cmd="$(_phook_cmd "$name")"
        if _phook_merge_one "$settings" "$htype" "$matcher" "defaults/hooks/$name" "$cmd" "" "$_PHOOK_WRAPPER_MARKER" "$tmo"; then
            _phook_ok "wired $htype/${matcher:-<all>} -> $name"
        else
            _phook_warn "failed to wire $name into $settings"
            soft_fail=1
        fi
    done

    # Operator presence (#12121): the daemon derives it now; strip the old hook.
    _phook_presence_apply "$settings" || soft_fail=1

    return "$soft_fail"
}

# Merge a single hook entry into <settings_file>, deduplicating by a marker
# substring that survives requoting — `defaults/hooks/<name>` for the
# machine-level (user-scope) form, `.loom/hooks/<name>` for the project-level
# form. The marker is passed in rather than derived so both callers share this
# one merge implementation.
# <$6 exclude_marker> (optional) narrows the duplicate test: a command counts as
# an existing copy only when it contains <dedup_marker> and does NOT contain
# <exclude_marker>. The project-level caller needs this because the MACHINE-level
# wrapper command embeds `$ROOT/.loom/hooks/<name>` in its transition-dedup probe
# — so a bare `.loom/hooks/<name>` substring test would mistake a stray
# machine-level entry for the project-level entry that entry defers TO, and skip
# writing the only command that actually executes anything.
#
# <$7 upgrade_marker> (optional, #4806): enables the stale-Loom-wrapper UPGRADE
# path. When a duplicate is found (by <dedup_marker>) that is NOT byte-identical
# to <command>, it is normally left alone (a `_phook_cmd()` edit would otherwise
# never reach already-provisioned installs, because the dedup marker matches
# regardless of which version of the wrapper generated it — the exact trap
# described in #4806). Passing <upgrade_marker> narrows that: a duplicate is
# REWRITTEN in place only when it ALSO contains <upgrade_marker> — a substring
# recognizable ONLY in a Loom-authored wrapper (see `_PHOOK_WRAPPER_MARKER`) —
# so a hand-written / non-Loom entry that happens to reference the same hook
# name is never touched, only ever left as-is.
#   $1 settings_file  $2 hook_type  $3 matcher  $4 dedup_marker  $5 command
#   $6 exclude_marker (optional)  $7 upgrade_marker (optional)
#   $8 timeout_s (optional, #13959): emitted as the `timeout` field of every
#     hook object this function appends, and set in place on a duplicate that
#     <upgrade_marker> identifies as Loom-authored — so an already-provisioned
#     install converges to the bound without a duplicate entry. Empty = no
#     field, and never touches a hand-written duplicate's timeout.
#   $9 upgrade_exact (optional, #15741): a JSON array of COMPLETE commands that
#     an earlier Loom writer emitted for this hook. A duplicate whose command is
#     one of them is treated exactly like an <upgrade_marker> hit — rewritten in
#     place — and, like the current command, counts as Loom-authored for the
#     timeout convergence. Where <upgrade_marker> is a wrapper-body SUBSTRING,
#     this is a whole-command EQUALITY test: it is for writers whose old command
#     is a bare path, where a substring would also catch an operator's variant
#     of the same path (a flag appended, or the path under `bash`).
_phook_merge_one() {
    local f="$1" htype="$2" matcher="$3" marker="$4" cmd="$5" exclude="${6:-}" upgrade="${7:-}" tmo="${8:-}" upgrade_exact="${9:-[]}"
    local tmp
    tmp="$(mktemp 2>/dev/null)" || return 1
    if jq \
        --arg ht "$htype" \
        --arg m "$matcher" \
        --arg marker "$marker" \
        --arg exclude "$exclude" \
        --arg upgrade "$upgrade" \
        --arg cmd "$cmd" \
        --arg tmo "$tmo" \
        --argjson upgrade_exact "$upgrade_exact" '
        def is_dup($c): ($c | contains($marker))
            and (($exclude | length) == 0 or ($c | contains($exclude) | not));
        def is_stale_loom_wrapper($c): ($c != $cmd)
            and ((($upgrade | length) > 0 and ($c | contains($upgrade)))
                 or (($upgrade_exact | length) > 0 and ($upgrade_exact | index($c)) != null));
        def loom_authored($c): ($c == $cmd) or is_stale_loom_wrapper($c);
        def new_entry: {type: "command", command: $cmd}
            + (if ($tmo | length) > 0 then {timeout: ($tmo | tonumber)} else {} end);
        .hooks = (.hooks // {})
        | .hooks[$ht] = (.hooks[$ht] // [])
        | (.hooks[$ht] | map(.matcher // "") | index($m)) as $idx
        | if $idx == null then
            .hooks[$ht] += [{matcher: $m, hooks: [new_entry]}]
          else
            .hooks[$ht][$idx].hooks = (.hooks[$ht][$idx].hooks // [])
            | if (.hooks[$ht][$idx].hooks | map(.command // "") | any(is_dup(.)))
              then
                # A duplicate (by dedup_marker) already exists. Rewrite it IN
                # PLACE only if it is a stale Loom-authored wrapper (recognized
                # by upgrade_marker / upgrade_exact) that differs from the
                # current command — never touch anything else (already-current,
                # or hand-written).
                # With a timeout set (#13959), a Loom-authored duplicate also
                # converges to it in place (added when missing, corrected when
                # stale) — the bound reaches already-provisioned installs, and
                # a hand-written duplicate never gains a field it did not have.
                .hooks[$ht][$idx].hooks |= map(
                    if is_dup(.command // "") then
                        (if is_stale_loom_wrapper(.command // "")
                         then .command = $cmd
                         else . end)
                        | (if ($tmo | length) > 0
                               and loom_authored(.command // "")
                               and ((.timeout // 0) != ($tmo | tonumber))
                           then .timeout = ($tmo | tonumber)
                           else . end)
                    else .
                    end
                )
              else .hooks[$ht][$idx].hooks += [new_entry]
              end
          end
        ' "$f" > "$tmp" 2>/dev/null; then
        mv "$tmp" "$f" 2>/dev/null || { rm -f "$tmp"; return 1; }
        return 0
    fi
    rm -f "$tmp"
    return 1
}

# ensure_project_hook_wiring <target> [settings_rel]
#
# Guarantee that a target repo which still carries per-repo `.loom/hooks/<name>`
# copies has the matching PROJECT-level `.claude/settings.json` entries that
# execute them (issue #4401). See "Why the project-level fallback exists" in the
# header for the full rationale; the short version:
#
#   copies present  → project-level entries run them; the user-scope wrapper
#                     defers (transition dedup) so each guard fires exactly once.
#   copies absent   → no-op; the machine-level user-scope wiring is the one path.
#
# Additive and idempotent: an operator's own hook entries are never touched, and
# an entry already present (matched by the `.loom/hooks/<name>` substring, which
# also covers the legacy pre-#3277 bare-relative form) is never duplicated. A new
# entry is the launcher command `_phook_project_cmd` emits (#15741), which
# resolves the project's worktree-aware root itself regardless of Claude Code's
# cwd; a bare `${CLAUDE_PROJECT_DIR}/.loom/hooks/<name>` entry an earlier Loom
# writer left is upgraded to it in place, again without a duplicate.
#
# Best-effort — never fatal. Returns 1 on a soft failure (jq missing, invalid
# existing JSON, unwritable path) so the caller can note it without aborting.
ensure_project_hook_wiring() {
    local target="${1:-}"
    local settings_rel="${2:-.claude/settings.json}"
    local settings="$target/$settings_rel"
    local hooks_dir="$target/.loom/hooks"

    # Publish resolved state on EVERY return path so the caller (and the test
    # suite) can VERIFY the outcome rather than trust a message (#4053 contract).
    # shellcheck disable=SC2034
    PROJECT_HOOKS_SETTINGS="$settings"
    # shellcheck disable=SC2034
    PROJECT_HOOKS_WIRED=0

    if [[ -z "$target" || ! -d "$target" ]]; then
        _phook_warn "project hook wiring: target '${target:-<unset>}' is not a directory."
        return 1
    fi

    # Post-Phase-6 (migrated / copy-free) repo: nothing to make reachable. The
    # user-scope wiring provisioned by provision_loom_hooks is the execution path.
    local have_copy=false i
    for i in "${!_PHOOK_NAMES[@]}"; do
        if [[ -f "$hooks_dir/${_PHOOK_NAMES[$i]}" ]]; then
            have_copy=true
            break
        fi
    done
    if [[ "$have_copy" != "true" ]]; then
        _phook_ok "no per-repo .loom/hooks/ copies — guards run from the machine checkout (no project entries needed)"
        return 0
    fi

    if ! command -v jq >/dev/null 2>&1; then
        _phook_warn "jq not available; cannot assert project-level hook entries in $settings."
        return 1
    fi

    if ! mkdir -p "$(dirname "$settings")" 2>/dev/null; then
        _phook_warn "could not create $(dirname "$settings"); skipping project hook wiring."
        return 1
    fi

    # Refuse to touch an existing file that is not valid JSON — a blind write
    # would clobber the consumer's project settings.
    if [[ -s "$settings" ]]; then
        if ! jq empty "$settings" >/dev/null 2>&1; then
            _phook_warn "$settings is not valid JSON; leaving it untouched."
            return 1
        fi
    else
        printf '{}\n' > "$settings" 2>/dev/null || {
            _phook_warn "could not initialize $settings."
            return 1
        }
    fi

    local soft_fail=0 wired=0
    for i in "${!_PHOOK_NAMES[@]}"; do
        local name="${_PHOOK_NAMES[$i]}"
        # Only wire a hook whose script is actually present on disk — a missing
        # copy (e.g. the #4041 vendored generic guard the installer deliberately
        # skips) must not get a dangling project-level entry.
        [[ -f "$hooks_dir/$name" ]] || continue
        local htype="${_PHOOK_TYPES[$i]}"
        local matcher="${_PHOOK_MATCHERS[$i]}"
        local tmo="${_PHOOK_TIMEOUTS[$i]}"
        # The launcher form (#15741) — see `_phook_project_cmd`. Nothing here
        # embeds the project path as text any more, so #6544's concern (a path
        # with a space word-split by `sh`) cannot arise: the command resolves
        # its root inside its own `bash -c` and quotes every use of it.
        local cmd
        cmd="$(_phook_project_cmd "$htype" "$name")"
        # The bare commands earlier Loom writers emitted for <name> — the quoted
        # form (#6544) and, before it, the unquoted one. They carried no
        # broken-install signal and, unquoted, broke on a spaced path; both are
        # upgraded in place to the launcher form. So are the earlier launcher
        # generations: pre-#16394 (`_phook_prior_project_cmd`, whose gate let a
        # dangling `.loom/hooks` symlink allow silently), #16394 (v0.20.78,
        # `_phook_prior_project_cmd_16394`, whose Git lookup ran in the hook's
        # cwd and whose JSON escaping left control characters unencoded),
        # #16679 (`_phook_prior_16679_project_cmd`, anchored to
        # CLAUDE_PROJECT_DIR but with the same unhardened escaping) and #16677
        # (`_phook_prior_16677_project_cmd`, hardened, but reading a dangling
        # link's target with a plain `readlink`, #16817), and #16817 (common
        # directory parent even in a separate-git-dir checkout, #18092). Passed as
        # COMPLETE commands and matched by equality (`_phook_merge_one`'s $9):
        # anything else that names the same script — the legacy pre-#3277
        # bare-relative `.loom/hooks/<name>`, the path under `bash`, with a
        # flag appended, a launcher edited by one byte — is the operator's own
        # entry, recognized as wiring the hook (so never duplicated) but never
        # rewritten.
        local bare_quoted bare_unquoted prior prior_16394 prior_16679 prior_16677 prior_16817
        # shellcheck disable=SC2016  # ${CLAUDE_PROJECT_DIR} is expanded by Claude Code, not bash
        bare_quoted='"${CLAUDE_PROJECT_DIR}/.loom/hooks/'"$name"'"'
        # shellcheck disable=SC2016
        bare_unquoted='${CLAUDE_PROJECT_DIR}/.loom/hooks/'"$name"
        prior="$(_phook_prior_project_cmd "$htype" "$name")"
        prior_16394="$(_phook_prior_project_cmd_16394 "$htype" "$name")"
        prior_16679="$(_phook_prior_16679_project_cmd "$htype" "$name")"
        prior_16677="$(_phook_prior_16677_project_cmd "$htype" "$name")"
        prior_16817="$(_phook_prior_16817_project_cmd "$htype" "$name")"
        local loom_forms
        loom_forms="$(jq -cn --arg q "$bare_quoted" --arg u "$bare_unquoted" --arg p "$prior" --arg p2 "$prior_16394" --arg p3 "$prior_16679" --arg p4 "$prior_16677" --arg p5 "$prior_16817" '[$q, $u, $p, $p2, $p3, $p4, $p5]')"
        if _phook_merge_one "$settings" "$htype" "$matcher" ".loom/hooks/$name" "$cmd" "defaults/hooks/" "" "$tmo" "$loom_forms"; then
            wired=$((wired + 1))
        else
            _phook_warn "failed to assert project-level entry for $name in $settings"
            soft_fail=1
        fi
    done

    # shellcheck disable=SC2034
    PROJECT_HOOKS_WIRED="$wired"
    _phook_ok "project-level hook entries asserted for $wired per-repo hook copy/copies -> $settings"
    return "$soft_fail"
}

# deprovision_loom_hooks [claude_dir]
#
# Remove Loom-owned guard-hook entries from the user-scope ~/.claude/settings.json
# — identified by the machine-level marker substring `/defaults/hooks/` in the
# command (the same MACHINE_HOOK_MARKER scaffolding.rs uses). Never touches a
# non-Loom hook. Backs up before mutating. Cleans up emptied matcher entries and
# hook-type arrays. Best-effort; never fatal.
#
# NOTE: a per-repo Loom UNINSTALL does NOT call this — the user-scope wiring is a
# single machine-level resource shared by every repo Loom is installed into
# (exactly like the ~/.local/bin/loom dispatcher and the user-scope skills from
# Phase 4 / #4261). A machine-level teardown is the correct caller.
deprovision_loom_hooks() {
    local claude_dir="${1:-$HOME/.claude}"
    local settings="$claude_dir/settings.json"

    command -v jq >/dev/null 2>&1 || return 0
    [[ -s "$settings" ]] || return 0
    jq empty "$settings" >/dev/null 2>&1 || {
        _phook_warn "$settings is not valid JSON; leaving it untouched."
        return 0
    }

    # Nothing Loom-owned to remove? Leave the file (and its mtime) alone.
    if ! jq -e '
        (.hooks // {}) | to_entries | any(.value[]?.hooks[]?.command // "" | contains("/defaults/hooks/"))
        ' "$settings" >/dev/null 2>&1; then
        return 0
    fi

    local backup backup_rc
    backup="$(_phook_backup_settings "$settings")"
    backup_rc=$?
    if [[ "$backup_rc" -eq 0 ]]; then
        _phook_ok "backed up settings -> $(basename "$backup")"
    elif [[ "$backup_rc" -eq 2 ]]; then
        _phook_ok "settings unchanged since last backup ($(basename "$backup")); skipping duplicate backup"
    fi

    local tmp
    tmp="$(mktemp 2>/dev/null)" || return 0
    if jq '
        if .hooks then
            .hooks |= (
                to_entries
                | map(
                    .value |= (
                        map(
                            .hooks |= map(select((.command // "") | contains("/defaults/hooks/") | not))
                        )
                        | map(select((.hooks | length) > 0))
                    )
                )
                | map(select((.value | length) > 0))
                | from_entries
            )
            | if (.hooks | length) == 0 then del(.hooks) else . end
        else . end
        ' "$settings" > "$tmp" 2>/dev/null; then
        mv "$tmp" "$settings" 2>/dev/null \
            && _phook_ok "removed Loom user-scope hook entries from $settings"
    else
        rm -f "$tmp"
    fi
    return 0
}
