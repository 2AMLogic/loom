#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — Bash write
# confinement across a SYMLINK inside the worktree (issue #17917).
#
# Usage: ./tests/hooks/test-guard-destructive-write-confinement-symlink.sh
#
# Why this suite exists: the worktree allows in the Bash write-confinement
# block are LEXICAL. A write target spelled inside a managed worktree, or
# under the inherited LOOM_WORKTREE_PATH pin, was allowed before the main-root
# gate ran -- but the kernel opens the PATH, so a symlink anywhere on it (a
# directory link `escape-link -> <main>`, or a link in the final component)
# moved the write into the main checkout. `printf x > escape-link/f` was
# allowed while the kernel created `<main>/f`. The guard now resolves the
# target's landing path and judges that against the main-root gate.
#
# Fixture: a real main checkout with two linked, sentinel-managed worktrees
# (make_wt_repo_two_linked_no_helper). issue-1 is the acting session's
# worktree and the pin; issue-2 is a peer. Every link under test lives INSIDE
# issue-1, which is what makes the lexical allow apply and the gap real.
#
# Shared fixtures, assertions and catastrophic-phrase payloads live in
# tests/hooks/lib/guard-destructive-harness.sh.

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

SYM_REPO=$(make_wt_repo_two_linked_no_helper)
SYM_WT1="$SYM_REPO/.loom/worktrees/issue-1"
SYM_PIN="LOOM_WORKTREE_PATH=$SYM_WT1"

mkdir -p "$SYM_WT1/src" "$SYM_REPO/node_modules/pkg" "$SYM_REPO/dist"
printf 'fixture\n' > "$SYM_REPO/README.fixture"
: > "$SYM_WT1/src/existing.txt"

# Directory links, landing in the MAIN CHECKOUT.
ln -s "$SYM_REPO" "$SYM_WT1/escape-abs"      # absolute target
ln -s ../../.. "$SYM_WT1/escape-rel"         # relative target
# File links (final component), landing in the MAIN CHECKOUT.
ln -s "$SYM_REPO/README.fixture" "$SYM_WT1/file-link"
ln -s file-link "$SYM_WT1/file-chain"       # link -> link -> main checkout
# The shape `loom-daemon worktree-link` provisions (loom-daemon/src/worktree_cli/link.rs).
ln -s "$SYM_REPO/node_modules" "$SYM_WT1/node_modules"
ln -s "$SYM_REPO/dist" "$SYM_WT1/dist-link"
# Links that must KEEP allowing: the same worktree, or outside the repository.
ln -s src "$SYM_WT1/self-link"
ln -s "$SYM_WT1/src" "$SYM_WT1/own-link"
# A link to the PEER worktree: cross-worktree, a documented design limit
# (#3719) without a pin; the #694 peer check with a valid one.
ln -s ../issue-2 "$SYM_WT1/peer-link"

SYM_BASE=$(mktemp -d 2>/dev/null)
SYM_BASE=$(cd "$SYM_BASE" && pwd -P)
SYM_SCRATCH="$SYM_BASE/scratch"
SYM_ALIAS="$SYM_BASE/alias-repo"
mkdir -p "$SYM_SCRATCH"
ln -s "$SYM_SCRATCH" "$SYM_WT1/tmp-link"
# The issue's row B: the same target through a link OUTSIDE every worktree.
ln -s "$SYM_REPO" "$SYM_ALIAS"

# assert_deny_tag_env DESC ENV_KV CMD TAG CWD -- pins WHICH deny fired by the
# decision log's rule tag. The user-facing reason is prose; the tag is the
# contract the acceptance criteria name.
assert_deny_tag_env() {
    local description="$1" env_kv="$2" cmd="$3" tag="$4" cwd="${5:-$TEST_REPO}"
    local log="$SYM_BASE/decision.jsonl" output
    TOTAL=$((TOTAL + 1))
    : > "$log"
    output=$(LOOM_GUARD_DECISION_LOG=1 LOOM_GUARD_DECISION_LOG_FILE="$log" \
        run_guard_env "$env_kv" "$cmd" "$cwd") || true
    if jq -es --arg tag "$tag" --slurpfile log "$log" \
        'length == 1 and .[0].hookSpecificOutput.permissionDecision == "deny" and ($log | map(.pattern)) == [$tag]' \
        <<< "$output" >/dev/null; then
        PASS=$((PASS + 1))
        echo "  PASS: $description"
    else
        FAIL=$((FAIL + 1))
        echo "  FAIL: $description"
        echo "       Command: $cmd (env: ${env_kv:-none}, cwd: $cwd)"
        echo "       Expected: deny with tag $tag"
        echo "       Got: $output and $(cat "$log")"
    fi
}

