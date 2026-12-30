#!/usr/bin/env bash
# The canonical probe definition lives in defaults/hooks/guard-destructive.sh.
# Refresh the source-only library after changing the block (#17473):
#   sed '/^# End of shared canonical guard probes[.]$/q' defaults/hooks/guard-destructive.sh > defaults/scripts/lib/guard-probes.sh

# Fixed strings checked in order. Every marker is required. The search/jq
# capability has two markers because either flag family can be masked alone.
LOOM_CANONICAL_GUARD_MARKERS=(
    # Version marker for the Repo Skills curl-pipe false-positive fix (#4041).
    'repo#29'
    # Decision tag for Loom's Bash write-confinement check (#4894).
    'worktree-write-confinement'
    # Regex alternations used by the gh search and jq argument masking fix
    # (#5916). Both must match to cover both kinds of quoted flag values.
    '--comment|--search'
    '--arg|--argjson'
    # Stable tag for the hard deny on a literal @path in gh comment bodies
    # (#5974). The related comment/edit checks ship with the same rule family.
    'gh-comment-body-literal-at'
)

_canonical_guard_compatible() {
    local guard="$1" marker
    [[ -n "$guard" && -r "$guard" ]] || return 1
    for marker in "${LOOM_CANONICAL_GUARD_MARKERS[@]}"; do
        grep -qF -- "$marker" "$guard" 2>/dev/null || return 1
    done
    return 0
}

# True when <root>'s Repo Skills guard is reached through a symlink. Linked mode
# commits `.claude/skills/repo` as a link, so which guard it reaches, if any, is
# a property of the machine and not of the commit (#17668).
_canonical_guard_linked() {
    local path="$1" part
    for part in .claude skills repo hooks guard-destructive.sh; do
        path+="/$part"
        [[ -L "$path" ]] && return 0
    done
    return 1
}

# True when an installer may leave the vendored guard out of <root>: the Repo
# Skills guard there is compatible, and is a copy rather than a link.
_canonical_guard_replaces_vendored() {
    ! _canonical_guard_linked "$1" &&
        _canonical_guard_compatible "$1/.claude/skills/repo/hooks/guard-destructive.sh"
}

# When sourced from the extracted library, verify an incoming dispatcher
# carries these exact rules without executing any of its code.
_guard_dispatcher_matches_probes() {
    [[ -f "$1" && -r "$1" ]] &&
        cmp -s "${BASH_SOURCE[0]}" <(sed '/^# End of shared canonical guard probes[.]$/q' "$1")
}
# End of shared canonical guard probes.

# Preserve the predicate-only interface for installers from earlier revisions.
if [[ "${BASH_SOURCE[0]}" != "$0" ]]; then
    return 0
fi

# Fail-open: any unexpected error resolves to allow (exit 0), never breaks the
# tool call or wedges Claude Code in a retry loop.
trap 'exit 0' ERR

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd 2>/dev/null || echo ".")"

# Resolve the consuming repo's root, so CANONICAL_GUARD (below) points at the
# right `.claude/skills/repo/hooks/...` regardless of WHERE this dispatcher
# itself lives. One rule, in lib/repo-root.sh (#16397):
#
#   - $LOOM_PROJECT_ROOT, when the hook wiring resolved it. Both wirings pass
#     it: the project-level settings.json entry / hook-wiring.sh, and the
#     user-scope wrapper (provision-hooks.sh, Epic #3835 Phase 5, #4262) that
#     runs this dispatcher from the shared checkout for a consuming repo.
#   - else the cwd's git root.
#
# Never SCRIPT_DIR/../..: that is the repo root only for a project-level
# copy-mode install — the shared checkout for machine-level wiring, and the
# Loom payload for a linked install. With no root at all (not a git checkout,
# no env), the cwd is the best remaining guess for the consuming repo.
#
# VENDORED_GUARD is always a SCRIPT_DIR-relative sibling — correct in every
# layout, since guard-destructive-generic.sh ships alongside this dispatcher.
# shellcheck source=/dev/null
source "$SCRIPT_DIR/../scripts/lib/repo-root.sh" 2>/dev/null || true
CANONICAL_ROOT="$(_find_guard_root 2>/dev/null || echo "${LOOM_PROJECT_ROOT:-$PWD}")"
CANONICAL_GUARD="$CANONICAL_ROOT/.claude/skills/repo/hooks/guard-destructive.sh"
# Vendored copy of the canonical guard, shipped by Loom for standalone repos.
VENDORED_GUARD="$SCRIPT_DIR/guard-destructive-generic.sh"

