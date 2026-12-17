#!/usr/bin/env bash
# test-guard-vendored-superset.sh — the VENDORED guard carries every decision
# category of the canonical Repo Skills guard (issue #17469).
#
# defaults/hooks/guard-destructive-generic.sh is the guard the dispatcher
# falls back to, and in a dual-install repo it is the ONLY generic guard that
# runs: Repo Skills' installer unwires its own guard wherever Loom's
# dispatcher is wired. The dispatcher's probes only ever asked whether the
# canonical guard carries the Loom-side categories; nothing looked the other
# way, so the vendored copy silently fell behind upstream — the tmpfs
# build/scratch-dir category (Repo Skills repo#454) was missing from it until
# #17469 — and the fallback's "full destructive-command coverage" claim was
# false for every such repo.
#
# This suite is the forcing function for that direction:
#
#   1. CI form (no canonical guard in this checkout):
#        tests/hooks/test-guard-vendored-superset.sh
#      Every category in the pinned snapshot
#      tests/hooks/fixtures/guard-canonical-categories.txt must be carried by
#      the vendored guard. Deleting a category's deny()/ask() call sites from
#      the vendored file fails the run.
#   2. Re-pin form (a re-vendor or a Repo Skills bump):
#        LOOM_GUARD_SUPERSET_CANONICAL=<canonical guard> tests/hooks/test-guard-vendored-superset.sh
#      Also reads the canonical guard itself: a rule tag the snapshot does not
#      classify (a NEW upstream category) fails the run until it is
#      forward-ported or recorded as a known gap with its tracking issue.
#
# A category the vendored guard lacks may be recorded in the snapshot as
# `KNOWN-GAP #<issue>`. The exception is printed on every run and FAILS once
# the vendored guard carries the category (the row is then stale), so it can
# neither hide nor linger.
#
# The suite proves its own discriminating power before trusting a green run:
# a copy of the vendored guard with the tmpfs category deleted, and a
# canonical guard carrying an unclassified tag, must each fail the check.
#
# Portability: bash 3.2 clean (macOS stock). Needs awk and sed, nothing else.
#
# Exit 0 = pass; 1 = a missing category, an unclassified canonical tag, a
# stale known-gap row, or a failed self-test; 2 = usage / prerequisite.

set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$HERE/../.." && pwd)"
VENDORED="${LOOM_GUARD_OVERRIDE:-$REPO_ROOT/defaults/hooks/guard-destructive-generic.sh}"
SNAPSHOT="$HERE/fixtures/guard-canonical-categories.txt"
CANONICAL="${LOOM_GUARD_SUPERSET_CANONICAL:-}"