# assert_deny_reason_matches_env DESC ENV_KV CMD PATTERN CWD -- the env-aware
# sibling of the harness's assert_deny_reason_matches (which takes no env).
assert_deny_reason_matches_env() {
    local description="$1" env_kv="$2" cmd="$3" pattern="$4" cwd="${5:-$TEST_REPO}"
    local output reason
    TOTAL=$((TOTAL + 1))
    output=$(run_guard_env "$env_kv" "$cmd" "$cwd") || true
    reason=$(echo "$output" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null) || reason=""
    if echo "$output" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 && \
       echo "$reason" | grep -qE "$pattern"; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $description"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $description"
        echo -e "       Command: $cmd (env: ${env_kv:-none}, cwd: $cwd)"
        echo -e "       Expected: deny with reason matching /$pattern/"
        echo -e "       Got: $output"
    fi
}

decision() { jq -r '.hookSpecificOutput.permissionDecision // "allow"' <<<"$1" 2>/dev/null || echo allow; }

# edit_verdict PATH [PIN] -- the Edit/Write sibling's verdict on a Write to
# PATH (guard-worktree-paths.sh, which canonicalizes through
# loom_canonical_path, #4495). The Bash guard is judged against it for parity.
edit_verdict() {
    local path="$1" wt="${2:-}" out
    out=$(jq -n --arg p "$path" --arg c "$SYM_WT1" \
        '{tool_name:"Write",tool_input:{file_path:$p,content:"x"},cwd:$c}' |
        (cd "$SYM_WT1" && env -u LOOM_FORCE_SCOPE -u LOOM_WORKTREE_PATH -u LOOM_GUARD_WORKTREE_ISOLATION \
            ${wt:+LOOM_WORKTREE_PATH="$wt"} "$REPO_ROOT/defaults/hooks/guard-worktree-paths.sh" 2>&1)) || true
    decision "$out"
}

echo ""
echo -e "${YELLOW}=== Testing guard-destructive.sh: write confinement across a symlink (#17917) ===${NC}"
echo ""

echo -e "${YELLOW}--- #17917 rows A/B/C: a directory link INSIDE the pinned worktree (LOOM_WORKTREE_PATH = acting worktree) ---${NC}"
# =========================================================================
# Row A is the gap; rows B and C are the controls that already denied.
assert_deny_tag_env "#17917 row A: redirect through an ABSOLUTE-target directory link inside the pinned worktree denies" \
    "$SYM_PIN" 'printf x > escape-abs/out.txt' worktree-write-confinement "$SYM_WT1"
assert_deny_tag_env "#17917 row A: ...and through a RELATIVE-target link (ln -s ../../..)" \
    "$SYM_PIN" 'printf x > escape-rel/out.txt' worktree-write-confinement "$SYM_WT1"
assert_deny_tag_env "#17917 row A: the ABSOLUTE spelling of the same target denies" \
    "$SYM_PIN" "printf x > $SYM_WT1/escape-rel/out.txt" worktree-write-confinement "$SYM_WT1"
assert_deny_tag_env "#17917 row B (control): the same target through a link OUTSIDE every worktree still denies" \
    "$SYM_PIN" "printf x > $SYM_ALIAS/out.txt" worktree-write-confinement "$SYM_WT1"
assert_deny_tag_env "#17917 row C (control): the parent-relative spelling still denies" \
    "$SYM_PIN" 'printf x > ../../../escaped-output.txt' worktree-write-confinement "$SYM_WT1"

echo ""
echo -e "${YELLOW}--- every write idiom goes through the same gate ---${NC}"
# =========================================================================
assert_deny_tag_env "append (>>) through the link denies" \
    "$SYM_PIN" 'printf x >> escape-abs/out.txt' worktree-write-confinement "$SYM_WT1"
assert_deny_tag_env "tee through the link denies" \
    "$SYM_PIN" 'printf x | tee escape-abs/out.txt' worktree-write-confinement "$SYM_WT1"
assert_deny_tag_env "cp DESTINATION through the link denies" \
    "$SYM_PIN" 'cp src/existing.txt escape-abs/out.txt' worktree-write-confinement "$SYM_WT1"
assert_deny_tag_env "mv DESTINATION through the link denies" \
    "$SYM_PIN" 'mv src/existing.txt escape-abs/out.txt' worktree-write-confinement "$SYM_WT1"
