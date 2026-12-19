# Allocate the state directory for a unique fixture checkout. Only its creator
# removes it. Call with the same git and cwd as the Step 3 reader.
champion_test_state_dir() {
    local common key
    common=$(git rev-parse --path-format=absolute --git-common-dir) || return 1
    key=$(printf '%s\n' "$common" | sha256sum | cut -c1-12) || return 1
    (umask 077; mkdir -p /tmp/loom-champion) &&
        mkdir -m 700 "/tmp/loom-champion/$key" &&
        printf '/tmp/loom-champion/%s\n' "$key"
}

# Fixture for Step 3 suites testing gates downstream of an ordinary decision.
# The full producer/consumer protocol is exercised by test-champion-resync-waiver.sh.
champion_test_ordinary_pass() {
    local dir
    dir=$(mktemp -d "${CHAMPION_STATE_DIR:?}/pass-pr-$1.XXXXXXXX") || return 1
    printf '%s\n' "$2" > "$dir/head" &&
        printf 'ordinary %s\n' "$2" > "$dir/decision" &&
        printf '%s\n' "${dir##*.}"
}