# Sets GUARD_SETTING to guards.<key>, as JSON text, from the guard root's
# .loom-project/project.json, else .loom/config.json; the first file that has
# the key decides, and a file that is not exactly one valid JSON document is
# skipped. Empty when no file sets it. The text match only saves the jq fork in
# repos that never name the key; a key spelled with JSON escapes is therefore
# not recognized (#17680).
#
# `jq -s` prints nothing unless the whole file parses. /dev/null is its stdin
# because the hook event on ours belongs to the engine.
_guard_setting() {
    local key="$1" cfg text
    GUARD_SETTING=""
    for cfg in "$CANONICAL_ROOT/.loom-project/project.json" "$CANONICAL_ROOT/.loom/config.json"; do
        [[ -f "$cfg" && -r "$cfg" ]] || continue
        text=""
        { IFS= read -r -d '' text < "$cfg"; } 2>/dev/null || true
        [[ "$text" == *"\"$key\""* ]] || continue
        GUARD_SETTING="$(jq -rs --arg key "$key" 'select(length == 1) | .[0].guards | objects
            | select(has($key)) | .[$key] | tojson' \
            "$cfg" </dev/null 2>/dev/null)" || GUARD_SETTING=""
        [[ -z "$GUARD_SETTING" ]] || return 0
    done
    return 0
}

# guards.denyCommands (#18087): the repository's own deny rules, checked before
# any engine is chosen, so they hold for the Rust guard, the bash guards and the
# fallback between them. A match denies; no match leaves the call to the guard
# that would have decided it, so a rule can only add a denial. It is in this
# script, not loom-daemon, because it must hold when no usable daemon does.
# Reference: defaults/docs/guard-hooks.md, "Repo-owned deny rules".
#
# Once a config file names the key, anything that stops the check from finishing
# denies. Nothing here may reach the ERR trap, which allows.
LOCAL_DENY_MAX_RULES=32
LOCAL_DENY_MAX_PATTERN=512
LOCAL_DENY_TIMEOUT=5

# The check could not be completed. Returns (carry on to the guard) only under
# the same environment-only way out as a broken guard install. Builtins only:
# reporting a failure must not depend on, or wait for, another program.
_local_deny_failed() {
    local msg="guards.denyCommands could not be checked: $1"
    echo "[loom] BROKEN LOCAL GUARD RULES: $msg" >&2
    [[ "${LOOM_GUARD_WIRING_FAILOPEN:-0}" != "1" ]] || return 0
    msg="BLOCKED: $msg. Every command is denied until this is fixed; fix the file, or set LOOM_GUARD_WIRING_FAILOPEN=1 in the environment that starts the session."
    msg="${msg//\\/\\\\}"
    msg="${msg//\"/\\\"}"
    msg="${msg//[[:cntrl:]]/ }"
    printf '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"%s"}}\n' "$msg"
    exit 0
}

# Sets LOCAL_DENY_TEXT to the content of a policy file. Returns 1 when there is
# no such file, and 2 when there may be one and it cannot be read: that is not
# the same as having no rules.
_local_deny_read() {
    local cfg="$1" dir="${1%/*}" opened=0
    LOCAL_DENY_TEXT=""
    [[ ! -d "$dir" || -x "$dir" ]] || return 2
    [[ -e "$cfg" || -L "$cfg" ]] || return 1
    [[ -f "$cfg" ]] || return 2
    # opened stays 0 when the redirection itself fails.
    { opened=1; IFS= read -r -d '' LOCAL_DENY_TEXT || true; } 2>/dev/null < "$cfg" || true
    [[ "$opened" -eq 1 ]] || return 2
    return 0
}