assert_deny_tag_env "mkdir through the link denies" \
    "$SYM_PIN" 'mkdir -p escape-abs/newdir' worktree-write-confinement "$SYM_WT1"
assert_deny_tag_env "a mkdir target whose link is a deeper ANCESTOR of the path denies" \
    "$SYM_PIN" 'mkdir -p escape-rel/a/b/c' worktree-write-confinement "$SYM_WT1"

echo ""
echo -e "${YELLOW}--- file symlinks: the FINAL component is resolved too ---${NC}"
# =========================================================================
# _wt_physical_form() and physical_abs_path() resolve DIRECTORIES only, so a
# link to a file was left as an unresolved tail.
assert_deny_tag_env "redirect onto a FILE link to a main-checkout file denies" \
    "$SYM_PIN" 'printf x > file-link' worktree-write-confinement "$SYM_WT1"
assert_deny_tag_env "append onto a FILE link denies" \
    "$SYM_PIN" 'printf x >> file-link' worktree-write-confinement "$SYM_WT1"
assert_deny_tag_env "a CHAIN of file links (link -> link -> main checkout) denies" \
    "$SYM_PIN" 'printf x > file-chain' worktree-write-confinement "$SYM_WT1"
assert_deny_tag_env "tee onto a FILE link denies" \
    "$SYM_PIN" 'printf x | tee file-link' worktree-write-confinement "$SYM_WT1"
assert_deny_tag_env "cp onto a FILE link denies" \
    "$SYM_PIN" 'cp src/existing.txt file-link' worktree-write-confinement "$SYM_WT1"
assert_deny_tag_env "sed -i --follow-symlinks on a FILE link denies" \
    "$SYM_PIN" 'sed -i --follow-symlinks s/a/b/ file-link' worktree-write-confinement "$SYM_WT1"

echo ""
echo -e "${YELLOW}--- \`..\` through the link: the kernel resolves it PHYSICALLY ---${NC}"
# =========================================================================
# normalize_abs_path() pops `..` lexically, so `escape-rel/../<main-basename>/f`
# is spelled inside the worktree; the kernel lands it in the main checkout.
assert_deny_tag_env "'\${link}/../<main-basename>/f' denies (the raw \`..\` spelling is judged like the peer check judges it)" \
    "$SYM_PIN" "printf x > escape-rel/../${SYM_REPO##*/}/out.txt" worktree-write-confinement "$SYM_WT1"

echo ""
echo -e "${YELLOW}--- LOOM_WORKTREE_PATH UNSET: the same denials (no pin, no peer check, same gate) ---${NC}"
# =========================================================================
for _cmd in 'printf x > escape-abs/out.txt' 'printf x > escape-rel/out.txt' \
            'printf x | tee escape-abs/out.txt' 'cp src/existing.txt escape-abs/out.txt' \
            'mkdir -p escape-abs/newdir' 'printf x > file-link' "printf x > $SYM_WT1/escape-rel/out.txt"; do
    assert_deny_tag_env "pin unset: $_cmd denies" "" "$_cmd" worktree-write-confinement "$SYM_WT1"
done
assert_deny_tag_env "pin unset: '\${link}/../<main-basename>/f' denies" \
    "" "printf x > escape-rel/../${SYM_REPO##*/}/out.txt" worktree-write-confinement "$SYM_WT1"

echo ""
echo -e "${YELLOW}--- only adds denials: links that keep allowing ---${NC}"
# =========================================================================
sym_pin_state() { [[ -n "$1" ]] && echo "pin set" || echo "pin unset"; }

for _pin in "$SYM_PIN" ""; do
    _tag="$(sym_pin_state "$_pin")"
    assert_allow_env "$_tag: a link to a directory in the SAME worktree allows" \
        "$_pin" 'printf x > self-link/out.txt' "$SYM_WT1"
    assert_allow_env "$_tag: an absolute link to the same worktree allows" \
        "$_pin" 'printf x > own-link/out.txt' "$SYM_WT1"
    assert_allow_env "$_tag: a link to /tmp scratch, outside the repository, allows" \
        "$_pin" 'printf x > tmp-link/out.txt' "$SYM_WT1"
    assert_allow_env "$_tag: a plain in-worktree write allows" \
        "$_pin" 'printf x > src/out.txt' "$SYM_WT1"
    assert_allow_env "$_tag: a plain in-worktree mkdir allows" \
        "$_pin" 'mkdir -p src/newdir' "$SYM_WT1"
    assert_allow_env "$_tag: an in-worktree write under a not-yet-existing directory chain allows" \
        "$_pin" 'mkdir -p src/a/b && printf x > src/a/b/c.txt' "$SYM_WT1"
    assert_allow_env "$_tag: a literal /tmp scratch write allows (the #6684/#7945 macOS /var shape)" \
        "$_pin" "printf x > $SYM_SCRATCH/loom-17917.txt" "$SYM_WT1"
