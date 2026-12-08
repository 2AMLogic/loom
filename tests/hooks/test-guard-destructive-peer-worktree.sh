#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — peer-worktree
# separation (Repo Skills repo#694) and opaque interpreter-heredoc writes
# (Repo Skills repo#722), both forward-ported from rjwalters/repo@96c5b0cc
# (tag v0.27.3) for Loom #16442.
#
# Usage: ./tests/hooks/test-guard-destructive-peer-worktree.sh
#
# Why this suite exists: the generic copy is the FALLBACK every consumer runs
# once Repo Skills 0.27.x "deferral-heals" its own guard out (repo#733), and
# it had silently fallen behind the guard it was vendored from — two
# fail-closed denies a dispatch host relies on (one sweep's Bash write landing
# in a sibling sweep's worktree; a python/perl/ruby/node heredoc writing into
# the main checkout) had become silent ALLOWS. The payload table below is the
# operator-recorded five-payload measurement from the #16442 filing, pinned so
# the copy cannot fall behind silently again.
#
# Shared fixtures, assertions and catastrophic-phrase payloads live in
# tests/hooks/lib/guard-destructive-harness.sh.

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

# assert_deny_reason_matches_env DESC ENV_KW CMD PATTERN CWD -- the env-aware
# sibling of the harness's assert_deny_reason_matches (which takes no env).
# Pins WHICH deny fired: a peer-worktree payload that merely falls through to
# the generic main-checkout deny would pass assert_deny_env while the #694
# check was dead.
assert_deny_reason_matches_env() {
    local description="$1"; local env_kv="$2"; local cmd="$3"; local pattern="$4"; local cwd="${5:-$TEST_REPO}"
    TOTAL=$((TOTAL + 1))
    local output reason
    output=$(run_guard_env "$env_kv" "$cmd" "$cwd") || true
    reason=$(echo "$output" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null)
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

# =========================================================================
echo -e "${YELLOW}--- Peer-worktree separation (repo#694) + opaque heredoc writes (repo#722), #16442 ---${NC}"
# =========================================================================
#
# Fixture: a REAL two-linked-worktree checkout (make_wt_repo_two_linked_
# no_helper) -- issue-1 is the acting session's assigned worktree and the
# LOOM_WORKTREE_PATH pin; issue-2 is the PEER, i.e. another sweep's worktree
# on the same dispatch host. Both carry the .loom-managed sentinel.

PEER_REPO=$(make_wt_repo_two_linked_no_helper)
PEER_WT1="$PEER_REPO/.loom/worktrees/issue-1"
PEER_WT2="$PEER_REPO/.loom/worktrees/issue-2"
PEER_PIN="LOOM_WORKTREE_PATH=$PEER_WT1"
mkdir -p "$PEER_WT2/src" "$PEER_WT1/src"

echo ""
echo -e "${YELLOW}--- The #16442 five-payload table (LOOM_WORKTREE_PATH = acting worktree) ---${NC}"
# =========================================================================
# The filing's table, asserting the Repo-Skills (left-hand) column that the
# generic copy must match. All five rows are asserted: rows 1 and 2 are the new
# deny sites (repo#694, repo#722), row 3 is the cwd-tracker change (repo#600).

# Row 1: Bash write into a sibling worktree (repo#694) -- was a silent allow.
assert_deny_reason_matches_env "table row 1 (#694): Bash write into a SIBLING worktree denies under a valid pin" \
    "$PEER_PIN" "echo x > $PEER_WT2/src/peer.txt" '#694' "$PEER_WT1"

# Row 2: opaque interpreter-heredoc write in the main checkout (repo#722) --
# was a silent allow (the #6353 masking hid the language-level write).
assert_deny_reason_matches_env "table row 2 (#722): opaque interpreter-heredoc write in the main checkout denies" \
    "$PEER_PIN" "python3 - <<'PYEOF'
open('opaque.txt', 'w').write('x')
PYEOF" '#722' "$PEER_REPO"

# Row 3: obfuscated `cd` + relative write (repo#600) -- was a silent allow
# (every tracker kept the stale /tmp cwd while bash really ran the cd builtin
# in the main checkout). The filing's columns for this row were swapped: the
# CURRENT copy allowed it and Repo Skills denies it.
assert_deny_env "table row 3 (#600): obfuscated cd c''d into the main checkout, then a relative write, denies" \
    "$PEER_PIN" "cd /tmp && c''d $PEER_REPO/src && echo x > rel.txt" "$PEER_REPO"

# Row 4: main-checkout Bash write (#4178) -- must keep denying.
assert_deny_env "table row 4 (#4178): main-checkout Bash write still denies" \
    "$PEER_PIN" "echo x > $PEER_REPO/src/main.txt" "$PEER_WT1"

# Row 5: stash drop in the main checkout -- must keep asking.
assert_ask_env "table row 5: stash drop in the main checkout still asks" \
    "$PEER_PIN" "git stash drop" "$PEER_REPO"

echo ""
echo -e "${YELLOW}--- repo#694: write shapes into the peer all deny ---${NC}"
# =========================================================================
assert_deny_env "#694: cp destination in the peer worktree denies" \
    "$PEER_PIN" "cp /tmp/a.sh $PEER_WT2/src/peer.txt" "$PEER_WT1"
assert_deny_env "#694: tee into the peer worktree denies" \
    "$PEER_PIN" "echo x | tee $PEER_WT2/src/peer.txt" "$PEER_WT1"
assert_deny_env "#694: sed -i on a peer-worktree file denies" \
    "$PEER_PIN" "sed -i s/a/b/ $PEER_WT2/src/peer.txt" "$PEER_WT1"
assert_deny_env "#694: mkdir inside the peer worktree denies" \
    "$PEER_PIN" "mkdir -p $PEER_WT2/src/newdir" "$PEER_WT1"
assert_deny_env "#694: RELATIVE spelling of the peer (../issue-2 from inside the pin) denies" \
    "$PEER_PIN" "echo x > ../issue-2/src/peer.txt" "$PEER_WT1"
assert_deny_env "#694: a \`..\` spelling that resolves into the peer denies (every spelling is judged)" \
    "$PEER_PIN" "echo x > $PEER_WT2/../issue-2/src/peer.txt" "$PEER_WT1"
assert_deny_env "#694: a write into the peer issued from the MAIN checkout cwd denies too (the pin, not cwd, is identity)" \
    "$PEER_PIN" "echo x > $PEER_WT2/src/peer.txt" "$PEER_REPO"

# A peer RELOCATED outside the main checkout: the check must run before the
# main-root gate, or such a peer would be "nothing this guard protects".
PEER_EXT_BASE=$(mktemp -d 2>/dev/null)
PEER_EXT_BASE=$(cd "$PEER_EXT_BASE" && pwd -P)
PEER_EXT="$PEER_EXT_BASE/relocated-peer"
git -C "$PEER_REPO" worktree add -q "$PEER_EXT" -b feature/relocated >/dev/null 2>&1
: > "$PEER_EXT/.loom-managed"
assert_deny_env "#694: a peer worktree RELOCATED outside the main checkout still denies (runs before the main-root gate)" \
    "$PEER_PIN" "echo x > $PEER_EXT/outside.txt" "$PEER_WT1"

echo ""
echo -e "${YELLOW}--- repo#694: only a VALID pin enables it; own writes stay allowed ---${NC}"
# =========================================================================
assert_allow_env "#694: a write UNDER the pin (own worktree) allows" \
    "$PEER_PIN" "echo x > $PEER_WT1/src/own.txt" "$PEER_WT1"
assert_allow_env "#694: /tmp scratch allows under a valid pin" \
    "$PEER_PIN" "echo x > /tmp/loom-16442-scratch.txt" "$PEER_WT1"
assert_allow_env "#694: UNSET pin -> no peer enforcement (the same write as row 1)" \
    "" "echo x > $PEER_WT2/src/peer.txt" "$PEER_WT1"
assert_allow_env "#694: pin at a PLAIN directory (not a registered worktree) is invalid -> no enforcement" \
    "LOOM_WORKTREE_PATH=/tmp" "echo x > $PEER_WT2/src/peer.txt" "$PEER_WT1"
assert_allow_env "#694: pin at the MAIN checkout root is invalid -> no enforcement" \
    "LOOM_WORKTREE_PATH=$PEER_REPO" "echo x > $PEER_WT2/src/peer.txt" "$PEER_WT1"
assert_allow_env "#694: pin to a path INSIDE a worktree (not its root) is invalid -> no enforcement" \
    "LOOM_WORKTREE_PATH=$PEER_WT1/src" "echo x > $PEER_WT2/src/peer.txt" "$PEER_WT1"
assert_allow_env "#694: pin to a NONEXISTENT path is invalid -> no enforcement" \
    "LOOM_WORKTREE_PATH=$PEER_EXT_BASE/does-not-exist" "echo x > $PEER_WT2/src/peer.txt" "$PEER_WT1"

echo ""
echo -e "${YELLOW}--- repo#722: write-marker interpreter heredocs in the main checkout deny ---${NC}"
# =========================================================================
assert_deny_reason_matches_env "#722: python, UNQUOTED delimiter, open(..., 'w') denies" \
    "$PEER_PIN" "python3 - <<PYEOF
open('opaque.txt', 'w').write('x')
PYEOF" '#722' "$PEER_REPO"
assert_deny_reason_matches_env "#722: python write to an ABSOLUTE main-checkout path denies" \
    "$PEER_PIN" "python3 - <<'PYEOF'
open('$PEER_REPO/src/abs.txt', 'w').write('x')
PYEOF" '#722' "$PEER_REPO"
assert_deny_reason_matches_env "#722: perl two-arg open(FH, '>') denies" \
    "$PEER_PIN" "perl <<'EOF'
open(FH, '>', 'x.txt');
EOF" '#722' "$PEER_REPO"
assert_deny_reason_matches_env "#722: node fs.writeFileSync denies" \
    "$PEER_PIN" "node <<'EOF'
const fs = require('fs'); fs.writeFileSync('x.txt', 'y');
EOF" '#722' "$PEER_REPO"
assert_deny_reason_matches_env "#722: path-qualified /usr/bin/python3 with os.remove denies" \
    "$PEER_PIN" "/usr/bin/python3 - <<'EOF'
import os; os.remove('x.txt')
EOF" '#722' "$PEER_REPO"
assert_deny_reason_matches_env "#722: env-wrapped python with shutil.rmtree denies" \
    "$PEER_PIN" "env python3 - <<'EOF'
import shutil; shutil.rmtree('d')
EOF" '#722' "$PEER_REPO"
assert_deny_reason_matches_env "#722: a NESTED-SHELL marker (subprocess.) denies -- the guard cannot see into the shelled-out string" \
    "$PEER_PIN" "python3 - <<'EOF'
import subprocess; subprocess.run(['echo', 'x'])
EOF" '#722' "$PEER_REPO"
assert_deny_reason_matches_env "#722: the deny fires from the PINNED worktree cwd when the heredoc's write is judged against the main checkout via a tracked cd" \
    "$PEER_PIN" "cd $PEER_REPO && python3 - <<'PYEOF'
open('opaque.txt', 'w').write('x')
PYEOF" '#722' "$PEER_WT1"

echo ""
echo -e "${YELLOW}--- repo#722: no false positives (#6353 stays fixed), own/tmp writes allow ---${NC}"
# =========================================================================
assert_allow_env "#722/#6353: a python heredoc with NO write marker allows in the main checkout" \
    "$PEER_PIN" "python3 - <<'PYEOF'
print('hello')
PYEOF" "$PEER_REPO"
assert_allow_env "#722/#6353: a bare '>' comparison in python source is NOT a write (the #6353 false positive)" \
    "$PEER_PIN" "python3 - <<'PYEOF'
depth = 3
while depth > 0:
    depth -= 1
PYEOF" "$PEER_REPO"
assert_allow_env "#722: read-mode open() (no comma-then-w) allows" \
    "$PEER_PIN" "python3 - <<'PYEOF'
print(open('report.txt').read())
PYEOF" "$PEER_REPO"
assert_allow_env "#722: a FILENAME that merely starts with 'w' is not a write-mode marker (the comma rule)" \
    "$PEER_PIN" "python3 - <<'PYEOF'
print(open('write_report.txt').read())
PYEOF" "$PEER_REPO"
assert_allow_env "#722: a write-marker python heredoc from the OWN worktree cwd allows" \
    "$PEER_PIN" "python3 - <<'PYEOF'
open('own.txt', 'w').write('x')
PYEOF" "$PEER_WT1"
assert_allow_env "#722: a write-marker python heredoc from /tmp allows" \
    "$PEER_PIN" "python3 - <<'PYEOF'
open('/tmp/loom-16442-py.txt', 'w').write('x')
PYEOF" "/tmp"
assert_allow_env "#722: open(..., 'w') as inert DATA in a cat heredoc allows (not interpreter-fed)" \
    "$PEER_PIN" "cat <<'EOF'
open('x', 'w')
EOF" "$PEER_REPO"

echo ""
echo -e "${YELLOW}--- scoping guard: the catastrophic tier still sees interpreter-heredoc bodies (#5198/#5205) ---${NC}"
# =========================================================================
# The structured-marker branch is deliberately write-confinement-only
# (shell_only). The catastrophic-tier callers keep python/perl/ruby/node
# bodies VISIBLE; masking them there would re-open the --body @path evasion
# family Loom closed upstream-of-upstream (#5198/#5205).
assert_deny_env "scoping: a python heredoc body carrying 'gh api ... -f body=@path' still denies (catastrophic tier, #5205)" \
    "$PEER_PIN" "/usr/bin/python3 <<'EOF'
gh api repos/o/r/issues/123/comments -f body=@/tmp/review.md
EOF" "$PEER_REPO"
assert_deny_env "scoping: a SHELL-kind heredoc writing into the main checkout still denies (body stays scanned, #4178)" \
    "$PEER_PIN" "bash <<'EOF'
echo x > $PEER_REPO/src/shellheredoc.txt
EOF" "$PEER_REPO"

echo ""
echo -e "${YELLOW}--- multi-segment opener: a structured token must not shadow the shell that owns the heredoc (#4178) ---${NC}"
# =========================================================================
# interpreter_opener_kind() resolves the WHOLE line: shell/unresolvable in ANY
# segment wins over a structured token in an earlier one.
assert_deny_env "multi-segment: 'python3 -c pass; bash <<EOF' still denies a main-checkout write (#4178)" \
    "$PEER_PIN" "python3 -c 'pass'; bash <<'EOF'
echo x > $PEER_REPO/src/multiseg1.txt
EOF" "$PEER_REPO"
assert_deny_env "multi-segment: 'cat <<EOF | python3 | bash' still denies (#4178)" \
    "$PEER_PIN" "cat <<'EOF' | python3 | bash
echo x > $PEER_REPO/src/multiseg2.txt
EOF" "$PEER_REPO"
assert_deny_env "multi-segment: 'python3 -m json.tool /dev/null && bash <<EOF' still denies (#4178)" \
    "$PEER_PIN" "python3 -m json.tool /dev/null && bash <<'EOF'
echo x > $PEER_REPO/src/multiseg3.txt
EOF" "$PEER_REPO"
assert_deny_env "multi-segment: unquoted delimiter 'python3 -c pass; bash <<EOF' still denies (#4178)" \
    "$PEER_PIN" "python3 -c 'pass'; bash <<EOF
echo x > $PEER_REPO/src/multiseg4.txt
EOF" "$PEER_REPO"
assert_deny_env "multi-segment: structured before UNRESOLVABLE ('python3 -c pass; \$SHELL <<EOF') still denies (#4178)" \
    "$PEER_PIN" "python3 -c 'pass'; \$SHELL <<'EOF'
echo x > $PEER_REPO/src/multiseg5.txt
EOF" "$PEER_REPO"
assert_allow_env "multi-segment control: 'python3 -c pass; cat <<EOF' (no shell) with inert data allows" \
    "$PEER_PIN" "python3 -c 'pass'; cat <<'EOF'
echo x > $PEER_REPO/src/multiseg6.txt
EOF" "$PEER_REPO"

echo ""
echo -e "${YELLOW}--- repo#600: disguised cd spellings in the cwd trackers (#16442) ---${NC}"
# =========================================================================
# Bash runs c''d, c\d, "c"d, c$()d and ${C:-c}d as the cd builtin. The
# trackers only knew the literal word, so a later RELATIVE write was judged
# against a stale cwd (here /tmp, i.e. harmless) while it really landed in the
# main checkout. Provable spellings are tracked exactly like `cd`; spellings
# that need runtime expansion make the cwd UNKNOWN and fail closed.
for _sp in "c''d" 'c\d' '"c"d'; do
    assert_deny_env "#600: $_sp into the main checkout after a harmless cd /tmp, relative write, denies" \
        "$PEER_PIN" "cd /tmp && $_sp $PEER_REPO/src && echo x > rel.txt" "$PEER_WT1"
    assert_deny_env "#600: $_sp into the main checkout, relative write, denies (from the pinned cwd)" \
        "$PEER_PIN" "$_sp $PEER_REPO && echo x > rel.txt" "$PEER_WT1"
    assert_allow_env "#600: $_sp into /tmp, relative write, allows (tracked like cd, not unknown)" \
        "$PEER_PIN" "$_sp /tmp && echo x > rel.txt" "$PEER_WT1"
    assert_allow_env "#600: $_sp into the OWN worktree from the main checkout, relative write, allows" \
        "$PEER_PIN" "$_sp $PEER_WT1 && echo x > rel.txt" "$PEER_REPO"
done
for _sp in 'c$()d' '${C:-c}d'; do
    assert_deny_reason_matches_env "#600: $_sp (runtime-expanded cd) then a relative write denies as unknown-cwd" \
        "$PEER_PIN" "$_sp /tmp && echo x > rel.txt" 'repo#600' "$PEER_WT1"
    assert_deny_reason_matches_env "#600: $_sp after a harmless cd /tmp does NOT inherit the safe /tmp cwd" \
        "$PEER_PIN" "cd /tmp && $_sp $PEER_REPO/src && echo x > rel.txt" 'repo#600' "$PEER_REPO"
    assert_allow_env "#600: $_sp then an ABSOLUTE /tmp write allows (unknown cwd only judges relative targets)" \
        "$PEER_PIN" "$_sp /tmp && echo x > /tmp/loom-16442-abs.txt" "$PEER_WT1"
done
assert_deny_reason_matches_env "#600: a relative cd from an unknown cwd stays unknown (sticky)" \
    "$PEER_PIN" '$X /tmp && cd sub && echo x > rel.txt' 'repo#600' "$PEER_WT1"
assert_allow_env "#600: an ABSOLUTE cd after an unknown cwd replaces it (write lands in /tmp)" \
    "$PEER_PIN" '$X /tmp && cd /tmp && echo x > rel.txt' "$PEER_WT1"
assert_deny_reason_matches_env "#600: a cd behind a conditional prefix (then cd) leaves the cwd unknown" \
    "$PEER_PIN" "if true; then cd /tmp; fi; echo x > rel.txt" 'repo#600' "$PEER_WT1"
assert_allow_env "#600: an inert quoted mention of a disguised cd in an argument is not a cwd change" \
    "$PEER_PIN" "echo \"c''d $PEER_REPO\" > rel.txt" "$PEER_WT1"
assert_allow_env "#600: leading NAME=\$(...) assignment before a literal cd is skipped, cd still tracked" \
    "$PEER_PIN" 'X=$(basename /tmp/a b) cd /tmp && echo x > rel.txt' "$PEER_WT1"
assert_allow_env "#600: isolation opted out -- an unknown cwd adds no deny" \
    "LOOM_GUARD_WORKTREE_ISOLATION=0" 'c$()d /tmp && echo x > rel.txt' "$PEER_WT1"

echo -e "${YELLOW}--- repo#600: force-op / stash-scope ask on an unknown cwd ---${NC}"
# The user-facing reason is prose. The decision log carries the exact rule tag.
assert_ask_tag() {
    local tag="$1" cmd="$2" cwd="$3" log="$PEER_EXT_BASE/decision.jsonl" output
    TOTAL=$((TOTAL + 1))
    : > "$log"
    output=$(LOOM_GUARD_DECISION_LOG=1 LOOM_GUARD_DECISION_LOG_FILE="$log" \
        run_guard_env "$PEER_PIN" "$cmd" "$cwd") || true
    if jq -es --arg tag "$tag" --slurpfile log "$log" \
        'length == 1 and .[0].hookSpecificOutput.permissionDecision == "ask" and ($log | map(.pattern)) == [$tag]' \
        <<< "$output" >/dev/null; then
        PASS=$((PASS + 1))
        echo "  PASS: $tag"
    else
        FAIL=$((FAIL + 1))
        echo "  FAIL: expected ask with tag $tag for $cmd in $cwd, got $output and $(cat "$log")"
    fi
}
assert_ask_tag stash-scope:unknown-cwd 'c$()d /tmp && git stash drop' "$PEER_WT1"
assert_ask_tag stash-scope:main-checkout "c''d $PEER_REPO && git stash drop" "$PEER_WT1"
LOOM_FORCE_SCOPE=protected assert_ask_tag force-op:unknown-cwd 'c$()d /tmp && git push --force origin HEAD' "$PEER_WT1"

echo -e "${YELLOW}--- repo#600 / #17305: a cd inside a function body or a sourced file ---${NC}"
# Bash runs a function body and a sourced file in the PARENT shell, so a cd in
# either moves the real cwd. The trackers see neither body, so a call to a
# function defined earlier in the same command, and the dot / source builtins,
# leave the cwd unknown. A definition alone, an inert read and a script run as
# a child process do not.
for _fn in \
    "f() { cd $PEER_REPO; }; f && echo x > rel.txt" \
    "f() { cd $PEER_REPO; }; f; echo x > rel.txt" \
    "function f { cd $PEER_REPO; }; f && echo x > rel.txt" \
    "f () { cd $PEER_REPO; }; f && echo x > rel.txt" \
    "f ( ) { cd $PEER_REPO; }; f && echo x > rel.txt" \
    "f( ) { cd $PEER_REPO; }; f && echo x > rel.txt" \
    "function f ( ) { cd $PEER_REPO; }; f && echo x > rel.txt" \
    "f (	) { cd $PEER_REPO; }; f && echo x > rel.txt" \
    "f()
{ cd $PEER_REPO; }
f && echo x > rel.txt" \
    ". ./s.sh && echo x > rel.txt" \
    "source ./s.sh && echo x > rel.txt"; do
    assert_deny_reason_matches_env "#17305: ${_fn//$'\n'/ <newline> } then a relative write denies as unknown-cwd" \
        "$PEER_PIN" "$_fn" 'repo#600' "$PEER_WT1"
done
assert_allow_env "#17305 control: a function definition alone, then a relative write, allows" \
    "$PEER_PIN" "f() { cd $PEER_REPO; }; echo x > rel.txt" "$PEER_WT1"
assert_allow_env "#17305 control: cat ./s.sh then a relative write allows (a read, not a source)" \
    "$PEER_PIN" "cat ./s.sh && echo x > rel.txt" "$PEER_WT1"
assert_allow_env "#17305 control: ./s.sh (a child process) then a relative write allows" \
    "$PEER_PIN" "./s.sh && echo x > rel.txt" "$PEER_WT1"
assert_allow_env "#17305 control: an ABSOLUTE cd after a function call replaces the unknown cwd (write lands in /tmp)" \
    "$PEER_PIN" "f() { cd $PEER_REPO; }; f; cd /tmp; echo x > rel.txt" "$PEER_WT1"
assert_ask_tag stash-scope:unknown-cwd "f() { cd /tmp; }; f && git stash drop" "$PEER_WT1"
assert_ask_tag stash-scope:unknown-cwd "f ( ) { cd /tmp; }; f && git stash drop" "$PEER_WT1"
assert_ask_tag stash-scope:unknown-cwd "f( ) { cd /tmp; }; f && git stash drop" "$PEER_WT1"
assert_ask_tag stash-scope:unknown-cwd "function f ( ) { cd /tmp; }; f && git stash drop" "$PEER_WT1"
assert_ask_tag stash-scope:unknown-cwd ". ./s.sh && git stash drop" "$PEER_WT1"
LOOM_FORCE_SCOPE=protected assert_ask_tag force-op:unknown-cwd 'f() { cd /tmp; }; f && git push --force origin HEAD' "$PEER_WT1"

echo -e "${YELLOW}--- repo#600 review: redirections of a cd command, quoted newlines ---${NC}"
# A cd command own redirections open in the directory it STARTS in, so they are
# judged against the incoming cwd and the NEXT command against the new one.
for _sp in "c''d" 'c\d' 'cd'; do
    assert_deny_env "#600: '$_sp <dir> > rel' from the main checkout writes rel in the MAIN checkout, denies" \
        "$PEER_PIN" "$_sp $PEER_WT1 > rel.txt" "$PEER_REPO"
    assert_allow_env "#600: '$_sp /tmp > rel' from the own worktree writes rel in the own worktree, allows" \
        "$PEER_PIN" "$_sp /tmp > rel.txt" "$PEER_WT1"
    assert_allow_env "#600: '$_sp <own wt> > rel && echo x > rel2' -- redirection judged in the incoming cwd, next command in the new cwd" \
        "$PEER_PIN" "$_sp $PEER_WT1 > rel.txt && echo x > rel2.txt" "$PEER_WT1"
    assert_deny_env "#600: '$_sp /tmp > rel' then a relative write from the main checkout: the cd redirection denies" \
        "$PEER_PIN" "$_sp /tmp > rel.txt && echo x > rel2.txt" "$PEER_REPO"
    assert_deny_env "#600: '$_sp <main> > /tmp/f && echo x > rel' -- the redirection is fine, the NEXT command lands in the main checkout" \
        "$PEER_PIN" "$_sp $PEER_REPO > /tmp/loom-16442-f.txt && echo x > rel.txt" "$PEER_WT1"
done
# A newline INSIDE a quoted argument is data, not a command boundary: the
# continuation line is not a command word and must not turn the cwd unknown.
assert_allow_env "#600: single-quoted multi-line printf argument, then a relative write, allows" \
    "$PEER_PIN" "printf '%s' 'hello
world'; printf ok > notes.txt" "$PEER_WT1"
assert_allow_env "#600: double-quoted multi-line printf argument, then a relative write, allows" \
    "$PEER_PIN" "printf '%s' \"hello
world\"; printf ok > notes.txt" "$PEER_WT1"
assert_deny_reason_matches_env "#600: a real runtime-expanded cd AFTER a quoted newline is still unknown" \
    "$PEER_PIN" "printf '%s' 'hello
world'; c\$()d /tmp; printf ok > notes.txt" 'repo#600' "$PEER_WT1"
assert_deny_env "#600: a real disguised cd into the main checkout AFTER a quoted newline is still tracked" \
    "$PEER_PIN" "printf '%s' 'hello
world'; c''d $PEER_REPO; printf ok > notes.txt" "$PEER_WT1"
multiline_echo="echo 'a
b'"
assert_ask_tag stash-scope:worktree-collision "$multiline_echo; git stash drop" "$PEER_WT1"
# With the peer retired, stash recovery in the sole managed worktree is allowed.
git -C "$PEER_REPO" worktree remove --force "$PEER_WT2"
assert_allow_env "#600: stash drop after quoted prose in the sole worktree allows" \
    "$PEER_PIN" "$multiline_echo; git stash drop" "$PEER_WT1"
assert_allow_env "#600: newline-separated stash drop after quoted prose allows" \
    "$PEER_PIN" "$multiline_echo
git stash drop" "$PEER_WT1"
assert_allow_env "#600: stash pop after a multiline commit message allows" \
    "$PEER_PIN" 'git commit -m "fix

details" && git stash pop' "$PEER_WT1"
assert_allow_env "#600: stash pop after a commit message supplied on stdin allows" \
    "$PEER_PIN" "git commit -F - <<'MSG'
fix: message

* detail
MSG
git stash pop" "$PEER_WT1"
assert_ask_tag stash-scope:main-checkout "$multiline_echo; git stash drop" "$PEER_REPO"
assert_ask_tag stash-scope:main-checkout "$multiline_echo; c''d $PEER_REPO; git stash drop" "$PEER_WT1"
assert_ask_tag stash-scope:unknown-cwd "$multiline_echo; "'c$()d /tmp; git stash drop' "$PEER_WT1"

for separator in '; ' $'\n'; do
    LOOM_FORCE_SCOPE=protected assert_allow_env "#600: own-branch push after multiline prose allows" \
        "$PEER_PIN" "${multiline_echo}${separator}git push --force-with-lease origin feature/issue-1" "$PEER_WT1"
done

# Compound test operands cannot change the shell cwd. Exercise each reader of
# the command-word classifier using its normal hook entry point.
compound_test='[[ -n "$mode" && "$mode" == build ]]'
for condition in \
    "printf '%s\n' ready; mode=build; $compound_test" \
    'mode=$(printf build); '"$compound_test" \
    'printf "%s\n" "$message"; mode="$(printf build)"; '"$compound_test" \
    "$multiline_echo; mode=build; $compound_test" \
    "mode=build; $compound_test" \
    'mode=build; [[ -n "${mode:-}" && "$mode" == build ]]' \
    '[[ "${mode-build}" == build || "${mode:-test}" == test ]]' \
    'mode=build; [[ -z "$mode" || "$mode" == build ]]' \
    'mode=build; [[ -n "$mode" && "$mode" =~ ^(build|test)$ ]]' \
    'warnings=(one); [[ ${#warnings[@]} -gt 0 && "${warnings[0]}" != "" ]]' \
    'set -- keep; [[ $# -gt 0 && "$1" == keep ]]' \
    'v=1.0; [[ -z "$v" || "$v" =~ ^[0-9]+(\.[0-9]+)?$ ]]' \
    'v=1; [[ $v =~ ^[[:digit:]]$ && "$v" == 1 ]]' \
    'path=bin/loom; [[ "${path##*/}" == loom && "$path" == bin/* ]]' \
    'count=1; (( 1 && $count ))' \
    'count=1; (( ($count + 1) && ($count || 0) ))' \
    'mode=build; if [[ -n "$mode" && "$mode" == build ]]; then true; fi'; do
    assert_allow_env "relative write after $condition" \
        "$PEER_PIN" "$condition && printf ok > notes.txt" "$PEER_WT1"
    assert_allow_env "stash recovery after $condition" \
        "$PEER_PIN" "$condition && git stash pop" "$PEER_WT1"
    LOOM_FORCE_SCOPE=protected assert_allow_env "own-branch push after $condition" \
        "$PEER_PIN" "$condition && git push --force-with-lease origin feature/issue-1" "$PEER_WT1"
done
assert_deny_reason_matches_env "an optional-variable test preserves the main checkout as the write directory" \
    "$PEER_PIN" 'mode=build; [[ -n "${mode:-}" && "$mode" == build ]] && printf ok > notes.txt' \
    'resolves to the main repository checkout' "$PEER_REPO"
assert_deny_reason_matches_env "logging and a compound test preserve an earlier unknown cwd" \
    "$PEER_PIN" '$cmd /tmp; printf "%s\n" ready; mode=build; '"$compound_test && printf ok > notes.txt" \
    'repo#600' "$PEER_WT1"
assert_deny_env "a cd after the closing test delimiter changes the write directory" \
    "$PEER_PIN" "count=1; (( 1 && \$count )) && cd $PEER_REPO && printf ok > notes.txt" "$PEER_WT1"
assert_allow_env "a cd after the closing test delimiter can restore the worktree" \
    "$PEER_PIN" 'mode=build; [[ -n "$mode" && "$mode" == build ]]'" && cd $PEER_WT1 && printf ok > notes.txt" "$PEER_REPO"
assert_allow_env "quoted test delimiters and a newline after && are operands" \
    "$PEER_PIN" 'mode=build; [[ "]]" == "]]" &&
        "$mode" == build ]] && printf ok > notes.txt' "$PEER_WT1"
