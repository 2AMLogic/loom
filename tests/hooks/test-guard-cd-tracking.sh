#!/usr/bin/env bash
# Compare the cwd emitted by each production scanner. The marker commands are
# parser input only. None of the fixture paths needs to exist.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
guard=${LOOM_GUARD_OVERRIDE:-"$root/defaults/hooks/guard-destructive-generic.sh"}

# Load the scanners and their awk fragments without running the hook entry
# point. The shell functions contain awk functions with their own closing
# braces, so stop at the end of the quoted awk program and its shell brace.
# shellcheck disable=SC1090
source <(awk '
    /^_(HASLIVESUBST|QSPLIT|CDEXPAND|CDQUOTE|CDWORD|VARRESOLVE|MASKGT|MASKWS|MASKHEREDOC)_AWK=/ { fragment = 1 }
    fragment { print; if ($0 == "\047") fragment = 0; next }
    /^_run_awk_prog\(\) \{/ { runner = 1 }
    runner { print; if ($0 == "}") runner = 0; next }
    /^(parse_force_ops|resolve_stash_cwd|_extract_write_targets_scan)\(\) \{/ { scanner = 1 }
    scanner { print; if ($0 == "}" && prev == "    }\047") scanner = 0; prev = $0 }
' "$guard")

start=/fixture/start
fixture_home=/fixture/home
unknown=$'\016LOOM_UNKNOWN_CWD'
sep=$'\037'
passed=0
failed=0

check_cwd() {
    local command=$1 expected=$2 write force stash
    write=$(HOME="$fixture_home" _extract_write_targets_scan "$command; : >/dev/null" "$start")
    force=$(HOME="$fixture_home" parse_force_ops "$command; git push --dry-run --force-with-lease" "$start")
    stash=$(HOME="$fixture_home" resolve_stash_cwd "$command; pwd" "$start")
    # The command under test can emit redirections of its own.
    write=${write##*$'\n'}
    if [[ $write == "$expected$sep/dev/null" && $force == "$expected$sep@HEAD@" && $stash == "$expected" ]]; then
        passed=$((passed + 1))
    else
        printf 'FAIL %s\n  expected cwd %q\n  write %q\n  force %q\n  stash %q\n' \
            "$command" "$expected" "$write" "$force" "$stash" >&2
        failed=$((failed + 1))
    fi
}

for word in '-' '"-"' "'-'" '\-' "-''"; do
    check_cwd "cd -- $word" "$unknown"
done
check_cwd 'cd "-"' "$unknown"
check_cwd 'HOME=/fixture/local true; cd' "$fixture_home"
check_cwd 'HOME=/fixture/local cd' /fixture/local
check_cwd 'HOME=/fixture/first HOME=/fixture/last cd' /fixture/last
check_cwd 'HOME=/fixture/local cd $HOME' "$fixture_home"
check_cwd 'HOME=$(pwd) true && cd' "$fixture_home"
check_cwd 'HOME=/fixture/local cd; cd' "$fixture_home"
check_cwd 'HOME=/fixture/saved; HOME=/fixture/local true; cd' /fixture/saved
check_cwd 'export HOME=/fixture/saved; HOME=/fixture/local cd; cd' /fixture/saved
check_cwd 'HOME=/fixture/saved >/dev/null; cd' /fixture/saved
check_cwd 'HOME=/fixture/saved >/dev/null OTHER=ok; cd' /fixture/saved
check_cwd 'cd -Q /fixture/other' "$start"
check_cwd 'cd "-LPQ" /fixture/other' "$start"
check_cwd 'cd -LP /fixture/other' /fixture/other
check_cwd 'cd -Pe /fixture/other' "$unknown"
check_cwd 'cd -@ /fixture/other' "$unknown"
check_cwd 'cd -- -Q' "$start/-Q"
check_cwd 'cd "$options" -Q' "$unknown"
# An unquoted redirection operator ends the word without whitespace (#16990).
check_cwd 'cd </dev/null' "$fixture_home"
check_cwd 'cd</dev/null' "$fixture_home"
check_cwd 'cd>/dev/null' "$fixture_home"
check_cwd 'cd>>/dev/null' "$fixture_home"
check_cwd 'cd -P</dev/null' "$fixture_home"
check_cwd 'cd -P>/dev/null' "$fixture_home"
check_cwd 'cd 2>/dev/null' "$fixture_home"
check_cwd 'cd -</dev/null' "$unknown"
check_cwd 'cd -- -</dev/null' "$unknown"
check_cwd 'cd /fixture/other</dev/null' /fixture/other
check_cwd 'cd /fixture/other>/dev/null' /fixture/other
check_cwd 'cd /fixture/other 2>&1' /fixture/other
check_cwd 'cd</dev/null /fixture/other' /fixture/other
# A quoted or escaped operator is data, not a redirection.
# The tracker keeps an operand's quotes and escapes as written, so the expected
# cwd is the relative operand text appended verbatim to the start directory.
check_cwd 'cd "a>b"' "$start/\"a>b\""
check_cwd "cd 'a<b'" "$start/'a<b'"
check_cwd 'cd a\>b' "$start/a\\>b"

# The effective home changes with the shell variable (#16990): an append is
# followed, an unset or unprovable one is UNKNOWN.
check_cwd 'HOME=/fixture/a; HOME+=/b; cd' /fixture/a/b
check_cwd 'HOME=/fixture/a HOME+=/b cd' "$unknown"
check_cwd 'HOME+=/b; cd' "$unknown"
check_cwd 'unset HOME; cd' "$unknown"
check_cwd 'unset -v HOME; cd' "$unknown"
# An assignment word ends at an unquoted redirection, glued or not.
check_cwd 'HOME=/fixture/saved</dev/null; cd' /fixture/saved
check_cwd 'HOME=/fixture/saved>/dev/null; cd' /fixture/saved
check_cwd 'HOME=/fixture/saved </dev/null; cd' /fixture/saved
check_cwd 'X=$(cat</dev/null); HOME=/fixture/saved; cd' /fixture/saved
# A bare cd to a HOME that exists but is not a directory fails and leaves the
# working directory where it was, so the commands after it run there. Real
# files and directories: the fixtures above never touch the filesystem.
fs=$(mktemp -d)
trap 'rm -rf "$fs"' EXIT
mkdir "$fs/dir"
: >"$fs/file"
: >"$fs/it's"
fixture_home=$fs/file
check_cwd 'cd' "$start"
check_cwd 'cd 2>/dev/null' "$start"
fixture_home=$fs/it\'s
check_cwd 'cd' "$start"
fixture_home=$fs/dir
check_cwd 'cd' "$fs/dir"
fixture_home=/fixture/home
check_cwd "HOME=$fs/file; cd" "$start"
check_cwd "HOME=$fs/dir; cd" "$fs/dir"
check_cwd "HOME=$fs/file cd" "$start"

printf 'Passed: %d  Failed: %d\n' "$passed" "$failed"
(( failed == 0 ))