done

echo ""
echo -e "${YELLOW}--- symlinked-ancestor spelling of the repo (#4495 / 92415b2 sibling): the physical form stays inside a worktree ---${NC}"
# =========================================================================
# MAIN_ROOT is physical (`pwd -P`), so a target spelled through an alias of
# the repo resolves to the real worktree: not an escape.
assert_allow_env "pin set: a write inside the worktree, spelled through a symlinked ancestor of the repo, allows" \
    "$SYM_PIN" "printf x > $SYM_ALIAS/.loom/worktrees/issue-1/src/alias-out.txt" "$SYM_WT1"
assert_allow_env "pin unset: the same symlinked-ancestor spelling allows" \
    "" "mkdir -p $SYM_ALIAS/.loom/worktrees/issue-1/src/alias-newdir" "$SYM_WT1"
assert_deny_tag_env "pin unset: the main checkout spelled through the same ancestor still denies (pre-existing)" \
    "" "printf x > $SYM_ALIAS/alias-main.txt" worktree-write-confinement "$SYM_WT1"

echo ""
echo -e "${YELLOW}--- cross-worktree link: the documented design limit without a pin, the #694 peer deny with one ---${NC}"
# =========================================================================
assert_allow_env "pin unset: a link to a PEER worktree allows (cross-worktree writes, #3719)" \
    "" 'printf x > peer-link/out.txt' "$SYM_WT1"
assert_deny_tag_env "pin set: the same link denies as a peer write (#694), not as a main-checkout one" \
    "$SYM_PIN" 'printf x > peer-link/out.txt' worktree-write-confinement-peer "$SYM_WT1"

echo ""
echo -e "${YELLOW}--- worktree-link provisioned links (node_modules): parity with the Edit/Write hook ---${NC}"
# =========================================================================
# `loom-daemon worktree-link` symlinks node_modules / .mcp.json / linkPaths
# from each worktree into the main checkout. A Bash write through such a link
# lands in the main checkout's copy, shared by every worktree.
for _pin in "$SYM_PIN" ""; do
    _tag="$(sym_pin_state "$_pin")"
    assert_deny_tag_env "$_tag: a redirect into node_modules/ denies" \
        "$_pin" 'printf x > node_modules/pkg/out.txt' worktree-write-confinement "$SYM_WT1"
    assert_deny_tag_env "$_tag: a mkdir into node_modules/ denies" \
        "$_pin" 'mkdir -p node_modules/newpkg' worktree-write-confinement "$SYM_WT1"
    assert_deny_tag_env "$_tag: a cp into node_modules/ denies" \
        "$_pin" 'cp src/existing.txt node_modules/pkg/out.txt' worktree-write-confinement "$SYM_WT1"
    # The Edit/Write hook already denies the Write to the same path; the two
    # guards now read the same verdict.
    for _path in "$SYM_WT1/node_modules/pkg/out.txt" "$SYM_WT1/escape-abs/out.txt" "$SYM_WT1/file-link"; do
        _ev=$(edit_verdict "$_path" "${_pin#LOOM_WORKTREE_PATH=}")
        TOTAL=$((TOTAL + 1))
        if [[ "$_ev" == deny ]]; then
            PASS=$((PASS + 1)); echo "  PASS: $_tag: Edit/Write denies ${_path#$SYM_WT1/} (parity with the Bash deny)"
        else
            FAIL=$((FAIL + 1)); echo "  FAIL: $_tag: Edit/Write verdict on ${_path#$SYM_WT1/} is $_ev, expected deny"
        fi
    done
done

echo ""
echo -e "${YELLOW}--- the read-only-role dist/ carve-out (#6021) is judged on the landing path, like the direct spelling ---${NC}"
# =========================================================================
assert_deny_tag_env "LOOM_ROLE=builder: a link to <main>/dist denies" \
    "LOOM_ROLE=builder" 'printf x > dist-link/x' worktree-write-confinement "$SYM_WT1"