GREEN='\033[0;32m'
RED='\033[0;31m'
YELLOW='\033[1;33m'
NC='\033[0m'
PASS=0
FAIL=0
ok() { PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: $1"; }
no() { FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: $1"; [[ -n "${2:-}" ]] && echo -e "       $2"; }
note() { echo -e "  ${YELLOW}note${NC}: $1"; }

# ---------------------------------------------------------------------------
# Rule-tag extraction
# ---------------------------------------------------------------------------
# guard_rule_tags <guard-file> — prints one rule tag per line: the second
# argument of every deny()/ask() call site, i.e. the stable decision tag the
# site records (issue #3771). Grep-level on purpose, like
# scripts/check-guard-scan-contracts.sh: both guards write every decision
# call on ONE line. The two arguments are read with a small shell-word lexer
# rather than by counting quote characters, because a reason may carry an
# escaped quote or the dq-sq-dq apostrophe idiom, and a call may pass a third
# argument (the canonical guard's write-target-scan deny passes a context).
# Comment lines are skipped.
guard_rule_tags() {
    awk '
        function skip_dq(   c) {             # at a double quote: skip the span
            i++
            while (i <= n) {
                c = C[i]
                if (c == "\\") { i += 2; continue }
                if (c == DQ) { i++; return }
                if (substr(line, i, 2) == "$(") { skip_subst(); continue }
                i++
            }
        }
        function skip_sq() {                 # at a single quote: skip the span
            i++
            while (i <= n && C[i] != SQ) i++
            i++
        }
        function skip_subst(   depth, c) {   # at "$(": skip to its closing paren
            depth = 1; i += 2
            while (i <= n && depth > 0) {
                c = C[i]
                if (substr(line, i, 2) == "$(") { depth++; i += 2; continue }
                if (c == ")") { depth--; i++; continue }
                if (c == DQ) { skip_dq(); continue }
                if (c == SQ) { skip_sq(); continue }
                if (c == "\\") { i += 2; continue }
                i++
            }
        }
        function nextword(   start) {        # the next top-level shell word
            while (i <= n && C[i] ~ /[ \t\r\n]/) i++
            if (i > n) return ""
            start = i
            while (i <= n && C[i] !~ /[ \t\r\n]/) {
                if (C[i] == DQ) { skip_dq(); continue }
                if (C[i] == SQ) { skip_sq(); continue }
                if (substr(line, i, 2) == "$(") { skip_subst(); continue }
                if (C[i] == "\\") { i += 2; continue }
                i++
            }
            return substr(line, start, i - start)
        }
        # Lex the call that starts at the match: prints the tag argument, or
        # nothing when the line ends before the second argument closes.
        function lex_tag(   w1, w2) {
            n = length(line)
            split(line, C, "")
            i = RSTART + RLENGTH - 1
            w1 = nextword()
            w2 = nextword()
            if (w1 == "" || w2 == "") return ""
            # Strip the one pair of quotes that wraps the whole tag.
            if (w2 ~ /^".*"$/) w2 = substr(w2, 2, length(w2) - 2)
            else if (w2 ~ /^\047.*\047$/) w2 = substr(w2, 2, length(w2) - 2)
            return w2
        }
        BEGIN { DQ = sprintf("%c", 34); SQ = sprintf("%c", 39) }
        /^[ \t]*#/ { next }
        {
            line = $0
            if (!match(line, /(^|[^A-Za-z0-9_.-])(deny|ask)[ \t]+"/)) next
            tag = lex_tag()
            # A call whose arguments span lines: join continuation lines
            # until the tag argument closes (bounded, so a truncated file
            # cannot loop).
            for (joined = 0; tag == "" && joined < 12; joined++) {
                if ((getline nxt) <= 0) break
                line = line "\n" nxt
                tag = lex_tag()
            }
            if (tag != "") print tag
        }
    ' "$1"
}

# tag_static <tag> — the tag's static prefix: its text before the first `$`.
tag_static() { printf '%s' "${1%%\$*}"; }

# classify <tag> <keys> — prints the LONGEST key the tag belongs to: its
# static prefix equals the key, or starts with `<key>:` or `<key>-`. Prints
# nothing (rc 1) for an opaque tag (a variable at the call site) or one no
# key classifies.
classify() {
    local tag="$1" keys="$2" s k best=""
    s="$(tag_static "$tag")"
    [[ -n "$s" ]] || return 1
    while IFS= read -r k; do
        [[ -n "$k" ]] || continue
        if [[ "$s" == "$k" || "$s" == "$k":* || "$s" == "$k"-* ]]; then
            [[ ${#k} -gt ${#best} ]] && best="$k"
        fi
    done <<< "$keys"
    [[ -n "$best" ]] || return 1
    printf '%s' "$best"
}

# family <tag> <keys> — the category a tag names: classify() when a key
# matches, else the tag's own static prefix with a trailing `:` dropped (a
# category only this guard has).
family() {
    local f
    f="$(classify "$1" "$2")" && { printf '%s' "$f"; return 0; }
    f="$(tag_static "$1")"
    printf '%s' "${f%:}"
}

# ---------------------------------------------------------------------------
# The snapshot
# ---------------------------------------------------------------------------
# CATS   newline-separated rows: <category><TAB><target><TAB><status>
# OPAQUE newline-separated rows: <variable><TAB><target>
# KEYS   newline-separated classification keys (categories and targets)
CATS=""
OPAQUE=""
KEYS=""
PINNED=""

trim() { local s="$1"; s="${s#"${s%%[![:space:]]*}"}"; printf '%s' "${s%"${s##*[![:space:]]}"}"; }

snap_load() {
    local line raw row name target status
    CATS=""; OPAQUE=""; KEYS=""
    PINNED="$(sed -n 's|^#   \(2AMLogic/repo@[0-9a-f]*\).*(tag \(v[0-9.]*\))$|\1 (\2)|p' "$SNAPSHOT" | head -1)"
    while IFS= read -r raw || [[ -n "$raw" ]]; do
        # A known-gap row keeps its tracking issue, which the comment strip
        # below would otherwise eat (`#17472`).
        status=""
        if [[ "$raw" =~ KNOWN-GAP[[:space:]]+\#([0-9]+) ]]; then
            status="KNOWN-GAP"
            raw="${raw%%KNOWN-GAP*}"
        fi
        row="$(trim "${raw%%#*}")"
        [[ -n "$row" ]] || continue
        name="${row%%=*}"
        name="$(trim "$name")"
        target=""
        if [[ "$row" == *"="* ]]; then
            target="${row#*=}"
            target="$(trim "$target")"
        fi
        if [[ "$name" == '$'* ]]; then
            [[ "$target" =~ ^[A-Za-z0-9_.-]+$ && -z "$status" ]] || { echo "bad opaque row: $row" >&2; return 1; }
            OPAQUE+="$name"$'\t'"$target"$'\n'
            KEYS+="$target"$'\n'
        else
            if [[ "$status" == "KNOWN-GAP" ]]; then
                [[ "$name" =~ ^[A-Za-z0-9_.-]+$ && -z "$target" ]] || { echo "bad known-gap row: $row" >&2; return 1; }
                target="$name"
            else
                [[ "$name" =~ ^[A-Za-z0-9_.-]+$ && ( -z "$target" || "$target" =~ ^[A-Za-z0-9_.-]+$ ) ]] \
                    || { echo "bad category row: $row" >&2; return 1; }
                [[ -n "$target" ]] || target="$name"
            fi
            CATS+="$name"$'\t'"$target"$'\t'"$status"$'\n'
            KEYS+="$name"$'\n'"$target"$'\n'
        fi
    done < "$SNAPSHOT"
    [[ -n "$PINNED" && -n "$CATS" ]]
}

# ---------------------------------------------------------------------------
# The check
# ---------------------------------------------------------------------------
# superset_check <vendored> <canonical-or-empty> <label>
# Returns 0 when every snapshot category is carried by <vendored> and, when
# a canonical guard is given, every one of its rule tags is classified by the
# snapshot. Findings are printed; the caller counts them.
superset_check() {
    local vendored="$1" canonical="$2"
    local vtags ctags row c target status f found tag families="" problems=0
    vtags="$(guard_rule_tags "$vendored")"
    if [[ -z "$vtags" ]]; then
        echo "no deny()/ask() rule tags found in $vendored"
        return 1
    fi

    while IFS= read -r tag; do
        [[ -n "$tag" ]] || continue
        f="$(family "$tag" "$KEYS")"
        families+="$f"$'\n'
    done <<< "$vtags"

    while IFS=$'\t' read -r c target status; do
        [[ -n "$c" ]] || continue
        found=""
        if grep -Fxq -- "$target" <<< "$families"; then found=1; fi
        if [[ "$status" == "KNOWN-GAP" ]]; then
            if [[ -n "$found" ]]; then
                echo "stale known-gap row: the vendored guard now carries '$c'; delete the row"
                problems=$((problems + 1))
            else
                echo "known gap: vendored guard lacks '$c' (recorded, tracked by its issue)"
            fi
            continue
        fi
        if [[ -z "$found" ]]; then
            echo "vendored guard lacks canonical category '$c' (no rule tag classifies as '$target')"
            problems=$((problems + 1))
        fi
    done <<< "$CATS"

    while IFS=$'\t' read -r tag target; do
        [[ -n "$tag" ]] || continue
        if ! grep -Fxq -- "$target" <<< "$families"; then
            echo "vendored guard lacks opaque mapping target '$target' for canonical tag '$tag'"
            problems=$((problems + 1))
        fi
    done <<< "$OPAQUE"

    [[ -n "$canonical" ]] || { [[ "$problems" -eq 0 ]]; return; }

    ctags="$(guard_rule_tags "$canonical")"
    if [[ -z "$ctags" ]]; then
        echo "no deny()/ask() rule tags found in canonical guard $canonical"
        return 1
    fi
    # Every canonical rule tag must be classified by the snapshot.
    while IFS= read -r tag; do
        [[ -n "$tag" ]] || continue
        if [[ "$(tag_static "$tag")" == "" ]]; then
            row="$(printf '%s\n' "$OPAQUE" | awk -F'\t' -v t="$tag" '$1 == t { print $2; exit }')"
            [[ -n "$row" ]] && continue
            echo "unclassified canonical rule tag '$tag' (a variable at the call site): add it to the snapshot's opaque list"
            problems=$((problems + 1))
            continue
        fi
        if ! classify "$tag" "$(printf '%s\n' "$CATS" | awk -F'\t' '{ print $1 }')" >/dev/null; then
            echo "unclassified canonical rule tag '$tag': a NEW upstream category? forward-port it, or record it as KNOWN-GAP with its tracking issue"
            problems=$((problems + 1))
        fi
    done <<< "$ctags"
    # A snapshot category the canonical guard no longer emits is stale.
    while IFS=$'\t' read -r c target status; do
        [[ -n "$c" ]] || continue
        found=""
        while IFS= read -r tag; do
            [[ -n "$tag" ]] || continue
            f="$(classify "$tag" "$(printf '%s\n' "$CATS" | awk -F'\t' '{ print $1 }')")" || continue
            [[ "$f" == "$c" ]] && { found=1; break; }
        done <<< "$ctags"
        [[ -n "$found" ]] || echo "stale row: canonical guard no longer emits a '$c' rule tag (re-pin the snapshot)"
    done <<< "$CATS"
    [[ "$problems" -eq 0 ]]
}

# ---------------------------------------------------------------------------
[[ -r "$VENDORED" ]] || { echo "vendored guard not readable: $VENDORED" >&2; exit 2; }
[[ -r "$SNAPSHOT" ]] || { echo "snapshot not readable: $SNAPSHOT" >&2; exit 2; }
if [[ -n "$CANONICAL" && ! -r "$CANONICAL" ]]; then
    echo "LOOM_GUARD_SUPERSET_CANONICAL is set but not readable: $CANONICAL" >&2
    exit 2
fi

FIXTURE_PARENT="$(cd -- "${TMPDIR:-/tmp}" && pwd -P)" || exit 2
WORK="$(mktemp -d "${FIXTURE_PARENT%/}/loom-guard-superset.XXXXXX")" || exit 2
[[ "$WORK" == "${FIXTURE_PARENT%/}"/loom-guard-superset.* && -d "$WORK" &&
   -O "$WORK" && ! -L "$WORK" ]] || exit 2
: > "$WORK/.superset-fixture" || exit 2
cleanup() {
    if [[ -d "$WORK" && -O "$WORK" && ! -L "$WORK" && -f "$WORK/.superset-fixture" ]]; then
        rm -rf -- "$WORK"
    fi
}
trap cleanup EXIT

echo ""
echo -e "${YELLOW}=== vendored guard is a superset of the canonical guard's categories (#17469) ===${NC}"
echo ""

# --- 1. The snapshot parses and names its pinned upstream revision -----------
if snap_load; then
    ok "snapshot parses; pinned to $PINNED"
else
    no "snapshot does not parse: $SNAPSHOT"
fi
n_cats="$(printf '%s' "$CATS" | grep -c .)"
n_gaps="$(printf '%s' "$CATS" | awk -F'\t' '$3 == "KNOWN-GAP"' | grep -c .)"
if [[ "$n_cats" -ge 10 ]]; then
    ok "snapshot lists $n_cats canonical categories ($n_gaps recorded as known gaps)"
else
    no "snapshot lists only $n_cats categories; expected the full pinned inventory"
fi

# --- 2. Rule tags are extracted from the vendored guard ---------------------
n_vtags="$(guard_rule_tags "$VENDORED" | grep -c .)"
if [[ "$n_vtags" -ge 30 ]]; then
    ok "$n_vtags deny()/ask() rule tags read from the vendored guard"
else
    no "only $n_vtags rule tags read from the vendored guard (extraction is broken or the file is not the guard)"
fi
# A tag whose text is a variable at the call site must not be read as a
# category: the vendored guard has several, and the snapshot's opaque list
# is where they belong.
if guard_rule_tags "$VENDORED" | grep -qx 'ask:\$_PRINTENV_ASK'; then
    ok "extraction reads a variable-suffixed tag verbatim (ask:\$_PRINTENV_ASK)"
else
    no "extraction lost the variable-suffixed tag ask:\$_PRINTENV_ASK"
fi

# --- 3. The vendored guard carries every snapshot category ------------------
echo ""
out="$(superset_check "$VENDORED" "" )"
rc=$?
if [[ "$rc" -eq 0 ]]; then
    ok "vendored guard carries every canonical category in the snapshot"
else
    no "vendored guard is NOT a superset of the canonical guard's categories"
fi
while IFS= read -r line; do
    [[ -n "$line" ]] || continue
    case "$line" in
        "known gap: "*) note "$line" ;;
        *) echo -e "       $line" ;;
    esac
done <<< "$out"

# The category this issue is about, named explicitly: the check above already
# fails without it, and this row says which category went missing.
if guard_rule_tags "$VENDORED" | grep -q '^tmpfs-scratch-dir:'; then
    ok "vendored guard carries the tmpfs-scratch-dir category (repo#454)"
else
    no "vendored guard lacks the tmpfs-scratch-dir category (repo#454)"
fi

# --- 4. Re-pin form: read the canonical guard too ---------------------------
if [[ -n "$CANONICAL" ]]; then
    echo ""
    out="$(superset_check "$VENDORED" "$CANONICAL" )"
    rc=$?
    while IFS= read -r line; do
        [[ -n "$line" ]] || continue
        case "$line" in
            "known gap: "*) note "$line" ;;
            "stale row: "*) note "$line" ;;
            *) echo -e "       $line" ;;
        esac
    done <<< "$out"
    if [[ "$rc" -eq 0 ]]; then
        ok "every rule tag of the canonical guard is classified by the snapshot"
    else
        no "the canonical guard has a rule tag the snapshot does not classify"
    fi
fi

# --- 5. The check's own discriminating power -------------------------------
echo ""
echo -e "${YELLOW}--- self-test: the check fails when it must ---${NC}"

# A vendored copy with the tmpfs category's deny() call site deleted — the
# exact regression #17469 is about — must fail the CI-form check and name
# the category.
sed '/"tmpfs-scratch-dir:\$_tmpfs_name"/d' "$VENDORED" > "$WORK/no-tmpfs.sh" || exit 2
if cmp -s "$WORK/no-tmpfs.sh" "$VENDORED"; then
    no "self-test could not stage the regression (tmpfs deny() call site not found in the vendored guard)"
else
    out="$(superset_check "$WORK/no-tmpfs.sh" "" )"
    rc=$?
    if [[ "$rc" -ne 0 ]] && grep -q "lacks canonical category 'tmpfs-scratch-dir'" <<< "$out"; then
        ok "a vendored guard with the tmpfs category deleted FAILS the check, naming it"
    else
        no "a vendored guard with the tmpfs category deleted did not fail the check"
        echo -e "       $out"
    fi
fi

# A vendored copy that carries the recorded known gap must fail on the stale
# row, so an exception cannot linger after the forward-port lands.
awk '{ print } /"catastrophic:\$pattern"/ && !done { print "deny \"BLOCKED: self-test\" \"catastrophic-dequoted:$pattern\""; done = 1 }' \
    "$VENDORED" > "$WORK/gap-closed.sh" || exit 2
if grep -q 'catastrophic-dequoted' "$WORK/gap-closed.sh"; then
    out="$(superset_check "$WORK/gap-closed.sh" "" )"
    rc=$?
    if [[ "$rc" -ne 0 ]] && grep -q 'stale known-gap row' <<< "$out"; then
        ok "a vendored guard that closes the recorded known gap FAILS on the stale row"
    else
        no "a closed known gap did not fail on its stale row"
        echo -e "       $out"
    fi
else
    no "self-test could not stage the closed-gap fixture (catastrophic:\$pattern call site not found)"
fi

# A canonical guard with a tag the snapshot has never seen — a new upstream
# category — must fail the re-pin form. The stand-in canonical is one call
# site, so the only finding is the one being staged.
printf '%s\n' 'deny "BLOCKED: self-test" "brand-new-upstream-category:x"' > "$WORK/new-upstream.sh" || exit 2
out="$(superset_check "$VENDORED" "$WORK/new-upstream.sh" )"
rc=$?
if [[ "$rc" -ne 0 ]] && grep -q "unclassified canonical rule tag 'brand-new-upstream-category:x'" <<< "$out"; then
    ok "a canonical guard with an unclassified rule tag FAILS the re-pin form"
else
    no "an unclassified canonical rule tag did not fail the re-pin form"
    echo -e "       $out"
fi

# The canonical tag is a variable, so its mapping must point to a family
# the vendored guard actually emits.
printf '%s\n' 'deny "BLOCKED: self-test" "$gh_body_rule"' > "$WORK/opaque-canonical.sh" || exit 2
guard_rule_tags "$VENDORED" | awk '$0 !~ /^gh-comment-body-literal-at($|[:-])/ {
    print "deny \"BLOCKED: self-test\" \"" $0 "\""
}' > "$WORK/no-opaque-target.sh" || exit 2
out="$(superset_check "$WORK/no-opaque-target.sh" "$WORK/opaque-canonical.sh")"
rc=$?
if [[ "$rc" -ne 0 ]] && grep -Fq "lacks opaque mapping target 'gh-comment-body-literal-at'" <<< "$out"; then
    ok "a canonical variable tag with a missing vendored mapping target FAILS the check"
else
    no "a missing vendored mapping target did not fail the check"
    echo -e "       $out"
fi

# ...and a tag that merely names a new SUB-CASE of a known category is not a
# new category: it must pass (the snapshot's other categories are reported
# as stale for a one-line stand-in, which is a note, not a failure).
printf '%s\n' 'deny "BLOCKED: self-test" "force-op:some-new-sub-case"' > "$WORK/new-subcase.sh" || exit 2
if superset_check "$VENDORED" "$WORK/new-subcase.sh" self >/dev/null; then
    ok "a new sub-case tag of a known category passes the re-pin form"
else
    no "a new sub-case tag of a known category failed the re-pin form"
fi

# An opaque tag the snapshot's opaque list does not name must fail too.
printf '%s\n' 'deny "BLOCKED: self-test" "$SOME_NEW_RULE"' > "$WORK/new-opaque.sh" || exit 2
out="$(superset_check "$VENDORED" "$WORK/new-opaque.sh" )"
rc=$?
if [[ "$rc" -ne 0 ]] && grep -q "unclassified canonical rule tag '\$SOME_NEW_RULE'" <<< "$out"; then
    ok "an unlisted opaque canonical rule tag FAILS the re-pin form"
else
    no "an unlisted opaque canonical rule tag did not fail the re-pin form"
    echo -e "       $out"
fi

# The classification rules the check rests on, pinned one by one.
classify_case() { # <description> <tag> <expected>
    local got
    got="$(classify "$2" "$KEYS")" || got="<unclassified>"
    if [[ "$got" == "$3" ]]; then ok "$1"; else no "$1" "expected '$3', got '$got'"; fi
}
classify_case "a ':' sub-case tag classifies to its category" "force-op:undecodable" "force-op"
classify_case "a '-' variant tag classifies to its category" "worktree-write-confinement-peer" "worktree-write-confinement"
classify_case "a variable-suffixed tag classifies by its static prefix" "tmpfs-scratch-dir:\$_tmpfs_name" "tmpfs-scratch-dir"
classify_case "the longest category wins" "catastrophic-dequoted:\$pattern" "catastrophic-dequoted"
classify_case "an exact tag is its own category" "git-read-tree" "git-read-tree"

echo ""
echo "========================================="
echo -e "Results: ${PASS} passed, ${FAIL} failed"
echo "========================================="
[[ "$FAIL" -eq 0 ]] || exit 1