# Sets LOCAL_DENY_RULES to the rules as one JSON array, from the first config
# file that has the key (as _guard_setting picks), and LOCAL_DENY_FILE to that
# file. Empty when no file has it. Returns 1 with LOCAL_DENY_ERROR set.
_local_deny_load() {
    local cfg out rc
    LOCAL_DENY_RULES="" LOCAL_DENY_FILE="" LOCAL_DENY_ERROR=""
    for cfg in "$LOCAL_DENY_ROOT/.loom-project/project.json" "$LOCAL_DENY_ROOT/.loom/config.json"; do
        rc=0
        _local_deny_read "$cfg" || rc=$?
        [[ "$rc" -ne 1 ]] || continue
        if [[ "$rc" -ne 0 ]]; then
            LOCAL_DENY_ERROR="$cfg exists or may exist, and cannot be read (check the permissions on it and its directory, and that it is a regular file)"
            return 1
        fi
        [[ "$LOCAL_DENY_TEXT" == *'"denyCommands"'* ]] || continue
        LOCAL_DENY_FILE="$cfg"
        out="$(jq -rs --argjson max "$LOCAL_DENY_MAX_RULES" --argjson len "$LOCAL_DENY_MAX_PATTERN" '
            def rule: type == "object" and (keys == ["pattern", "reason"])
                and (.pattern | type == "string" and length > 0 and length <= $len
                    and (test("[\n\r\u0000]") | not) and (test("\\\\[1-9]") | not))
                and (.reason | type == "string" and length > 0);
            if length != 1 then "invalid"
            else (.[0] | objects | .guards | objects | select(has("denyCommands")) | .denyCommands)
                | if . == null then "[]"
                  elif type == "array" and length <= $max and all(.[]; rule) then tojson
                  else "invalid" end
            end' "$cfg" </dev/null 2>/dev/null)" || out="invalid"
        if [[ "$out" == "invalid" ]]; then
            LOCAL_DENY_ERROR="jq is unavailable, or $cfg is not one valid JSON document whose guards.denyCommands is a list of at most $LOCAL_DENY_MAX_RULES {pattern, reason} objects (pattern: one line, at most $LOCAL_DENY_MAX_PATTERN characters, no backreference)"
            return 1
        fi
        # A file with the text but not the key leaves the decision to the next.
        [[ -n "$out" ]] || continue
        [[ "$out" == "[]" ]] || LOCAL_DENY_RULES="$out"
        return 0
    done
    return 0
}

# Prints "allow", or "deny <index>" for the first rule that matches the command
# on stdin's hook event; prints nothing when it cannot tell. Each line of the
# command is matched on its own, after backslash-newline continuations are
# joined. grep -E without backreferences does not backtrack.
_local_deny_match() {
    local command pattern i=0 rc
    command="$(printf '%s' "$INPUT" | jq -rs 'select(length == 1) | .[0].tool_input.command
        | strings | split("\\\n") | join("") | "x" + .' 2>/dev/null)" || return 0
    [[ -n "$command" ]] || return 0
    command="${command#x}"
    while IFS= read -r pattern; do
        rc=0
        printf '%s\n' "$command" | LC_ALL=C grep -a -E -e "$pattern" >/dev/null 2>&1 || rc=$?
        case "$rc" in
            0) echo "deny $i"; return 0 ;;
            1) i=$((i + 1)) ;;
            *) echo "badpattern $i"; return 0 ;;
        esac
    done < <(printf '%s' "$LOCAL_DENY_RULES" | jq -r '.[].pattern' 2>/dev/null)
    # "allow" only when every rule was in fact read and tried.
    [[ "$i" == "$(printf '%s' "$LOCAL_DENY_RULES" | jq -r 'length' 2>/dev/null)" ]] && echo allow
    return 0
}

# Everything that runs another program for the check. Prints one line: "allow",
# "deny <response JSON>" or "fail <why>".
_local_deny_evaluate() {
    local verdict index reason response
    _local_deny_load || { echo "fail $LOCAL_DENY_ERROR"; return 0; }
    [[ -n "$LOCAL_DENY_RULES" ]] || { echo allow; return 0; }
    verdict="$(_local_deny_match)"
    case "$verdict" in
        allow) echo allow ;;
        "deny "*)
            index="${verdict#deny }"
            reason="$(printf '%s' "$LOCAL_DENY_RULES" | jq -r --argjson i "$index" '.[$i].reason' 2>/dev/null)" || reason=""
            response="$(jq -nc --arg reason "BLOCKED by this repository's guards.denyCommands rule $((index + 1)): ${reason:-no reason given} (set in ${LOCAL_DENY_FILE#"$LOCAL_DENY_ROOT/"})" \
                '{hookSpecificOutput: {hookEventName: "PreToolUse",
                    permissionDecision: "deny", permissionDecisionReason: $reason}}' 2>/dev/null)" || response=""
            if [[ -n "$response" ]]; then
                echo "deny $response"
            else
                echo "fail rule $((index + 1)) in $LOCAL_DENY_FILE matched, and jq could not write the response"
            fi
            ;;
        "badpattern "*)
            echo "fail rule $((${verdict#badpattern } + 1)) in $LOCAL_DENY_FILE is not a valid extended regular expression"
            ;;
        *) echo "fail the command in the hook event could not be read and matched" ;;
    esac
    return 0
}