assert_allow_env "LOOM_ROLE=auditor: the same link allows (staging under dist/, as the direct spelling does)" \
    "LOOM_ROLE=auditor" 'printf x > dist-link/x' "$SYM_WT1"

echo ""
echo -e "${YELLOW}--- scoping: the deny lives under guards.worktreeIsolation, and its message names the landing path ---${NC}"
# =========================================================================
assert_allow_env "isolation opted out: the escaping write adds no deny" \
    "LOOM_GUARD_WORKTREE_ISOLATION=0" 'printf x > escape-abs/out.txt' "$SYM_WT1"
assert_deny_reason_matches_env "the deny reason names where the write lands and the in-worktree spelling it came from" \
    "$SYM_PIN" 'printf x > escape-rel/out.txt' \
    "write to '$SYM_REPO/out.txt' resolves to the main repository checkout .*a symlink on the path lands the write there.*'$SYM_WT1/escape-rel/out.txt'" \
    "$SYM_WT1"

echo ""
echo -e "${YELLOW}--- replacing a link is not writing through it ---${NC}"
# =========================================================================
# rename(2) and \`sed -i\` swap the directory entry; the link's target is left
# alone. A link ANCESTOR is followed all the same.
ln -s "$SYM_REPO/node_modules" "$SYM_WT1/dir-link"
for _pin in "$SYM_PIN" ""; do
    _tag="$(sym_pin_state "$_pin")"
    assert_allow_env "$_tag: mv ONTO a file link replaces the local entry" \
        "$_pin" 'mv src/existing.txt file-link' "$SYM_WT1"
    assert_allow_env "$_tag: mv OF a file link renames the local entry" \
        "$_pin" 'mv file-link src/renamed' "$SYM_WT1"
    assert_allow_env "$_tag: mv OF a directory link renames the local entry" \
        "$_pin" 'mv dir-link src/renamed-dir' "$SYM_WT1"
    assert_allow_env "$_tag: sed -i on a file link replaces the local entry" \
        "$_pin" 'sed -i s/a/b/ file-link' "$SYM_WT1"
    assert_deny_tag_env "$_tag: mv ONTO a directory link moves INTO the main checkout" \
        "$_pin" 'mv src/existing.txt dir-link' worktree-write-confinement "$SYM_WT1"
    assert_deny_tag_env "$_tag: mv OF 'dir-link/' follows the link" \
        "$_pin" 'mv dir-link/ src/moved' worktree-write-confinement "$SYM_WT1"
    assert_deny_tag_env "$_tag: mv through a link ancestor denies" \
        "$_pin" 'mv src/existing.txt escape-abs/README.fixture' worktree-write-confinement "$SYM_WT1"
    assert_deny_tag_env "$_tag: sed -i through a link ancestor denies" \
        "$_pin" 'sed -i s/a/b/ escape-abs/README.fixture' worktree-write-confinement "$SYM_WT1"
    assert_deny_tag_env "$_tag: a redirect after sed -i on the same link still denies" \
        "$_pin" 'sed -i s/a/b/ src/existing.txt > file-link' worktree-write-confinement "$SYM_WT1"
done

echo ""
echo -e "${YELLOW}--- \`..\` is resolved in traversal order: same-worktree spellings allow ---${NC}"
# =========================================================================
# A link to a directory two levels down, so lexical and physical \`..\` differ.
mkdir -p "$SYM_WT1/src/a/deep"
: > "$SYM_WT1/src/settings"
ln -s src/a/deep "$SYM_WT1/deep-link"
ln -s deep-link/../../settings "$SYM_WT1/settings-link"
for _pin in "$SYM_PIN" ""; do
    _tag="$(sym_pin_state "$_pin")"
    assert_allow_env "$_tag: \`..\` after a directory alias in the operand" \
        "$_pin" 'printf x > deep-link/../../settings' "$SYM_WT1"
    assert_allow_env "$_tag: \`..\` after a directory alias in a file link's target" \
        "$_pin" 'printf x > settings-link' "$SYM_WT1"
    assert_allow_env "$_tag: a \`cd\` argument's \`..\` is logical, as bash's cd is" \
        "$_pin" 'cd dir-link/.. && printf x > src/out.txt' "$SYM_WT1"
done

