#!/usr/bin/env bash
# Load Quick Install's hook step without running install.sh's interactive entry
# point. The caller provides the logging functions.
source <(sed -n -e '/^stale_bash_guard_is_removable() {/,/^}/p' \
    -e '/^install_hooks_and_cli() {/,/^}/p' "$REPO_ROOT/install.sh") || return 1
declare -F stale_bash_guard_is_removable install_hooks_and_cli >/dev/null || {
    echo "Could not load the Quick Install hook functions from $REPO_ROOT/install.sh" >&2
    return 1
}