# _local_deny_evaluate under one deadline. Returns its status, 137 when the
# deadline killed it. `set -m` gives the worker and the timer a process group
# each, so killing a group takes every program it started; both are reaped
# before this returns. No `timeout`: macOS has none.
_local_deny_bounded() (
    exec 2>/dev/null
    set -m
    _local_deny_evaluate &
    worker=$!
    (sleep "$LOCAL_DENY_TIMEOUT"; kill -KILL -- "-$worker") >/dev/null &
    timer=$!
    rc=0
    wait "$worker" || rc=$?
    kill -KILL -- "-$timer" || true
    wait "$timer" || true
    exit "$rc"
)

_local_deny_check() {
    local cfg rc out="" named=0
    # The repository's main checkout. A root supplied by the wiring is trusted
    # as is; otherwise ask git for the checkout, which is not the parent of the
    # git directory when the metadata is stored separately.
    LOCAL_DENY_ROOT="${LOOM_PROJECT_ROOT:-}"
    [[ -n "$LOCAL_DENY_ROOT" ]] || LOCAL_DENY_ROOT="$(_find_main_checkout_root 2>/dev/null)" || LOCAL_DENY_ROOT="$CANONICAL_ROOT"
    # Builtins only, so a repository that never names the key starts nothing.
    for cfg in "$LOCAL_DENY_ROOT/.loom-project/project.json" "$LOCAL_DENY_ROOT/.loom/config.json"; do
        rc=0
        _local_deny_read "$cfg" || rc=$?
        [[ "$rc" -ne 1 ]] || continue
        if [[ "$rc" -ne 0 || "$LOCAL_DENY_TEXT" == *'"denyCommands"'* ]]; then
            named=1
            break
        fi
    done
    [[ "$named" -eq 1 ]] || return 0
    INPUT="$(cat 2>/dev/null)" || INPUT=""
    rc=0
    out="$(_local_deny_bounded)" || rc=$?
    [[ "$rc" -eq 0 ]] || out=""
    case "$out" in
        allow) ;;
        "deny "*)
            printf '%s\n' "${out#deny }"
            exit 0
            ;;
        "fail "*) _local_deny_failed "${out#fail }" ;;
        *) _local_deny_failed "the check did not finish within ${LOCAL_DENY_TIMEOUT}s" ;;
    esac
    return 0
}

# Hand the call to a bash guard. INPUT is set once stdin has been consumed, by
# the check above or the Rust guard; until then the guard reads the hook event
# from ours. Unset first: an INPUT in the session's environment is not the hook
# event.
unset INPUT
_local_deny_check
_run_bash_guard() {
    [[ -n "${INPUT+set}" ]] || exec bash "$1"
    printf '%s' "$INPUT" | bash "$1" || exit $?
    exit 0
}

# guards.engine (#17242): which guard decides. Unset or "rust" is the Rust
# guard linked into loom-daemon, in every repo, Repo Skills installed or not.
# "bash" selects the bash guard below, and so does any other value, since only
# someone opting out sets one ("shadow" is Repo Skills' word for bash deciding
# with Rust beside it, which the vendored guard does by itself). The
# environment wins over the config, Repo Skills' name for the variable over
# ours, as for every guard toggle the two share.
#
# Exit 10 is the only proof that the Rust guard decided: older builds, a usage
# error, a panic, unreadable input and the binary's own deadline all exit 0 or
# crash (loom-daemon/src/guard_shadow.rs, DECIDED_EXIT). Anything else runs the
# bash guard, never an allow.
# requires-daemon: guard optional   #17242 — a missing or older binary never exits 10, so the bash guard decides.
ENGINE="${REPO_GUARD_ENGINE:-${LOOM_GUARD_ENGINE:-}}"
if [[ -z "$ENGINE" ]]; then
    _guard_setting engine
    ENGINE="${GUARD_SETTING//\"/}"