echo ""
echo -e "${YELLOW}--- cp/mv into a directory: the entry inside is what gets written ---${NC}"
# =========================================================================
mkdir -p "$SYM_REPO/shared" "$SYM_WT1/pkg" "$SYM_WT1/local"
: > "$SYM_WT1/cache"
ln -s "$SYM_WT1/local/cache" "$SYM_REPO/shared/cache"
ln -s "$SYM_REPO/shared" "$SYM_WT1/shared-link"        # entry links back in
ln -s "$SYM_REPO/README.fixture" "$SYM_WT1/pkg/cache"  # entry links out
for _pin in "$SYM_PIN" ""; do
    _tag="$(sym_pin_state "$_pin")"
    for _cmd in 'cp cache shared-link' 'cp cache shared-link/' 'cp cache shared-link/cache'; do
        assert_allow_env "$_tag: $_cmd lands in the worktree" "$_pin" "$_cmd" "$SYM_WT1"
    done
    for _cmd in 'cp cache pkg' 'cp cache pkg/' 'cp cache pkg/cache' 'cp src/existing.txt cache pkg'; do
        assert_deny_tag_env "$_tag: $_cmd writes through the entry" \
            "$_pin" "$_cmd" worktree-write-confinement "$SYM_WT1"
    done
    assert_allow_env "$_tag: mv into a directory replaces the entry" "$_pin" 'mv cache pkg/' "$SYM_WT1"
done

echo ""
echo -e "${YELLOW}--- options that replace a local link ---${NC}"
# =========================================================================
for _pin in "$SYM_PIN" ""; do
    _tag="$(sym_pin_state "$_pin")"
    for _cmd in 'cp --remove-destination cache file-link' 'cp --backup=simple cache file-link' \
        'cp --backup=off --backup=numbered cache file-link' 'cp --remove-destination cache pkg/' \
        'mv -T src/new dir-link' 'mv --no-target-directory src/new dir-link'; do
        VERSION_CONTROL=off assert_allow_env "$_tag: $_cmd replaces the local entry" "$_pin" "$_cmd" "$SYM_WT1"
    done
    for _cmd in 'cp -f cache file-link' 'cp -T cache file-link' 'cp --backup=none cache file-link' \
        'cp --remove-destination cache dir-link' 'mv -T src/new escape-abs/README.fixture'; do
        assert_deny_tag_env "$_tag: $_cmd still lands in the main checkout" \
            "$_pin" "$_cmd" worktree-write-confinement "$SYM_WT1"
    done
    for _cmd in 'cp --backup cache file-link' 'cp -b cache file-link'; do
        VERSION_CONTROL=off assert_deny_tag_env "$_tag: the effective backup policy is disabled" \
            "$_pin" "$_cmd" worktree-write-confinement "$SYM_WT1"
    done
done

echo ""
echo -e "${YELLOW}--- cp checks source link preservation for each destination entry ---${NC}"
ln -s cache "$SYM_WT1/source-link"
ln -s cache "$SYM_WT1/source link"
ln -s "$SYM_REPO/README.fixture" "$SYM_WT1/pkg/source-link"
for _pin in "$SYM_PIN" ""; do
    _tag="$(sym_pin_state "$_pin")"
    for _cmd in 'cp -a source-link file-link' 'cp -P source-link file-link' \
        'cp -La source-link file-link' 'cp -a source-link pkg/' "cp -P 'source link' file-link"; do
        assert_allow_env "$_tag: $_cmd copies a link into the local entry" "$_pin" "$_cmd" "$SYM_WT1"
    done
    for _cmd in 'cp -a cache file-link' 'cp -aL source-link file-link' \
        'cp -PH source-link file-link' 'cp -a source-link cache pkg/'; do
        assert_deny_tag_env "$_tag: $_cmd includes a write through the destination link" \
            "$_pin" "$_cmd" worktree-write-confinement "$SYM_WT1"
    done
done

echo ""
echo -e "${YELLOW}--- an explicit target directory is the destination ---${NC}"
# =========================================================================
mkdir -p "$SYM_WT1/out" "$SYM_WT1/package"
printf 'shared\n' > "$SYM_REPO/.mcp.fixture"
ln -s "$SYM_REPO/.mcp.fixture" "$SYM_WT1/.mcp.json"
: > "$SYM_WT1/package/settings"
ln -s "$SYM_REPO/README.fixture" "$SYM_WT1/out/settings"   # unrelated to --parents
for _pin in "$SYM_PIN" ""; do
    _tag="$(sym_pin_state "$_pin")"
    for _cmd in 'cp -t out .mcp.json' 'cp -tout .mcp.json' 'cp -ft out .mcp.json' \
        'cp --target-directory out .mcp.json' 'cp --target-directory=out .mcp.json' \
        'cp --parents package/settings out' 'cp --parents -t out package/settings'; do
        assert_allow_env "$_tag: $_cmd only reads through the source link" "$_pin" "$_cmd" "$SYM_WT1"
    done
    for _cmd in 'cp -t escape-abs cache' 'cp -tescape-abs cache' 'cp --target-directory=escape-abs cache' \
        'mv --target-directory escape-abs cache' 'cp -t pkg cache' 'cp -t pkg src/existing.txt cache' \
        'cp package/settings -t out'; do
        assert_deny_tag_env "$_tag: $_cmd writes into the main checkout" \
            "$_pin" "$_cmd" worktree-write-confinement "$SYM_WT1"
    done