assert_allow_env "a condition with its own redirection preserves cwd for the next write" \
    "$PEER_PIN" 'count=1; (( 1 && $count )) > first.txt && printf ok > second.txt' "$PEER_WT1"
assert_deny_env "a condition still checks its own redirection in the main checkout" \
    "$PEER_PIN" 'count=1; (( 1 && $count )) > first.txt' "$PEER_REPO"
assert_deny_reason_matches_env "an array condition checks its own redirection in the main checkout" \
    "$PEER_PIN" 'warnings=(one); [[ ${#warnings[@]} -gt 0 && "${warnings[0]}" != "" ]] > notes.txt' \
    'resolves to the main repository checkout' "$PEER_REPO"
assert_deny_reason_matches_env "a cd following a regex condition determines the next write directory" \
    "$PEER_PIN" 'v=1.0; [[ -z "$v" || "$v" =~ ^[0-9]+(\.[0-9]+)?$ ]]'" && cd $PEER_REPO && printf ok > notes.txt" \
    'resolves to the main repository checkout' "$PEER_WT1"
mkdir -p "$PEER_WT1/Tool Suite" && ln -sf /usr/bin/true "$PEER_WT1/Tool Suite/check"
assert_allow_env "a quoted executable path with a space preserves the working directory for a write" \
    "$PEER_PIN" '"./Tool Suite/check" && printf ok > notes.txt' "$PEER_WT1"
LOOM_FORCE_SCOPE=protected assert_allow_env "a quoted executable path with a space keeps an own-branch push allowed" \
    "$PEER_PIN" '"./Tool Suite/check" && git push --force-with-lease origin feature/issue-1' "$PEER_WT1"
assert_allow_env "a quoted external executable path preserves the working directory" \
    "$PEER_PIN" 'tool=true; "/usr/bin/$tool" && printf ok > notes.txt' "$PEER_WT1"
assert_allow_env "a quoted variable directory in an executable path preserves the working directory" \
    "$PEER_PIN" 'bindir=/usr/bin; "$bindir/true" && printf ok > notes.txt' "$PEER_WT1"

# Cleanup the relocated worktree registration before the fixture goes away.
git -C "$PEER_REPO" worktree remove --force "$PEER_EXT" >/dev/null 2>&1 || true
rm -rf "$PEER_EXT_BASE" "$PEER_REPO"

print_summary
