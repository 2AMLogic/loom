# Fixture for Step 3 suites testing gates downstream of an ordinary decision.
# The full producer/consumer protocol is exercised by test-champion-resync-waiver.sh.
champion_test_ordinary_pass() {
    local key dir
    key=$(git rev-parse --path-format=absolute --git-common-dir | sha256sum | cut -c1-12)
    dir=$(mktemp -d "${TMPDIR:?}/loom-champion-$key-pr-$1.XXXXXXXX") || return 1
    printf '%s\n' "$2" > "$dir/head" &&
        printf 'ordinary %s\n' "$2" > "$dir/decision" &&
        printf '%s\n' "${dir##*.}"
}
