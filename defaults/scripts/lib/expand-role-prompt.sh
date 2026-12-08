#!/usr/bin/env bash
# expand-role-prompt.sh — Shared `/loom:<role> [args]` expander supporting
# `LOOM_PROMPT_PROFILE=minimal|stock` across shell-based runtime adapters
# (`spawn-claude.sh`, `spawn-codex.sh`, `spawn-freehand.sh`, issue #17331).

loom_expand_role_prompt() {
    local prompt="$1"
    local repo_root="$2"
    local profile="${LOOM_PROMPT_PROFILE:-stock}"

    if [[ "$prompt" != /loom:* ]]; then
        printf '%s' "$prompt"
        return 0
    fi

    local rest="${prompt#/loom:}"
    local role="${rest%%[[:space:]]*}"
    local args=""
    if [[ "$rest" == *[[:space:]]* ]]; then
        args="${rest#*[[:space:]]}"
        # Trim leading/trailing horizontal whitespace
        args="${args#"${args%%[![:space:]]*}"}"
        args="${args%"${args##*[![:space:]]}"}"
    fi

    role="$(printf '%s' "$role" | tr '[:upper:]_' '[:lower:]-')"
    case "$role" in
        issue-curator) role="curator" ;;
        code-review-specialist|ratification-ee|ratification-market) role="judge" ;;
        development-worker) role="builder" ;;
        pr-fixer) role="doctor" ;;
    esac

    local candidate=""
    if [[ "$profile" == "minimal" ]]; then
        for p in \
            "$repo_root/.loom/roles-minimal/$role.md" \
            "$repo_root/defaults/roles-minimal/$role.md"; do
            if [[ -f "$p" ]]; then
                candidate="$p"
                break
            fi
        done
    fi

    if [[ -z "$candidate" ]]; then
        for p in \
            "$repo_root/.loom/roles/$role.md" \
            "$repo_root/defaults/roles/$role.md"; do
            if [[ -f "$p" ]]; then
                candidate="$p"
                break
            fi
        done
    fi

    if [[ -z "$candidate" ]]; then
        printf '%s' "$prompt"
        return 0
    fi

    python3 - "$candidate" "$args" <<'PY'
import pathlib, sys
text = pathlib.Path(sys.argv[1]).read_text(encoding="utf-8")
print(text.replace("$ARGUMENTS", sys.argv[2]), end="")
PY
}