fi
case "$ENGINE" in
    "" | null | rust)
        DAEMON="${LOOM_DAEMON_SELF_BIN:-loom-daemon}"
        if command -v "$DAEMON" >/dev/null 2>&1; then
            [[ -n "${INPUT+set}" ]] || INPUT="$(cat 2>/dev/null)" || INPUT=""
            RC=0
            DECISION="$(printf '%s' "$INPUT" | "$DAEMON" guard bash 2>/dev/null)" || RC=$?
            if [[ "$RC" -eq 10 ]]; then
                [[ -z "$DECISION" ]] || printf '%s\n' "$DECISION"
                exit 0
            fi
        fi
        ;;
esac
# From here a bash guard decides, so a Repo Skills guard must not hand the call
# to its own Rust engine because the same setting or variable names one.
[[ "$ENGINE" == shadow ]] || export REPO_GUARD_ENGINE=bash

# guards.genericGuard: "vendored" (#17633) prefers the bash guard Loom ships to
# a compatible Repo Skills guard, when a bash guard decides. Loom's own checkout
# sets it: that tree develops guard-destructive-generic.sh, the only bash guard
# that records guard.verdict and guard.shadow spans. Any other value leaves the
# selection below as it was. Consulted only when there is a choice: a repo
# without Repo Skills reads nothing.
_generic_guard_pinned_vendored() {
    _guard_setting genericGuard
    [[ "$GUARD_SETTING" == '"vendored"' ]]
}
_vendored_guard_usable() {
    [[ -f "$VENDORED_GUARD" && -r "$VENDORED_GUARD" && -s "$VENDORED_GUARD" ]]
}
# A vendored engine that is empty, only comments or cut short can exit 0 without
# checking anything, so it must carry every marker to displace the canonical one.
if [[ -r "$CANONICAL_GUARD" && -f "$VENDORED_GUARD" ]] \
    && _generic_guard_pinned_vendored \
    && _canonical_guard_compatible "$VENDORED_GUARD"; then
    _run_bash_guard "$VENDORED_GUARD"
fi

# The readability check in the predicate keeps standalone Loom repos on the
# no-grep path (#3687).
if _canonical_guard_compatible "$CANONICAL_GUARD"; then
    _run_bash_guard "$CANONICAL_GUARD"
fi

if _vendored_guard_usable; then
    _run_bash_guard "$VENDORED_GUARD"
fi

# Rust did not decide and neither bash guard can run (#17668). An allow here
# would look exactly like a guard that ran and approved, so deny, as hook-wiring.sh does for a missing hook
# (#7761), with the same environment-only way out. The text is fixed and free of
# quotes and backslashes, so it needs neither jq nor escaping.
if [[ -e "$CANONICAL_GUARD" ]]; then
    PROBLEM="the Repo Skills guard (.claude/skills/repo) is unreadable or lacks a check Loom requires"
elif _canonical_guard_linked "$CANONICAL_ROOT"; then
    PROBLEM="the Repo Skills link (.claude/skills/repo) leads to no guard on this machine"
else
    PROBLEM="there is no Repo Skills guard (.claude/skills/repo)"
fi
MSG="No generic command guard can run in this checkout: $PROBLEM, and Loom's own copy (guard-destructive-generic.sh, next to guard-destructive.sh) is missing, empty or unreadable. Repair, from a terminal in the main checkout: run .loom/scripts/resync-installed.sh, then commit .loom/hooks/guard-destructive-generic.sh if this repository tracks .loom/hooks. If the file is there but unreadable, make it readable (chmod +r). If .loom/hooks is a link, resync changes nothing: the machine-level Loom install it leads to is damaged. From the Loom source, run install.sh --host --root DIR --channel NAME, with the link_root and channel recorded in .loom/install-metadata.json, and follow what it reports."
echo "[loom] BROKEN GUARD INSTALL: $MSG" >&2
if [[ "${LOOM_GUARD_WIRING_FAILOPEN:-0}" == "1" ]]; then
    printf '{"systemMessage":"%s"}\n' "Commands are running unguarded (LOOM_GUARD_WIRING_FAILOPEN=1). $MSG"
else
    printf '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"%s"}}\n' \
        "BLOCKED: $MSG To allow commands until then, set LOOM_GUARD_WIRING_FAILOPEN=1 in the environment that starts the session."
fi
exit 0
