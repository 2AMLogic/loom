#!/usr/bin/env bash
# Load Quick Install's hook step without running install.sh's interactive entry
# point. The caller sources guard-probes.sh and provides the logging functions.
source <(sed -n -e '/^canonical_guard_present() {/,/^}/p' \
    -e '/^install_hooks_and_cli() {/,/^}/p' "$REPO_ROOT/install.sh") || return 1
declare -F canonical_guard_present install_hooks_and_cli >/dev/null || {
    echo "Could not load the Quick Install hook functions from $REPO_ROOT/install.sh" >&2
    return 1
}