done
mkdir -p "$SYM_WT1/out2"
ln -s "$SYM_REPO" "$SYM_WT1/out2/package"
for _pin in "$SYM_PIN" ""; do
    _tag="$(sym_pin_state "$_pin")"
    assert_deny_tag_env "$_tag: cp --parents through a linked parent in the destination denies" \
        "$_pin" 'cp --parents package/settings out2' worktree-write-confinement "$SYM_WT1"
done

echo ""
echo -e "${YELLOW}--- a \`..\` landing in the main checkout reaches the final gate ---${NC}"
# =========================================================================
mkdir -p "$SYM_SCRATCH/deep" "$SYM_REPO/sub/deep"
ln -s "$SYM_REPO/sub/deep" "$SYM_SCRATCH/into-main" # lexical outside, lands inside
ln -s "$SYM_SCRATCH/deep" "$SYM_REPO/out-of-main"   # lexical inside, lands outside
for _pin in "$SYM_PIN" ""; do
    _tag="$(sym_pin_state "$_pin")"
    assert_deny_tag_env "$_tag: spelled outside the repo, lands in the main checkout" \
        "$_pin" "printf x > $SYM_SCRATCH/into-main/../f" worktree-write-confinement "$SYM_WT1"
    # Characterization: the final gate only widens its lexical match.
    assert_deny_tag_env "$_tag: spelled in the main checkout, lands outside, still denies" \
        "$_pin" "printf x > $SYM_REPO/out-of-main/../f" worktree-write-confinement "$SYM_WT1"
done
LOOM_ROLE=auditor assert_allow_env "the dist/ carve-out applies to the landing path" \
    "$SYM_PIN" "printf x > $SYM_SCRATCH/into-main/../../dist/f" "$SYM_WT1"

echo ""
echo -e "${YELLOW}--- a source pattern names no destination entry ---${NC}"
# =========================================================================
mkdir -p "$SYM_WT1/globsrc" "$SYM_WT1/globout"
: > "$SYM_WT1/globsrc/sample.txt"
ln -s "$SYM_REPO/README.fixture" "$SYM_WT1/globout/*.txt" # a literal entry
for _pin in "$SYM_PIN" ""; do
    _tag="$(sym_pin_state "$_pin")"
    for _cmd in 'cp globsrc/*.txt globout' 'cp globsrc/sampl?.txt globout' \
        'cp globsrc/sample.[t]xt globout' 'cp globsrc/{sample,}.txt globout'; do
        assert_allow_env "$_tag: $_cmd does not name the literal entry" "$_pin" "$_cmd" "$SYM_WT1"
    done
    for _cmd in "cp 'globsrc/*.txt' globout" 'cp globsrc/"*".txt globout'; do
        assert_deny_tag_env "$_tag: $_cmd names the literal entry" \
            "$_pin" "$_cmd" worktree-write-confinement "$SYM_WT1"
    done
done

echo ""
echo -e "${YELLOW}--- repeat an archive copy of a shared link alongside a source glob ---${NC}"
mkdir -p "$SYM_WT1/configs" "$SYM_WT1/stage"
_stage_cmd='cp -a .mcp.json configs/*.json stage/'
for _pass in first second; do
    printf '{"pass":"%s"}\n' "$_pass" > "$SYM_WT1/configs/one.json"
    for _pin in "$SYM_PIN" ""; do
        _tag="$(sym_pin_state "$_pin")"
        assert_allow_env "$_tag: $_pass archive copy preserves the staged .mcp.json link" \
            "$_pin" "$_stage_cmd" "$SYM_WT1"
    done
    (cd "$SYM_WT1" && bash -c "$_stage_cmd")
    [[ "$(readlink "$SYM_WT1/stage/.mcp.json")" == "$SYM_REPO/.mcp.fixture" ]]
    cmp "$SYM_WT1/configs/one.json" "$SYM_WT1/stage/one.json"
    printf 'shared\n' | cmp - "$SYM_REPO/.mcp.fixture"
