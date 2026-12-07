#!/usr/bin/env bash
# Compare the cwd emitted by each production scanner. The marker commands are
# parser input only. An operand-less cd follows HOME only when it is a real
# directory (#16990), so every HOME fixture below lives under one temp tree.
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

fx=$(mktemp -d)
trap 'rm -rf "$fx"' EXIT
mkdir -p "$fx/home" "$fx/local" "$fx/first" "$fx/last" "$fx/saved" "$fx/a/b"
start=$fx/start
fixture_home=$fx/home
unknown=$'\016LOOM_UNKNOWN_CWD'
sep=$'\037'
passed=0
failed=0

check_cwd() {
    local command=$1 expected=$2 write force stash
    command=${command//@FX@/$fx}
    expected=${expected//@FX@/$fx}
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
check_cwd 'HOME=@FX@/local true; cd' "$fixture_home"
check_cwd 'HOME=@FX@/local cd' @FX@/local
check_cwd 'HOME=@FX@/first HOME=@FX@/last cd' @FX@/last
check_cwd 'HOME=@FX@/local cd $HOME' "$fixture_home"
check_cwd 'HOME=$(pwd) true && cd' "$fixture_home"
check_cwd 'HOME=@FX@/local cd; cd' "$fixture_home"
check_cwd 'HOME=@FX@/saved; HOME=@FX@/local true; cd' @FX@/saved
check_cwd 'export HOME=@FX@/saved; HOME=@FX@/local cd; cd' @FX@/saved
check_cwd 'HOME=@FX@/saved >/dev/null; cd' @FX@/saved
check_cwd 'HOME=@FX@/saved >/dev/null OTHER=ok; cd' @FX@/saved
check_cwd 'cd -Q @FX@/other' "$start"
check_cwd 'cd "-LPQ" @FX@/other' "$start"
check_cwd 'cd -LP @FX@/other' @FX@/other
check_cwd 'cd -Pe @FX@/other' "$unknown"
check_cwd 'cd -@ @FX@/other' "$unknown"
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
check_cwd 'cd @FX@/other</dev/null' @FX@/other
check_cwd 'cd @FX@/other>/dev/null' @FX@/other
check_cwd 'cd @FX@/other 2>&1' @FX@/other
check_cwd 'cd</dev/null @FX@/other' @FX@/other
# A quoted or escaped operator is data, not a redirection.
# The tracker keeps an operand's quotes and escapes as written, so the expected
# cwd is the relative operand text appended verbatim to the start directory.
check_cwd 'cd "a>b"' "$start/\"a>b\""
check_cwd "cd 'a<b'" "$start/'a<b'"
check_cwd 'cd a\>b' "$start/a\\>b"

# The effective home changes with the shell variable (#16990): an append is
# followed, an unset or unprovable one is UNKNOWN.
check_cwd 'HOME=@FX@/a; HOME+=/b; cd' @FX@/a/b
check_cwd 'HOME=@FX@/a HOME+=/b cd' "$unknown"
check_cwd 'HOME+=/b; cd' "$unknown"
check_cwd 'unset HOME; cd' "$unknown"
check_cwd 'unset -v HOME; cd' "$unknown"
# An assignment word ends at an unquoted redirection, glued or not.
check_cwd 'HOME=@FX@/saved</dev/null; cd' @FX@/saved
check_cwd 'HOME=@FX@/saved>/dev/null; cd' @FX@/saved
check_cwd 'HOME=@FX@/saved </dev/null; cd' @FX@/saved
check_cwd 'X=$(cat</dev/null); HOME=@FX@/saved; cd' @FX@/saved
# A bare cd to a HOME that exists but is not a directory fails and leaves the
# working directory where it was, so the commands after it run there. Real
# files and directories. A HOME that does not exist is unproven: the cd fails,
# unless an earlier command of the line creates it, so the cwd is UNKNOWN.
fs=$fx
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
fixture_home=$fx/home
check_cwd "HOME=$fs/file; cd" "$start"
check_cwd "HOME=$fs/dir; cd" "$fs/dir"
check_cwd "HOME=$fs/file cd" "$start"
check_cwd "HOME=$fs/missing; cd" "$unknown"
check_cwd "HOME=$fs/missing cd" "$unknown"
fixture_home=$fs/missing
check_cwd 'cd' "$unknown"
fixture_home=$fs/home
# Every spelling of the HOME variable name unsets it, so the bare cd is unproven.
for spelling in HOME '"HOME"' "'HOME'" '\HOME' 'H""OME'; do
    check_cwd "unset $spelling; cd" "$unknown"
    check_cwd "unset -v $spelling; cd" "$unknown"
done
# An operand that cannot be read statically may name HOME, so it is unproven.
check_cwd 'V=HOME; unset $V; cd' "$unknown"
check_cwd 'unset `echo HOME`; cd' "$unknown"
check_cwd 'unset HO*; cd' "$unknown"
# The unset command word may be quoted, escaped or glued to a redirection.
for cw in '\unset' '"unset"' 'un\set' 'u"n"set' "u'n'set"; do
    check_cwd "$cw HOME; cd" "$unknown"
    check_cwd "$cw -v HOME; cd" "$unknown"
done
check_cwd 'unset</dev/null HOME; cd' "$unknown"
check_cwd 'unset -v</dev/null HOME; cd' "$unknown"
check_cwd 'unset HOME </dev/null; cd' "$unknown"
check_cwd 'builtin unset HOME; cd' "$unknown"
check_cwd 'command unset HOME; cd' "$unknown"
check_cwd 'time unset HOME; cd' "$unknown"
check_cwd "eval 'unset HOME'; cd" "$unknown"
check_cwd 'eval unset HOME; cd' "$unknown"
check_cwd 'C=unset; $C HOME; cd' "$unknown"
check_cwd 'printf -v HOME /root; cd' "$unknown"
check_cwd 'if true; then unset HOME; fi; cd' "$unknown"
check_cwd 'f() { unset HOME; }; f; cd' "$unknown"
# A $HOME READ is not a rebinding: the cd still lands in the fixture home.
check_cwd 'echo $HOME; cd' "$fixture_home"
# Declaration options may be +-prefixed and the declared name may be quoted:
# neither is a spelling the variable map tracks, so HOME is UNPROVEN.
check_cwd 'declare +x HOME=/root; cd' "$unknown"
check_cwd 'typeset +x HOME=/root; cd' "$unknown"
check_cwd 'declare +i HOME=/root; cd' "$unknown"
check_cwd 'export "HOME"=/root; cd' "$unknown"
# Controls: a +-option declaration the map resolves, and declarations that do
# not rebind HOME, still resolve to a concrete directory.
check_cwd 'declare +x HOME=@FX@/local; cd' "@FX@/local"
check_cwd 'export HOME; cd' "$fixture_home"
check_cwd 'readonly HOME; cd' "$fixture_home"
# A HOME assignment behind a leading redirection is performed by bash too.
check_cwd '>/dev/null HOME=@FX@/saved; cd' "$unknown"
check_cwd '2>/dev/null HOME=/tmp; cd' "$unknown"
# A directory without the search bit fails the cd too, but permissions are
# runtime state: UNKNOWN rather than followed (skipped where chmod cannot bite).
mkdir "$fs/noenter"
chmod 000 "$fs/noenter"
if [ ! -x "$fs/noenter" ]; then
    fixture_home=$fs/noenter
    check_cwd 'cd' "$unknown"
    fixture_home=$fx/home
    check_cwd "HOME=$fs/noenter; cd" "$unknown"
    check_cwd "HOME=$fs/noenter cd" "$unknown"
fi
chmod 755 "$fs/noenter"

printf 'Passed: %d  Failed: %d\n' "$passed" "$failed"
(( failed == 0 ))