done
for _pin in "$SYM_PIN" ""; do
    _tag="$(sym_pin_state "$_pin")"
    for _cmd in 'cp -a .mcp.json * stage/' 'cp -a .mcp.json configs/$files stage/'; do
        assert_deny_tag_env "$_tag: $_cmd can expand to a separate option" \
            "$_pin" "$_cmd" worktree-write-confinement "$SYM_WT1"
    done
done

echo ""
echo -e "${YELLOW}--- cp -R and --parents preserve a source link ---${NC}"
# =========================================================================
mkdir -p "$SYM_WT1/lsrc" "$SYM_WT1/rout" "$SYM_WT1/pout/lsrc"
: > "$SYM_WT1/lsrc/real"
ln -s real "$SYM_WT1/lsrc/config"
ln -s "$SYM_REPO/README.fixture" "$SYM_WT1/rout/config"
ln -s "$SYM_REPO/README.fixture" "$SYM_WT1/pout/lsrc/config"
ln -s "$SYM_REPO/README.fixture" "$SYM_WT1/pout/lsrc/real"
for _pin in "$SYM_PIN" ""; do
    _tag="$(sym_pin_state "$_pin")"
    for _cmd in 'cp -R lsrc/config rout' 'cp --recursive lsrc/config rout' \
        'cp -a --parents lsrc/config pout' 'cp --parents -P lsrc/config pout' \
        'cp -R --parents lsrc/config pout'; do
        assert_allow_env "$_tag: $_cmd replaces the local link" "$_pin" "$_cmd" "$SYM_WT1"
    done
    for _cmd in 'cp -RL lsrc/config rout' 'cp -L -R lsrc/config rout' 'cp -R -H lsrc/config rout' \
        'cp -R lsrc/real pout/lsrc' 'cp -a --parents lsrc/real pout' \
        'cp --parents lsrc/config pout' 'cp -aL --parents lsrc/config pout'; do
        assert_deny_tag_env "$_tag: $_cmd writes through the destination link" \
            "$_pin" "$_cmd" worktree-write-confinement "$SYM_WT1"
    done
done

echo ""
echo -e "${YELLOW}--- a link that cannot be read fails closed ---${NC}"
# =========================================================================
# A readlink(1) that always fails, ahead of the real one on PATH.
mkdir -p "$SYM_BASE/noreadlink"
printf '#!/bin/sh\nexit 1\n' > "$SYM_BASE/noreadlink/readlink"
chmod +x "$SYM_BASE/noreadlink/readlink"
for _pin in "$SYM_PIN" ""; do
    _tag="$(sym_pin_state "$_pin")"
    for _cmd in 'printf x > self-link/out.txt' 'printf x > file-link' 'printf x > self-link/../out.txt'; do
        PATH="$SYM_BASE/noreadlink:$PATH" assert_deny_tag_env "$_tag: unreadable link: $_cmd" \
            "$_pin" "$_cmd" worktree-write-confinement "$SYM_WT1"
    done
    PATH="$SYM_BASE/noreadlink:$PATH" assert_allow_env "$_tag: a path with no link needs no readlink" \
        "$_pin" 'printf x > src/plain.txt' "$SYM_WT1"
done

echo ""
echo -e "${YELLOW}--- characterization: a link staged in the SAME command is not seen (#17922) ---${NC}"
# =========================================================================
# The guard judges the filesystem at hook time; the link does not exist yet.
# Tracked by the follow-up, not a silent gap: flip these when it lands.
assert_allow_env "#17922: 'ln -s <abs main> link' alone allows (not a scanned write idiom)" \
    "$SYM_PIN" "ln -s $SYM_REPO escape-staged1" "$SYM_WT1"
assert_allow_env "#17922: 'ln -s ../../.. link' alone allows" \
    "$SYM_PIN" 'ln -s ../../.. escape-staged2' "$SYM_WT1"
assert_allow_env "#17922: 'ln -s ../../.. link && printf x > link/f' in ONE command allows (row D)" \
    "$SYM_PIN" 'ln -s ../../.. escape-staged3 && printf x > escape-staged3/out.txt' "$SYM_WT1"

# Cleanup. The fixtures hold links into each other; rm -rf removes a link,
# never its target, so the order does not matter.
rm -rf "$SYM_REPO" "$SYM_BASE"

print_summary
