#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — primary-checkout
# mutation guard (#13589): git commit / switch / checkout <branch> in a
# workspace's PRIMARY checkout during an agent step is denied.
# #15483: with LOOM_WORKSPACE exported the workspace's own primary checkout is
# the only one in scope (an independent repository is allowed); without a
# usable value the guard fails closed and denies any primary checkout.
#
# #15505: the same mutation inside a live command substitution (`$(...)` or
# backticks) is denied too — its body is a command that runs in the parent's
# cwd — while inert text (single-quoted, backslash-escaped, quoted-delimiter
# heredoc body) and read-only captures stay allowed.
#
# #15523: a guarded command that does not start its segment (after a shell
# keyword or a command launcher) is denied too, and a `cd` inside a heredoc
# body, a `( ... )` group, a pipeline element, a backgrounded list or a
# substitution -- also one that spans lines -- moves only the commands that
# really run after it in that same shell environment.
#
# Usage: ./tests/hooks/test-guard-destructive-primary-checkout.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

# Hermetic: a dispatched sweep exports these; the "operator session" cases need them unset.
unset LOOM_SWEEP_ID LOOM_WORKTREE_PATH
AGENT="LOOM_SWEEP_ID=step-builder-1-1"

# Hermetic too (#15499): with a usable LOOM_WORKSPACE the guard also protects
# every root the machine workspace registry lists, reading $LOOM_WORKSPACES_PATH
# — else the operator's real ~/.loom/workspaces.json. Point it at a scratch
# file so no case ever consults the real one; the #15499 block writes entries.
PC_REGISTRY_DIR=$(mktemp -d 2>/dev/null)
export LOOM_WORKSPACES_PATH="$PC_REGISTRY_DIR/workspaces.json"

echo -e "${YELLOW}--- Primary-checkout mutation guard (#13589) ---${NC}"

PC_REPO=$(make_wt_repo_linked)
PC_WT="$PC_REPO/.loom/worktrees/issue-1"
git -C "$PC_REPO" branch other >/dev/null 2>&1
DEFAULT_BR=$(git -C "$PC_REPO" symbolic-ref --short HEAD)
# The guard exempts only main/master as "return to default branch".
if [[ "$DEFAULT_BR" != "main" && "$DEFAULT_BR" != "master" ]]; then
    git -C "$PC_REPO" branch -m main >/dev/null 2>&1
    DEFAULT_BR=main
fi
# A tracked, present file (a `git checkout <path>` restore target) and a
# tracked file deleted from the worktree (the classic restore shape): both
# must stay allowed when a checkout target is not a ref (#14973).
echo present > "$PC_REPO/somefile"
git -C "$PC_REPO" add somefile
echo gone > "$PC_REPO/gonefile"
git -C "$PC_REPO" add gonefile
# #15003: quoted pathspec targets ('*.md'), quoted paths with spaces (present
# AND deleted-from-worktree tracked), and a tracked file literally named `-`
# (git still treats a bare `git checkout -` as the @{-1} switch even when that
# file exists — only `git checkout -- -` restores it).
echo doc > "$PC_REPO/doc.md"
git -C "$PC_REPO" add doc.md
echo present > "$PC_REPO/space file"
git -C "$PC_REPO" add "space file"
echo gone > "$PC_REPO/space gone"
git -C "$PC_REPO" add "space gone"
# Keep literal quoting and expansion distinguishable in the path probe.
PC_NOTES="release 'v2' notes.md"
touch "$PC_REPO/$PC_NOTES" "$PC_REPO/"'$UNBOUND' "$PC_REPO/"'prices$.md' "$PC_REPO/"'prices$1.md'
git -C "$PC_REPO" add -- "$PC_NOTES" '$UNBOUND' 'prices$.md' 'prices$1.md'
echo dash > "$PC_REPO/-"
git -C "$PC_REPO" add ./-
git -C "$PC_REPO" -c user.email=loom@test -c user.name=loom \
    commit -q -m files >/dev/null 2>&1
rm "$PC_REPO/gonefile"
rm "$PC_REPO/space gone"

# --- DENY in the primary checkout during an agent step ---
assert_deny_env "git commit in primary is denied" "$AGENT" "git commit -m x" "$PC_REPO"
assert_deny_env "git checkout -b in primary is denied" "$AGENT" "git checkout -b x" "$PC_REPO"
assert_deny_env "git checkout -B (non-default) in primary is denied" "$AGENT" "git checkout -B x origin/main" "$PC_REPO"
assert_deny_env "git switch <branch> in primary is denied" "$AGENT" "git switch other" "$PC_REPO"
assert_deny_env "git switch -c in primary is denied" "$AGENT" "git switch -c x" "$PC_REPO"
assert_deny_env "git checkout <branch> in primary is denied" "$AGENT" "git checkout other" "$PC_REPO"
assert_deny_env "git checkout --detach in primary is denied" "$AGENT" "git checkout --detach" "$PC_REPO"
assert_deny_env "git checkout <sha> (detached) in primary is denied" "$AGENT" \
    "git checkout $(git -C "$PC_REPO" rev-parse HEAD)" "$PC_REPO"
assert_deny_env "git -C <primary> commit from a worktree cwd is denied" "$AGENT" \
    "git -C $PC_REPO commit -m x" "$PC_WT"
assert_deny_env "cd <primary> && git commit from a worktree cwd is denied" "$AGENT" \
    "cd $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "LOOM_WORKTREE_PATH also marks an agent step" "LOOM_WORKTREE_PATH=$PC_WT" \
    "git commit -m x" "$PC_REPO"

# --- #14973: a ref the same command creates (fetch :<ref> chains), and gh pr checkout ---
assert_deny_env "git fetch :prN && git checkout prN in primary is denied" "$AGENT" \
    "git fetch origin pull/7/head:pr7 && git checkout pr7" "$PC_REPO"
assert_deny_env "git fetch :refs/review/prN && git checkout refs/review/prN in primary is denied" "$AGENT" \
    "git fetch origin pull/7/head:refs/review/pr7 && git checkout refs/review/pr7" "$PC_REPO"
assert_deny_env "git checkout FETCH_HEAD chained after a fetch in primary is denied" "$AGENT" \
    "git fetch origin main && git checkout FETCH_HEAD" "$PC_REPO"
assert_deny_env "git checkout of a target that is no ref and no path in primary is denied" "$AGENT" \
    "git checkout nosuchref" "$PC_REPO"
assert_deny_env "git -C <primary> fetch-chain from a worktree cwd is denied" "$AGENT" \
    "git -C $PC_REPO fetch origin pull/7/head:pr7 && git -C $PC_REPO checkout pr7" "$PC_WT"
assert_deny_env "gh pr checkout in primary is denied" "$AGENT" "gh pr checkout 7" "$PC_REPO"
assert_deny_env "cd <primary> && gh pr checkout from a worktree cwd is denied" "$AGENT" \
    "cd $PC_REPO && gh pr checkout 7" "$PC_WT"
assert_allow_env "gh pr checkout inside a worktree is allowed" "$AGENT" "gh pr checkout 7" "$PC_WT"
assert_allow_env "quoted text mentioning gh pr checkout is inert" "$AGENT" "echo 'gh pr checkout 7'" "$PC_REPO"
assert_allow_env "operator session gh pr checkout (no agent env) is untouched" "" "gh pr checkout 7" "$PC_REPO"
PC_OUT=$(run_guard_env "$AGENT" "git commit -m x" "$PC_REPO") || true
TOTAL=$((TOTAL + 1))
if echo "$PC_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason' | grep -q 'worktree.sh <issue-number>' \
   && echo "$PC_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason' | grep -q 'guards.primaryCheckoutMutation'; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: deny names worktree.sh and the toggle"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: deny names worktree.sh and the toggle: $PC_OUT"
fi

# --- #16475: the scanner feeds awk the shell's newline-separated keyword and
# builtin list. BSD awk (macOS) refuses a newline in a `-v` value, so that list
# must not travel by `-v`: an awk with exactly that refusal has to see the deny.
# Sourced via BASH_ENV (never exec'd from /tmp) so this also runs cleanly on a
# noexec temp mount.
PC_STRICT_AWK="$PC_REGISTRY_DIR/strict-awk.bash"
cat >"$PC_STRICT_AWK" <<'EOF'
awk() {
    local want=0 arg val
    for arg in "$@"; do
        if [[ "$want" -eq 1 || "$arg" == -v*=* ]]; then
            val="${arg#*=}"
            if [[ "$val" == *$'\n'* ]]; then
                echo "awk: newline in string ${val}... at source line 1" >&2
                return 2
            fi
        fi
        want=0
        [[ "$arg" == -v ]] && want=1
    done
    command awk "$@"
}
EOF
TOTAL=$((TOTAL + 1))
PC_OUT=$(make_input "git commit -m x" "$PC_REPO" \
    | env "$AGENT" "BASH_ENV=$PC_STRICT_AWK" "$GUARD" 2>&1) || true
if echo "$PC_OUT" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: the deny survives an awk that refuses a newline in a -v value (BSD awk, macOS)"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: the deny survives an awk that refuses a newline in a -v value (BSD awk, macOS): $PC_OUT"
fi
rm -f "$PC_STRICT_AWK"
unset PC_STRICT_AWK

# --- DENY (#15505): the mutation inside a LIVE command substitution ---
# `$( ... )` and backticks run their body as a command, in a subshell that has
# the parent's cwd, wherever they sit. Single-quoted literals below need no
# escaping and cannot run anything while this suite loads.
assert_deny_env "substitution inside double quotes: echo (git commit) in primary is denied" "$AGENT" \
    'echo "$(git commit -m z)"' "$PC_REPO"
assert_deny_env "unquoted substitution after echo in primary is denied" "$AGENT" \
    'echo $(git commit -m z)' "$PC_REPO"
assert_deny_env "assignment capture x=(git commit) in primary is denied" "$AGENT" \
    'x=$(git commit -m z)' "$PC_REPO"
assert_deny_env "backtick substitution inside double quotes in primary is denied" "$AGENT" \
    'echo "`git commit -m z`"' "$PC_REPO"
assert_deny_env "backtick substitution with an inner quoted argument in primary is denied" "$AGENT" \
    'echo "`git commit -m "a b"`"' "$PC_REPO"
assert_deny_env "substitution at top level in primary is denied" "$AGENT" \
    '$(git commit -m z)' "$PC_REPO"
assert_deny_env "substitution holding git checkout <branch> in primary is denied" "$AGENT" \
    'echo "$(git checkout other)"' "$PC_REPO"
assert_deny_env "substitution holding gh pr checkout in primary is denied" "$AGENT" \
    'echo "$(gh pr checkout 7)"' "$PC_REPO"
assert_deny_env "substitution as an if-condition in primary is denied" "$AGENT" \
    'if $(git commit -m z); then echo y; fi' "$PC_REPO"
assert_deny_env "nested substitution in primary is denied" "$AGENT" \
    'echo "$(echo "$(git commit -m z)")"' "$PC_REPO"
assert_deny_env "a substitution earlier on the line survives an arithmetic expansion later on it" "$AGENT" \
    'x=$(git checkout other); y=$(( $(printf 1) + 1 ))' "$PC_REPO"
assert_deny_env "single quotes inside double quotes are literal, so the substitution is live" "$AGENT" \
    "echo \"note '\$(git commit -m z)'\"" "$PC_REPO"
assert_deny_env "substitution with git -C <primary> commit from a worktree cwd is denied" "$AGENT" \
    "echo \"\$(git -C $PC_REPO commit -m z)\"" "$PC_WT"

# The body runs in the cwd in effect WHERE it appears, and its own cd stays in
# the subshell.
assert_deny_env "cd <primary> then a substitution, from a worktree cwd, is denied" "$AGENT" \
    "cd $PC_REPO && echo \"\$(git commit -m z)\"" "$PC_WT"
assert_deny_env "cd <worktree> then a substitution that cd's to <primary> is denied" "$AGENT" \
    "cd $PC_WT && echo \"\$(cd $PC_REPO && git commit -m z)\"" "$PC_REPO"
assert_deny_env "cd <worktree> then a substitution with git -C <primary> is denied" "$AGENT" \
    "cd $PC_WT && echo \"\$(git -C $PC_REPO commit -m z)\"" "$PC_REPO"
assert_deny_env "a cd inside a body that shares its line with the mutation is kept" "$AGENT" \
    "cd $PC_WT && echo \"\$(cd $PC_REPO && git commit -m z)\"" "$PC_WT"

# Heredoc bodies: a QUOTED delimiter makes the body literal; an unquoted one
# does not (the shell expands it, even inside single quotes in the body).
PC_NL=$'\n'
PC_TAB=$'\t'
assert_deny_env "substitution in an unquoted-delimiter heredoc body is denied" "$AGENT" \
    "cat <<EOF${PC_NL}x=\$(git commit -m z)${PC_NL}EOF" "$PC_REPO"
assert_deny_env "single-quoted substitution in an unquoted-delimiter heredoc body is denied" "$AGENT" \
    "cat <<EOF${PC_NL}x='\$(git commit -m z)'${PC_NL}EOF" "$PC_REPO"
assert_deny_env "a substitution after a quoted heredoc closes is live again" "$AGENT" \
    "cat <<'EOF'${PC_NL}x=\$(git commit -m z)${PC_NL}EOF${PC_NL}echo \"\$(git commit -m z)\"" "$PC_REPO"

# --- ALLOW controls (#15505): inert text and read-only captures ---
assert_allow_env "read-only capture x=(git rev-parse HEAD) in primary is allowed" "$AGENT" \
    'x=$(git rev-parse HEAD)' "$PC_REPO"
assert_allow_env "read-only capture echo (git status) in primary is allowed" "$AGENT" \
    'echo "$(git status)"' "$PC_REPO"
assert_allow_env "read-only capture echo (git log -1) in primary is allowed" "$AGENT" \
    'echo "$(git log -1)"' "$PC_REPO"
assert_allow_env "read-only backtick capture in primary is allowed" "$AGENT" \
    'x=`git rev-parse HEAD`' "$PC_REPO"
assert_allow_env "read-only capture holding a pipe into a non-git command is allowed" "$AGENT" \
    'echo "$(git log --oneline | grep commit)"' "$PC_REPO"
assert_allow_env "a left shift in an arithmetic expansion does not open a heredoc" "$AGENT" \
    "x=\$(( 1 << shift ))${PC_NL}echo '\$(git commit -m z)'" "$PC_REPO"
assert_allow_env "single-quoted substitution text is inert" "$AGENT" \
    "echo '\$(git commit -m z)'" "$PC_REPO"
assert_allow_env "single-quoted backtick text is inert" "$AGENT" \
    "echo '\`git commit -m z\`'" "$PC_REPO"
assert_allow_env "backslash-escaped substitution in double quotes is inert" "$AGENT" \
    'echo "\$(git commit -m z)"' "$PC_REPO"
assert_allow_env "git commit -m (date) inside a worktree is allowed" "$AGENT" \
    "git commit -m \"\$(date)\"" "$PC_WT"
assert_allow_env "cd <worktree> then a substitution runs in the worktree and is allowed" "$AGENT" \
    "cd $PC_WT && echo \"\$(git commit -m z)\"" "$PC_REPO"
assert_allow_env "substitution in a quoted-delimiter heredoc body is inert" "$AGENT" \
    "cat <<'EOF'${PC_NL}x=\$(git commit -m z)${PC_NL}EOF" "$PC_REPO"
assert_allow_env "substitution in a dash-form quoted-delimiter heredoc body is inert" "$AGENT" \
    "cat <<-'EOF'${PC_NL}${PC_TAB}x=\$(git commit -m z)${PC_NL}${PC_TAB}EOF" "$PC_REPO"
assert_allow_env "body-comment heredoc idiom with inert text, then nothing chained, is allowed" "$AGENT" \
    "gh pr comment 7 --body \"\$(cat <<'EOF'${PC_NL}x=\$(git commit -m z)${PC_NL}EOF${PC_NL})\"" "$PC_REPO"
assert_allow_env "multi-line single-quoted example text is inert" "$AGENT" \
    "printf '%s\\n' 'Example:${PC_NL}x=\$(git commit -m z)'" "$PC_REPO"
assert_allow_env "an escaped apostrophe inside an ANSI-C string does not end it" "$AGENT" \
    "printf '%s\\n' \$'can\\'t run \$(git commit -m z)'" "$PC_REPO"
assert_allow_env "a here-string operator is not a heredoc opener" "$AGENT" \
    "cat <<<word${PC_NL}printf '%s\\n' '\$(git commit -m z)'" "$PC_REPO"
assert_allow_env "a backslash-quoted heredoc delimiter makes a quoted heredoc" "$AGENT" \
    "cat <<\\EOF${PC_NL}x=\$(git commit -m z)${PC_NL}EOF" "$PC_REPO"
assert_allow_env "a partly quoted heredoc delimiter makes a quoted heredoc" "$AGENT" \
    "cat <<E'OF'${PC_NL}x=\$(git commit -m z)${PC_NL}EOF" "$PC_REPO"
assert_allow_env "a quoted heredoc delimiter containing a dash is read whole" "$AGENT" \
    "cat <<'END-DOC'${PC_NL}x=\$(git commit -m z)${PC_NL}END-DOC" "$PC_REPO"
assert_allow_env "a heredoc data line with a trailing blank is not the terminator" "$AGENT" \
    "cat <<'EOF'${PC_NL}EOF ${PC_NL}x=\$(git commit -m z)${PC_NL}EOF" "$PC_REPO"
assert_allow_env "two quoted heredocs on one command: example in the second body" "$AGENT" \
    "cat <<'A' <<'B'${PC_NL}one${PC_NL}A${PC_NL}x=\$(git commit -m z)${PC_NL}B" "$PC_REPO"
assert_deny_env "live substitution after a multi-line single-quoted argument is still denied" "$AGENT" \
    "printf '%s\\n' 'a${PC_NL}b'${PC_NL}x=\$(git commit -m z)" "$PC_REPO"
assert_deny_env "live substitution after a closed ANSI-C string is still denied" "$AGENT" \
    "printf '%s\\n' \$'a\\'b'; x=\$(git commit -m z)" "$PC_REPO"
assert_deny_env "unquoted heredoc after a here-string keeps its live substitution" "$AGENT" \
    "cat <<<word <<EOF${PC_NL}x=\$(git commit -m z)${PC_NL}EOF" "$PC_REPO"
assert_deny_env "second heredoc is unquoted: its live substitution is denied" "$AGENT" \
    "cat <<'A' <<B${PC_NL}one${PC_NL}A${PC_NL}x=\$(git commit -m z)${PC_NL}B" "$PC_REPO"
assert_allow_env "operator session substitution (no agent env) is untouched" "" \
    'x=$(git commit -m z)' "$PC_REPO"

# --- #15523 gap 1: a guarded command that does not START its segment ---
# The resolver judged a segment by its first word, so `then git commit -m z`
# and `timeout 5 git commit -m z` were no record at all, and each of them
# parks the primary checkout exactly as the bare form does. The command word
# is looked for past the shell keywords and the command launchers -- with the
# options those carry -- from the one list index_mutation_unisolated() skips
# by (cmd_is_prefix). A process substitution runs its body like a command
# substitution does. Every primary row has a worktree control.
assert_deny_env "git commit after if/then in primary is denied" "$AGENT" \
    "if true; then git commit -m z; fi" "$PC_REPO"
assert_deny_env "git commit after else in primary is denied" "$AGENT" \
    "if false; then echo n; else git commit -m z; fi" "$PC_REPO"
assert_deny_env "git commit in a for loop body in primary is denied" "$AGENT" \
    "for f in a; do git commit -m z; done" "$PC_REPO"
assert_deny_env "git commit in a while loop body in primary is denied" "$AGENT" \
    "while true; do git commit -m z; break; done" "$PC_REPO"
assert_deny_env "negated git commit in primary is denied" "$AGENT" "! git commit -m z" "$PC_REPO"
assert_deny_env "time git commit in primary is denied" "$AGENT" "time git commit -m z" "$PC_REPO"
assert_deny_env "time -p git commit in primary is denied" "$AGENT" "time -p git commit -m z" "$PC_REPO"
assert_deny_env "nohup git commit in primary is denied" "$AGENT" "nohup git commit -m z" "$PC_REPO"
assert_deny_env "command git commit in primary is denied" "$AGENT" "command git commit -m z" "$PC_REPO"
assert_deny_env "nice -n 10 git commit in primary is denied" "$AGENT" "nice -n 10 git commit -m z" "$PC_REPO"
assert_deny_env "timeout 5 git commit in primary is denied" "$AGENT" "timeout 5 git commit -m z" "$PC_REPO"
assert_deny_env "timeout --signal=TERM 5s git commit in primary is denied" "$AGENT" \
    "timeout --signal=TERM 5s git commit -m z" "$PC_REPO"
assert_deny_env "env -u K V=1 git commit in primary is denied" "$AGENT" "env -u K V=1 git commit -m z" "$PC_REPO"
assert_deny_env "sudo -u x git commit in primary is denied" "$AGENT" "sudo -u x git commit -m z" "$PC_REPO"
assert_deny_env "sudo -E env A=1 git commit in primary is denied" "$AGENT" "sudo -E env A=1 git commit -m z" "$PC_REPO"
assert_deny_env "xargs -I{} git commit in primary is denied" "$AGENT" "xargs -I{} git commit -m z <<< a" "$PC_REPO"
assert_deny_env "time git switch <branch> in primary is denied" "$AGENT" "time git switch other" "$PC_REPO"
assert_deny_env "nohup gh pr checkout in primary is denied" "$AGENT" "nohup gh pr checkout 7" "$PC_REPO"
assert_deny_env "timeout 5 git -C <primary> commit from a worktree cwd is denied" "$AGENT" \
    "timeout 5 git -C $PC_REPO commit -m z" "$PC_WT"
assert_deny_env "git commit inside a process substitution in primary is denied" "$AGENT" \
    "diff <(git commit -m z) f" "$PC_REPO"
assert_deny_env "git commit inside an output process substitution in primary is denied" "$AGENT" \
    "cat > >(git commit -m z)" "$PC_REPO"
assert_deny_env "git commit in a process substitution that cd's to <primary> is denied" "$AGENT" \
    "cd $PC_WT && diff <(cd $PC_REPO && git commit -m z) f" "$PC_WT"
# The same shapes stay allowed inside a linked worktree.
assert_allow_env "git commit after if/then inside a worktree is allowed" "$AGENT" \
    "if true; then git commit -m z; fi" "$PC_WT"
assert_allow_env "git commit in a for loop body inside a worktree is allowed" "$AGENT" \
    "for f in a; do git commit -m z; done" "$PC_WT"
assert_allow_env "git commit in a while loop body inside a worktree is allowed" "$AGENT" \
    "while true; do git commit -m z; break; done" "$PC_WT"
assert_allow_env "time git commit inside a worktree is allowed" "$AGENT" "time git commit -m z" "$PC_WT"
assert_allow_env "nohup git commit inside a worktree is allowed" "$AGENT" "nohup git commit -m z" "$PC_WT"
assert_allow_env "command git commit inside a worktree is allowed" "$AGENT" "command git commit -m z" "$PC_WT"
assert_allow_env "nice -n 10 git commit inside a worktree is allowed" "$AGENT" "nice -n 10 git commit -m z" "$PC_WT"
assert_allow_env "timeout 5 git commit inside a worktree is allowed" "$AGENT" "timeout 5 git commit -m z" "$PC_WT"
assert_allow_env "xargs -I{} git commit inside a worktree is allowed" "$AGENT" \
    "xargs -I{} git commit -m z <<< a" "$PC_WT"
assert_allow_env "git commit inside a process substitution inside a worktree is allowed" "$AGENT" \
    "diff <(git commit -m z) f" "$PC_WT"
assert_allow_env "cd <worktree> && time git commit from the primary cwd is allowed" "$AGENT" \
    "cd $PC_WT && time git commit -m z" "$PC_REPO"
assert_allow_env "cd <worktree> && timeout 5 git commit from the primary cwd is allowed" "$AGENT" \
    "cd $PC_WT && timeout 5 git commit -m z" "$PC_REPO"
# What precedes the command word is data when it is quoted, a launcher may
# run something else, and an interpreter argument stays out of scope (#14973).
assert_allow_env "double-quoted text naming a keyword before git commit is inert" "$AGENT" \
    "echo \"then git commit -m z\"" "$PC_REPO"
assert_allow_env "single-quoted text naming a launcher before git commit is inert" "$AGENT" \
    "echo 'timeout 5 git commit -m z'" "$PC_REPO"
assert_allow_env "double-quoted text naming a process substitution is inert" "$AGENT" \
    "echo \"<(git commit -m z)\"" "$PC_REPO"
assert_allow_env "an argument of a plain command does not become the command word" "$AGENT" \
    "echo time git commit -m z" "$PC_REPO"
assert_allow_env "xargs running another command is allowed" "$AGENT" \
    "xargs -I{} echo git commit -m z <<< a" "$PC_REPO"
assert_allow_env "read-only git behind a launcher is allowed" "$AGENT" "timeout 5 git status" "$PC_REPO"
assert_allow_env "git commit help behind a launcher is allowed" "$AGENT" "timeout 5 git commit -h" "$PC_REPO"
assert_allow_env "bash -c carrying git commit stays out of scope (#14973)" "$AGENT" \
    "bash -c 'git commit -m z'" "$PC_REPO"

# --- #15523 gap 2: a `cd` that is not a cd of the line ---
# The cwd was one scalar threaded through every segment of every line, so a
# `cd` written inside a heredoc body, a `( ... )` group or a pipeline element
# moved the cwd of everything scanned after it: with a worktree named from
# the primary, a false allow; with the two swapped, a false deny. The cwd now
# belongs to a shell environment, and each of those is scanned in a scope of
# its own that never hands its `cd` back.
assert_deny_env "heredoc body: a cd to <worktree> does not move a later substitution" "$AGENT" \
    "cat <<'EOF'${PC_NL}cd $PC_WT${PC_NL}EOF${PC_NL}x=\$(git commit -m z)" "$PC_REPO"
assert_deny_env "heredoc body: a cd to <worktree> does not move a later command" "$AGENT" \
    "cat <<'EOF'${PC_NL}cd $PC_WT${PC_NL}EOF${PC_NL}git commit -m z" "$PC_REPO"
assert_deny_env "heredoc body (dash form): a cd to <worktree> does not move a later command" "$AGENT" \
    "cat <<-'EOF'${PC_NL}${PC_TAB}cd $PC_WT${PC_NL}${PC_TAB}EOF${PC_NL}git commit -m z" "$PC_REPO"
assert_allow_env "heredoc body: a cd to <primary> does not move a later command (worktree)" "$AGENT" \
    "cat <<'EOF'${PC_NL}cd $PC_REPO${PC_NL}EOF${PC_NL}git commit -m z" "$PC_WT"
assert_allow_env "quoted cat document: a cd to <primary> and a checkout example are inert" "$AGENT" \
    "cat > $PC_WT/examples.md <<'EOF'${PC_NL}cd $PC_REPO${PC_NL}git checkout nosuchref${PC_NL}EOF" "$PC_REPO"
# The body of an interpreter-fed heredoc keeps a scope of its own: a cd in it
# moves the lines of that body, and nothing after the delimiter.
assert_allow_env "bash fed a heredoc: cd <worktree> then commit in the body is allowed" "$AGENT" \
    "bash <<'EOF'${PC_NL}cd $PC_WT${PC_NL}git commit -m z${PC_NL}EOF" "$PC_REPO"
assert_allow_env "bash fed an unquoted heredoc: cd <worktree> then commit in the body is allowed" "$AGENT" \
    "bash <<EOF${PC_NL}cd $PC_WT${PC_NL}git commit -m z${PC_NL}EOF" "$PC_REPO"
assert_deny_env "bash fed a heredoc: its cd to <worktree> does not reach the line after the delimiter" "$AGENT" \
    "bash <<'EOF'${PC_NL}cd $PC_WT${PC_NL}EOF${PC_NL}git commit -m z" "$PC_REPO"
assert_deny_env "bash fed a heredoc: cd <primary> then commit in the body, from a worktree, is denied" "$AGENT" \
    "bash <<'EOF'${PC_NL}cd $PC_REPO${PC_NL}git commit -m z${PC_NL}EOF" "$PC_WT"
# `( ... )` is a subshell, also across physical lines; `{ ...; }` is not.
assert_deny_env "( ) group: a cd to <worktree> does not move a later substitution" "$AGENT" \
    "(cd $PC_WT && echo hi); x=\$(git commit -m z)" "$PC_REPO"
assert_deny_env "( ) group: a cd to <worktree> does not move a later command" "$AGENT" \
    "(cd $PC_WT && echo hi); git commit -m z" "$PC_REPO"
assert_deny_env "( ) group before &&: its cd does not move the commit" "$AGENT" \
    "(cd $PC_WT && echo hi) && git commit -m z" "$PC_REPO"
assert_deny_env "( ) group in an if condition: its cd does not move the commit" "$AGENT" \
    "if (cd $PC_WT); then git commit -m z; fi" "$PC_REPO"
assert_deny_env "( ) group spanning lines: its cd does not reach the next line" "$AGENT" \
    "(cd $PC_WT && echo hi);${PC_NL}git commit -m z" "$PC_REPO"
assert_deny_env "nested ( ) group: its cd does not reach the outer group's next line" "$AGENT" \
    "(${PC_NL}(cd $PC_WT && echo hi)${PC_NL}git commit -m z${PC_NL})" "$PC_REPO"
assert_allow_env "( ) group: a cd inside it moves the rest of the group" "$AGENT" \
    "(cd $PC_WT && echo hi && git commit -m z)" "$PC_REPO"
assert_allow_env "( ) group spanning lines: its cd moves the group's next line" "$AGENT" \
    "(cd $PC_WT &&${PC_NL}git commit -m z${PC_NL})" "$PC_REPO"
assert_allow_env "( ) group: a cd to <primary> does not move a later substitution (worktree)" "$AGENT" \
    "(cd $PC_REPO && echo hi); x=\$(git commit -m z)" "$PC_WT"
assert_allow_env "( ) group: a cd to <primary> does not move a later bare command (worktree)" "$AGENT" \
    "(cd $PC_REPO && echo hi); git commit -m z" "$PC_WT"
assert_allow_env "{ } is the current shell: its cd still threads to the next command" "$AGENT" \
    "{ cd $PC_WT; }; git commit -m z" "$PC_REPO"
assert_allow_env "{ } group: cd <worktree> then a commit after || is allowed" "$AGENT" \
    "{ cd $PC_WT && echo hi; } || git commit -m z" "$PC_REPO"
assert_deny_env "{ } is the current shell: its cd to <primary> threads too (worktree)" "$AGENT" \
    "{ cd $PC_REPO; }; git commit -m z" "$PC_WT"
# A pipeline element runs in a subshell of its own.
assert_deny_env "pipeline element: a cd to <worktree> does not move a later substitution" "$AGENT" \
    "cd $PC_WT | cat; x=\$(git commit -m z)" "$PC_REPO"
assert_deny_env "last pipeline element: a cd to <worktree> does not move a later command" "$AGENT" \
    "cat | cd $PC_WT; git commit -m z" "$PC_REPO"
assert_deny_env "pipeline element: a cd before && inside it does not move the commit" "$AGENT" \
    "echo hi | cd $PC_WT && git commit -m z" "$PC_REPO"
assert_allow_env "a cd before a pipeline still threads: its elements run in that cwd" "$AGENT" \
    "cd $PC_WT && git commit -m z | cat" "$PC_REPO"
assert_allow_env "pipeline element: a cd to <primary> does not move a later command (worktree)" "$AGENT" \
    "cd $PC_REPO | cat; git commit -m z" "$PC_WT"
# A backgrounded list is a child environment too.
assert_deny_env "a backgrounded cd to <worktree> does not move the next command" "$AGENT" \
    "cd $PC_WT & git commit -m z" "$PC_REPO"
assert_deny_env "a backgrounded list: its cd does not move the command after &" "$AGENT" \
    "cd $PC_WT && git commit & git commit -m z" "$PC_REPO"
# A substitution body is recorded once, against the cwd of the body: the
# segment scan no longer reads the body as commands of the line.
assert_allow_env "cd <worktree> and commit inside a double-quoted substitution is allowed" "$AGENT" \
    "echo \"\$(cd $PC_WT && git commit -m z)\"" "$PC_REPO"
assert_allow_env "cd <worktree> and commit inside an assignment substitution is allowed" "$AGENT" \
    "x=\$(cd $PC_WT && git commit -m z)" "$PC_REPO"
assert_allow_env "cd <worktree> and commit inside a backtick substitution is allowed" "$AGENT" \
    "echo \"\`cd $PC_WT && git commit -m z\`\"" "$PC_REPO"
assert_deny_env "a cd to <worktree> and echo inside a substitution does not move the next command" "$AGENT" \
    "echo \"\$(cd $PC_WT && echo hi)\"; git commit -m z" "$PC_REPO"
assert_deny_env "a commit inside a cd <worktree> substitution does not cover a commit after it" "$AGENT" \
    "echo \"\$(cd $PC_WT && git commit -m z)\"; git commit -m z" "$PC_REPO"
assert_allow_env "cd <worktree> and commit inside a substitution after a cd to <primary> (worktree)" "$AGENT" \
    "cd $PC_REPO && echo \"\$(cd $PC_WT && git commit -m z)\"" "$PC_WT"
# A substitution that spans lines runs in a scope of its own.
assert_allow_env "multi-line substitution: cd <worktree> on its first line moves the body" "$AGENT" \
    "x=\"\$(cd $PC_WT &&${PC_NL}git commit -m z${PC_NL})\"" "$PC_REPO"
assert_deny_env "multi-line substitution: cd <primary> on its first line moves the body (worktree)" "$AGENT" \
    "x=\"\$(cd $PC_REPO &&${PC_NL}git commit -m z${PC_NL})\"" "$PC_WT"
assert_deny_env "multi-line substitution: its cd does not reach the command after it" "$AGENT" \
    "x=\"\$(cd $PC_WT &&${PC_NL}git commit -m z${PC_NL})\"; git commit -m z" "$PC_REPO"
assert_deny_env "multi-line substitution: its cd to <worktree> does not move the next line" "$AGENT" \
    "x=\"\$(cd $PC_WT &&${PC_NL}echo hi)\"${PC_NL}git commit -m z" "$PC_REPO"
assert_deny_env "multi-line substitution: a commit after it runs in the cwd of the line" "$AGENT" \
    "x=\"\$(cd $PC_WT &&${PC_NL}echo hi)\" && git commit -m z" "$PC_REPO"
assert_allow_env "multi-line substitution: a commit after it runs in the cwd of the line (worktree)" "$AGENT" \
    "x=\"\$(cd $PC_REPO &&${PC_NL}echo hi)\" && git commit -m z" "$PC_WT"
assert_allow_env "a nested multi-line substitution keeps the cd of the inner body" "$AGENT" \
    "x=\"\$(echo \"\$(cd $PC_WT &&${PC_NL}git commit -m z)\"${PC_NL})\"" "$PC_REPO"
assert_allow_env "unquoted heredoc body: a multi-line substitution in it keeps its own cd" "$AGENT" \
    "cat <<EOF${PC_NL}x=\$(cd $PC_WT &&${PC_NL}git commit -m z${PC_NL})${PC_NL}EOF" "$PC_REPO"
assert_deny_env "unquoted heredoc body: a substitution's cd does not reach the line after EOF" "$AGENT" \
    "cat <<EOF${PC_NL}x=\$(cd $PC_WT && echo hi)${PC_NL}EOF${PC_NL}git commit -m z" "$PC_REPO"
# A `cd` moves the tracked cwd only behind a keyword or a same-shell builtin:
# behind a process launcher it is an external command and changes nothing.
assert_allow_env "time cd <worktree> && git commit from the primary cwd is allowed" "$AGENT" \
    "time cd $PC_WT && git commit -m z" "$PC_REPO"
assert_allow_env "command cd <worktree> && git commit from the primary cwd is allowed" "$AGENT" \
    "command cd $PC_WT && git commit -m z" "$PC_REPO"
assert_allow_env "builtin cd <worktree> && git commit from the primary cwd is allowed" "$AGENT" \
    "builtin cd $PC_WT && git commit -m z" "$PC_REPO"
assert_allow_env "cd <worktree> in a while condition moves the loop body" "$AGENT" \
    "while cd $PC_WT; do git commit -m z; break; done" "$PC_REPO"
assert_allow_env "an assignment before cd keeps the builtin" "$AGENT" \
    "FOO=1 cd $PC_WT && git commit -m z" "$PC_REPO"
assert_deny_env "sudo cd <worktree> is not the builtin: the commit stays in the primary" "$AGENT" \
    "sudo cd $PC_WT && git commit -m z" "$PC_REPO"
assert_deny_env "env cd <worktree> is not the builtin: the commit stays in the primary" "$AGENT" \
    "env FOO=1 cd $PC_WT && git commit -m z" "$PC_REPO"
assert_deny_env "timeout 5 cd <worktree> is not the builtin: the commit stays in the primary" "$AGENT" \
    "timeout 5 cd $PC_WT && git commit -m z" "$PC_REPO"

# --- #17094: the cd the shell runs, not the cd the tracker spelled ------------
# pcm_cmdidx() knew a cd only by its literal bytes and pcm_seg() read the word
# after it raw, so four cd forms moved the real cwd while the tracked one stayed
# on the worktree, and a mutation that ran in the primary checkout was judged
# against the worktree and allowed. The command word now goes through the shared
# static recognizer (_CDWORD_AWK, #16442): c''d, "c"d and c\d are the cd builtin.
# The directory is resolved the way a checkout target is (#15003) -- quote
# removal, and a variable bound by a literal assignment earlier in the same
# command -- and nothing else is expanded. What the scan cannot resolve is
# carried as an UNKNOWN cwd and the mutation is denied, because it may run in
# the primary checkout: a command word that depends on the shell (c$()d,
# ${C:-c}d, one built from a variable), a directory named through a variable
# the command does not bind (cd "$DIR"), an option word in a variable
# (cd $OPTS <dir>), and cd -, which runs to the runtime value of $OLDPWD.
# $PRIMARY and $OPTS below are unset in the hook's own environment, as a
# variable of the agent's shell always is; $X is bound by the command itself.
# A. From a worktree cwd, every row ends in the primary checkout.
assert_deny_env "c''d <primary> && git commit from a worktree cwd is denied" "$AGENT" \
    "c''d $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "\"c\"d <primary> && git commit from a worktree cwd is denied" "$AGENT" \
    "\"c\"d $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "c\\d <primary> && git commit from a worktree cwd is denied" "$AGENT" \
    "c\\d $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "c\$()d <primary> && git commit from a worktree cwd is denied" "$AGENT" \
    "c\$()d $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "\${C:-c}d <primary> && git commit from a worktree cwd is denied" "$AGENT" \
    "\${C:-c}d $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "cd \"\$PRIMARY\" (unbound) && git commit from a worktree cwd is denied" "$AGENT" \
    "cd \"\$PRIMARY\" && git commit -m x" "$PC_WT"
assert_deny_env "X=<primary>; cd \"\$X\" && git commit from a worktree cwd is denied" "$AGENT" \
    "X=$PC_REPO; cd \"\$X\" && git commit -m x" "$PC_WT"
assert_deny_env "export X=<primary>; cd \"\$X\" && git commit from a worktree cwd is denied" "$AGENT" \
    "export X=$PC_REPO; cd \"\$X\" && git commit -m x" "$PC_WT"
assert_deny_env "X=<primary> && cd \"\$X\" && git commit from a worktree cwd is denied" "$AGENT" \
    "X=$PC_REPO && cd \"\$X\" && git commit -m x" "$PC_WT"
assert_deny_env "cd \$OPTS <primary> (unbound option word) && git commit from a worktree cwd is denied" "$AGENT" \
    "cd \$OPTS $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "c''d <primary> && git checkout -b from a worktree cwd is denied" "$AGENT" \
    "c''d $PC_REPO && git checkout -b x" "$PC_WT"
assert_deny_env "c''d <primary> && git switch <branch> from a worktree cwd is denied" "$AGENT" \
    "c''d $PC_REPO && git switch other" "$PC_WT"
assert_deny_env "c\\d \"\$PRIMARY\" && gh pr checkout from a worktree cwd is denied" "$AGENT" \
    "c\\d \"\$PRIMARY\" && gh pr checkout 7" "$PC_WT"
assert_deny_env "cd \"\$PRIMARY\" && git checkout -b from a worktree cwd is denied" "$AGENT" \
    "cd \"\$PRIMARY\" && git checkout -b x" "$PC_WT"
assert_deny_env "cd \"\$PRIMARY\" && git switch <branch> from a worktree cwd is denied" "$AGENT" \
    "cd \"\$PRIMARY\" && git switch other" "$PC_WT"
assert_deny_env "cd \"\$PRIMARY\" && gh pr checkout from a worktree cwd is denied" "$AGENT" \
    "cd \"\$PRIMARY\" && gh pr checkout 7" "$PC_WT"
# Behind a keyword and its flag, behind `!` and `command`, it is the same builtin.
assert_deny_env "time -p c''d <primary> && git commit from a worktree cwd is denied" "$AGENT" \
    "time -p c''d $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "builtin c\\d <primary> && git commit from a worktree cwd is denied" "$AGENT" \
    "builtin c\\d $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "! c\$()d <primary>; git commit from a worktree cwd is denied" "$AGENT" \
    "! c\$()d $PC_REPO; git commit -m x" "$PC_WT"
assert_deny_env "command cd \"\$PRIMARY\" && git commit from a worktree cwd is denied" "$AGENT" \
    "command cd \"\$PRIMARY\" && git commit -m x" "$PC_WT"
# A command word the scan cannot resolve may be a cd.
assert_deny_env "\$EDITOR <file> && git commit from a worktree cwd is denied" "$AGENT" \
    "\$EDITOR f && git commit -m x" "$PC_WT"
# Not such a word: one whose quote runs on past the end of the line. It is not
# finished, and a newline in a word can never make it cd -- the multi-line
# substitution rows above, the tail of a multi-line string and prose in a
# heredoc body stay inert. A word ending in a backslash is a line
# continuation: it may still finish as a cd, so it stays unknown.
assert_allow_env "heredoc body: a prose word with an apostrophe is not a cd (worktree body)" "$AGENT" \
    "cd $PC_WT && cat > notes.md <<'EOF'${PC_NL}It's prose${PC_NL}git commit -m x${PC_NL}EOF" "$PC_REPO"
assert_deny_env "heredoc body: its own cwd is still judged (primary body, from a worktree)" "$AGENT" \
    "cd $PC_REPO && cat > notes.md <<'EOF'${PC_NL}It's prose${PC_NL}git commit -m x${PC_NL}EOF" "$PC_WT"
assert_allow_env "a multi-line string whose next line starts with an apostrophe word is inert (worktree)" "$AGENT" \
    "gh issue comment 7 --body \"line one${PC_NL}it's two\" && git commit -m x" "$PC_WT"
assert_deny_env "a multi-line string whose next line starts with an apostrophe word: the commit still runs in the primary" "$AGENT" \
    "gh issue comment 7 --body \"line one${PC_NL}it's two\" && git commit -m x" "$PC_REPO"
assert_deny_env "a word ending in a backslash is a line continuation: cd split across lines is denied" "$AGENT" \
    "c\"\\${PC_NL}d\" $PC_REPO${PC_NL}git commit -m x" "$PC_WT"
# Inside a substitution, and across the operators of the line.
assert_deny_env "c''d <primary> then a commit inside a substitution, from a worktree cwd, is denied" "$AGENT" \
    "echo \"\$(c''d $PC_REPO && git commit -m z)\"" "$PC_WT"
assert_deny_env "cd \"\$PRIMARY\" && cd <relative> && git commit stays denied" "$AGENT" \
    "cd \"\$PRIMARY\" && cd sub && git commit -m x" "$PC_WT"
assert_deny_env "cd <relative> && cd \"\$PRIMARY\" && git commit is denied" "$AGENT" \
    "cd sub && cd \"\$PRIMARY\" && git commit -m x" "$PC_WT"
assert_deny_env "cd \"\$PRIMARY\"; git commit is denied" "$AGENT" \
    "cd \"\$PRIMARY\"; git commit -m x" "$PC_WT"
assert_deny_env "cd \"\$PRIMARY\" && git checkout <unresolved target> is denied" "$AGENT" \
    "cd \"\$PRIMARY\" && git checkout nosuchref" "$PC_WT"
# `cd -` runs to the runtime value of $OLDPWD.
assert_deny_env "cd - && git commit from a worktree cwd is denied" "$AGENT" \
    "cd - && git commit -m x" "$PC_WT"
# B. From the primary cwd, `cd <worktree> && cd -` is back in the primary.
assert_deny_env "cd <worktree> && cd - && git commit from the primary cwd is denied" "$AGENT" \
    "cd $PC_WT && cd - && git commit -m x" "$PC_REPO"
assert_deny_env "cd <worktree> && cd - && git checkout -b from the primary cwd is denied" "$AGENT" \
    "cd $PC_WT && cd - && git checkout -b x" "$PC_REPO"
assert_deny_env "cd <worktree> && cd -; gh pr checkout from the primary cwd is denied" "$AGENT" \
    "cd $PC_WT && cd -; gh pr checkout 7" "$PC_REPO"
assert_deny_env "cd \"\$WT\" && cd - && git commit from the primary cwd is denied" "$AGENT" \
    "cd \"\$WT\" && cd - && git commit -m x" "$PC_REPO"
assert_deny_env "pipeline element: cd <worktree> && cd - && git commit ends in the primary" "$AGENT" \
    "cd $PC_WT && cd - && git commit -m x | cat" "$PC_REPO"
assert_deny_env "( ) group: cd <worktree> && cd - && git commit ends in the primary" "$AGENT" \
    "(cd $PC_WT && cd - && git commit -m x)" "$PC_REPO"
# C. A cd that really stays in the worktree keeps allowing, from the primary cwd.
assert_allow_env "cd \"<worktree>\" && git commit from the primary cwd is allowed" "$AGENT" \
    "cd \"$PC_WT\" && git commit -m x" "$PC_REPO"
assert_allow_env "c''d \"<worktree>\" && git commit from the primary cwd is allowed" "$AGENT" \
    "c''d \"$PC_WT\" && git commit -m x" "$PC_REPO"
assert_allow_env "\"c\"d <worktree> && git commit from the primary cwd is allowed" "$AGENT" \
    "\"c\"d $PC_WT && git commit -m x" "$PC_REPO"
assert_allow_env "c\\d \"<worktree>\" && git commit from the primary cwd is allowed" "$AGENT" \
    "c\\d \"$PC_WT\" && git commit -m x" "$PC_REPO"
assert_allow_env "X=<worktree>; cd \"\$X\" && git commit from the primary cwd is allowed" "$AGENT" \
    "X=$PC_WT; cd \"\$X\" && git commit -m x" "$PC_REPO"
assert_allow_env "export X=<worktree>; cd \"\$X\" && git switch <branch> from the primary cwd is allowed" "$AGENT" \
    "export X=$PC_WT; cd \"\$X\" && git switch other" "$PC_REPO"
assert_allow_env "X=<worktree> && cd \"\$X\" && git checkout -b from the primary cwd is allowed" "$AGENT" \
    "X=$PC_WT && cd \"\$X\" && git checkout -b x" "$PC_REPO"
assert_allow_env "c''d \"<worktree>\" && gh pr checkout from the primary cwd is allowed" "$AGENT" \
    "c''d \"$PC_WT\" && gh pr checkout 7" "$PC_REPO"
assert_allow_env "time -p c''d <worktree> && git commit from the primary cwd is allowed" "$AGENT" \
    "time -p c''d $PC_WT && git commit -m x" "$PC_REPO"
assert_allow_env "builtin c\\d \"<worktree>\" && git commit from the primary cwd is allowed" "$AGENT" \
    "builtin c\\d \"$PC_WT\" && git commit -m x" "$PC_REPO"
assert_allow_env "a commit after a disguised cd <worktree> inside a substitution is allowed" "$AGENT" \
    "echo \"\$(c''d \"$PC_WT\" && git commit -m z)\"" "$PC_REPO"
assert_allow_env "cd <worktree> && cd <relative> && git commit from the primary cwd is allowed" "$AGENT" \
    "cd $PC_WT && cd sub && git commit -m x" "$PC_REPO"
# An unknown cwd is sticky through a relative cd and replaced by an absolute one.
assert_allow_env "cd \"\$X\" then c''d \"<worktree>\": the commit is judged in the worktree" "$AGENT" \
    "cd \"\$X\" && c''d \"$PC_WT\" && git commit -m x" "$PC_REPO"
# D. An unknown cwd is denied only where the primary checkout itself would be:
# the return to the default branch, a file restore, help and an absolute -C
# keep their allowances. A bare <path> restore needs the checkout to be told
# from a branch, so it is denied here.
assert_allow_env "cd \"\$PRIMARY\" && git checkout main is allowed" "$AGENT" \
    "cd \"\$PRIMARY\" && git checkout main" "$PC_REPO"
assert_allow_env "cd \"\$PRIMARY\" && git switch main is allowed" "$AGENT" \
    "cd \"\$PRIMARY\" && git switch main" "$PC_REPO"
assert_allow_env "cd \"\$PRIMARY\" && git checkout -- <file> is allowed" "$AGENT" \
    "cd \"\$PRIMARY\" && git checkout -- somefile" "$PC_REPO"
assert_allow_env "cd \"\$PRIMARY\" && git commit -h is allowed" "$AGENT" \
    "cd \"\$PRIMARY\" && git commit -h" "$PC_REPO"
assert_allow_env "cd \"\$PRIMARY\" && git -C \"<worktree>\" commit is allowed" "$AGENT" \
    "cd \"\$PRIMARY\" && git -C \"$PC_WT\" commit -m x" "$PC_REPO"
assert_deny_env "cd \"\$PRIMARY\" && git checkout <path> cannot be told from a branch: denied" "$AGENT" \
    "cd \"\$PRIMARY\" && git checkout somefile" "$PC_REPO"
# E. The unknown cwd stays in the environment that ran the cd.
assert_allow_env "pipeline element: cd \"\$PRIMARY\" does not move a later command (worktree)" "$AGENT" \
    "cd \"\$PRIMARY\" | cat; git commit -m x" "$PC_WT"
assert_allow_env "( ) group: cd \"\$PRIMARY\" does not move a later command (worktree)" "$AGENT" \
    "(cd \"\$PRIMARY\" && echo hi); git commit -m x" "$PC_WT"
assert_allow_env "a backgrounded cd \"\$PRIMARY\" does not move the next command (worktree)" "$AGENT" \
    "cd \"\$PRIMARY\" & git commit -m x" "$PC_WT"
assert_allow_env "a substitution body: cd \"\$PRIMARY\" does not move the next command (worktree)" "$AGENT" \
    "echo \"\$(cd \"\$PRIMARY\" && echo hi)\"; git commit -m x" "$PC_WT"
assert_allow_env "heredoc body: cd \"\$PRIMARY\" does not move a later command (worktree)" "$AGENT" \
    "cat <<'EOF'${PC_NL}cd \"\$PRIMARY\"${PC_NL}EOF${PC_NL}git commit -m x" "$PC_WT"
assert_allow_env "cd \"\$PRIMARY\" then a disguised cd <worktree> in a substitution is allowed (worktree)" "$AGENT" \
    "cd \"\$PRIMARY\" && echo \"\$(c''d \"$PC_WT\" && git commit -m z)\"" "$PC_WT"
# F. Behind a process launcher a cd, disguised or not, is not the builtin.
assert_deny_env "sudo c''d <worktree> is not the builtin: the commit stays in the primary" "$AGENT" \
    "sudo c''d $PC_WT && git commit -m z" "$PC_REPO"
assert_deny_env "env c\$()d <worktree> is not the builtin: the commit stays in the primary" "$AGENT" \
    "env c\$()d $PC_WT && git commit -m z" "$PC_REPO"
assert_deny_env "sudo -u c\$()d <worktree> is not the builtin: the commit stays in the primary" "$AGENT" \
    "sudo -u c\$()d $PC_WT && git commit -m z" "$PC_REPO"
# The deny for an unknown cwd cannot name a checkout, so it names the remedy.
TOTAL=$((TOTAL + 1))
PC_OUT=$(run_guard_env "$AGENT" "cd \"\$PRIMARY\" && git commit -m x" "$PC_WT") || true
if echo "$PC_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason' | grep -q 'cannot resolve' \
   && echo "$PC_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason' | grep -q 'worktree.sh <issue-number>'; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: the unknown-directory deny names the remedy and worktree.sh"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: the unknown-directory deny names the remedy and worktree.sh: $PC_OUT"
fi

# --- #17149: the directory the command really runs in --------------------------
# Four more ways resolve_primary_mutations() judged a mutation against a
# directory it does not run in, found while building #17094. Every deny row
# that starts in a worktree cwd ends in the primary checkout, and the reverse;
# each was measured against real bash 5.2.21. $PRIMARY, $T, $N, $R, $USER and
# $CMD are unset in the hook's own environment, as a variable of the agent's
# shell always is; $X, $T, $O and $TIMEOUT are bound where a row binds them.
#
# A. The operand of `git -C` was read raw: `"$PRIMARY"` stayed a quoted word, a
# directory that does not exist, and the shell side skipped the record at its
# -d test. It is resolved like a cd's directory now, and what the scan cannot
# resolve is the UNKNOWN cwd (#17094).
assert_deny_env "git -C \"\$PRIMARY\" commit from a worktree cwd is denied" "$AGENT" \
    "git -C \"\$PRIMARY\" commit -m x" "$PC_WT"
assert_deny_env "git -C \"\$PRIMARY\" checkout -b from a worktree cwd is denied" "$AGENT" \
    "git -C \"\$PRIMARY\" checkout -b x" "$PC_WT"
assert_deny_env "git -C \"\$PRIMARY\" switch <branch> from a worktree cwd is denied" "$AGENT" \
    "git -C \"\$PRIMARY\" switch other" "$PC_WT"
assert_deny_env "X=<primary>; git -C \"\$X\" commit from a worktree cwd is denied" "$AGENT" \
    "X=$PC_REPO; git -C \"\$X\" commit -m x" "$PC_WT"
assert_deny_env "export X=<primary>; git -C \"\$X\" commit from a worktree cwd is denied" "$AGENT" \
    "export X=$PC_REPO; git -C \"\$X\" commit -m x" "$PC_WT"
assert_deny_env "X=<primary> && git -C \"\$X\" commit from a worktree cwd is denied" "$AGENT" \
    "X=$PC_REPO && git -C \"\$X\" commit -m x" "$PC_WT"
assert_deny_env "a quoted \$HOME in -C is a variable the command does not bind: denied" "$AGENT" \
    "git -C \"\$HOME\" commit -m x" "$PC_WT"
assert_deny_env "a command substitution as the -C operand is denied" "$AGENT" \
    "git -C \$(echo $PC_REPO) commit -m x" "$PC_WT"
assert_deny_env "a quoted command substitution as the -C operand is denied" "$AGENT" \
    "git -C \"\$(echo $PC_REPO)\" commit -m x" "$PC_WT"
assert_deny_env "an unknown cwd is sticky through a relative -C: cd \"\$PRIMARY\" && git -C sub commit" "$AGENT" \
    "cd \"\$PRIMARY\" && git -C sub commit -m x" "$PC_WT"
assert_deny_env "> /dev/null git -C \"\$PRIMARY\" commit from a worktree cwd is denied" "$AGENT" \
    "> /dev/null git -C \"\$PRIMARY\" commit -m x" "$PC_WT"
assert_deny_env "cd <primary> && git -C \"\$X\" commit is denied: an unresolved -C keeps the primary" "$AGENT" \
    "cd $PC_REPO && git -C \"\$X\" commit -m x" "$PC_WT"
# A -C operand the scan resolves is judged where it runs.
assert_allow_env "X=<worktree>; git -C \"\$X\" commit from the primary cwd is allowed" "$AGENT" \
    "X=$PC_WT; git -C \"\$X\" commit -m x" "$PC_REPO"
assert_allow_env "export X=<worktree>; git -C \"\$X\" switch <branch> from the primary cwd is allowed" "$AGENT" \
    "export X=$PC_WT; git -C \"\$X\" switch other" "$PC_REPO"
assert_allow_env "X=<worktree> && git -C \"\$X\" checkout -b from the primary cwd is allowed" "$AGENT" \
    "X=$PC_WT && git -C \"\$X\" checkout -b x" "$PC_REPO"
assert_allow_env "git -C \"<worktree>\" commit from the primary cwd is allowed" "$AGENT" \
    "git -C \"$PC_WT\" commit -m x" "$PC_REPO"
assert_allow_env "git -C <worktree> commit from the primary cwd is allowed" "$AGENT" \
    "git -C $PC_WT commit -m x" "$PC_REPO"
assert_allow_env "git -C \"\" moves nowhere: a commit inside a worktree is allowed" "$AGENT" \
    "git -C \"\" commit -m x" "$PC_WT"
assert_allow_env "git -C \"\$X\" then -C \"<worktree>\": an absolute -C replaces the unknown cwd" "$AGENT" \
    "git -C \"\$X\" -C \"$PC_WT\" commit -m x" "$PC_REPO"
assert_allow_env "git -C <worktree> && git -C sub commit from the primary cwd is allowed (a relative -C joins)" "$AGENT" \
    "git -C $PC_WT && git -C sub commit -m x" "$PC_REPO"
# Against an unknown cwd only what a primary checkout itself allows is allowed.
assert_allow_env "git -C \"\$PRIMARY\" commit -h is allowed" "$AGENT" "git -C \"\$PRIMARY\" commit -h" "$PC_WT"
assert_allow_env "git -C \"\$PRIMARY\" checkout main is allowed" "$AGENT" "git -C \"\$PRIMARY\" checkout main" "$PC_WT"
assert_allow_env "git -C \"\$PRIMARY\" checkout -- <file> is allowed" "$AGENT" \
    "git -C \"\$PRIMARY\" checkout -- somefile" "$PC_WT"
assert_allow_env "git -C \"\$PRIMARY\" status is allowed (read-only)" "$AGENT" "git -C \"\$PRIMARY\" status" "$PC_WT"
assert_deny_env "git -C \"\$PRIMARY\" checkout <path> cannot be told from a branch: denied" "$AGENT" \
    "git -C \"\$PRIMARY\" checkout somefile" "$PC_WT"
# B. A redirection may precede the command word. The walk ended at the
# redirection word, so the cd behind it was never the command word. A
# redirection word is `[io-number]operator` with its target attached or as
# the next word; a live substitution in the target was blanked to spaces and
# cut into further words, which are one word to bash.
assert_deny_env "> /dev/null cd <primary> && git commit from a worktree cwd is denied" "$AGENT" \
    "> /dev/null cd $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "2>/dev/null c''d <primary> && git commit from a worktree cwd is denied" "$AGENT" \
    "2>/dev/null c''d $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "2> log c\\d <primary> && git commit from a worktree cwd is denied" "$AGENT" \
    "2> log c\\d $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "&> /dev/null cd \"\$PRIMARY\" && git commit from a worktree cwd is denied" "$AGENT" \
    "&> /dev/null cd \"\$PRIMARY\" && git commit -m x" "$PC_WT"
assert_deny_env ">> log cd <primary> && git checkout -b from a worktree cwd is denied" "$AGENT" \
    ">> log cd $PC_REPO && git checkout -b x" "$PC_WT"
assert_deny_env "< /dev/null cd <primary> && git switch <branch> from a worktree cwd is denied" "$AGENT" \
    "< /dev/null cd $PC_REPO && git switch other" "$PC_WT"
assert_deny_env "&> /dev/null cd <primary> && gh pr checkout from a worktree cwd is denied" "$AGENT" \
    "&> /dev/null cd $PC_REPO && gh pr checkout 7" "$PC_WT"
assert_deny_env "<<< x cd <primary> && git commit from a worktree cwd is denied" "$AGENT" \
    "<<< x cd $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "a heredoc opener before the command word: <<EOF cd <primary> && git commit is denied" "$AGENT" \
    "<<EOF cd $PC_REPO && git commit -m x${PC_NL}EOF" "$PC_WT"
assert_deny_env "a quoted target with a blank: > \"my log\" cd <primary> && git commit is denied" "$AGENT" \
    "> \"my log\" cd $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "a substitution as the target: < \$(echo f) c''d <primary> && git commit is denied" "$AGENT" \
    "< \$(echo f) c''d $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "a backtick substitution as the target: < \`echo f\` c''d <primary> && git commit is denied" "$AGENT" \
    "< \`echo f\` c''d $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "a process substitution as the target: < <(cat) c''d <primary> && git commit is denied" "$AGENT" \
    "< <(cat) c''d $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "a quoted parenthesis as the target: > \"(\" c''d <primary> && git commit is denied" "$AGENT" \
    "> \"(\" c''d $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "if > /dev/null git commit -m z; then ... is denied in the primary" "$AGENT" \
    "if > /dev/null git commit -m z; then echo y; fi" "$PC_REPO"
assert_deny_env "> /dev/null git commit -m z in the primary is denied" "$AGENT" \
    "> /dev/null git commit -m z" "$PC_REPO"
assert_deny_env "an assignment whose body is a live substitution: X=\$(true) git commit in the primary is denied" "$AGENT" \
    "X=\$(true) git commit -m z" "$PC_REPO"
assert_allow_env "> /dev/null git commit -m z inside a worktree is allowed" "$AGENT" \
    "> /dev/null git commit -m z" "$PC_WT"
assert_allow_env "a quoted redirection operator is a word: echo '>' git commit is allowed" "$AGENT" \
    "echo '>' git commit -m z" "$PC_REPO"
assert_allow_env "< \$(echo f) echo hi is allowed" "$AGENT" "< \$(echo f) echo hi" "$PC_REPO"
assert_allow_env "< <(cat) echo hi is allowed" "$AGENT" "< <(cat) echo hi" "$PC_REPO"
assert_allow_env "< \`echo f\` echo hi is allowed" "$AGENT" "< \`echo f\` echo hi" "$PC_REPO"
assert_allow_env "X=\$(true) git status is allowed (read-only)" "$AGENT" "X=\$(true) git status" "$PC_REPO"
assert_allow_env "X=\$(true) git commit inside a worktree is allowed" "$AGENT" "X=\$(true) git commit -m z" "$PC_WT"
# C. pushd and popd change the directory of this shell as cd does, and were not
# in the cd arm at all. `pushd <dir>` is read like a cd; every form that moves
# to an entry of the runtime directory stack is the UNKNOWN cwd.
assert_deny_env "pushd <primary> && git commit from a worktree cwd is denied" "$AGENT" \
    "pushd $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "pushd \"\$PRIMARY\" (unbound) && git commit from a worktree cwd is denied" "$AGENT" \
    "pushd \"\$PRIMARY\" && git commit -m x" "$PC_WT"
assert_deny_env "p\"\"ushd <primary> && git checkout -b from a worktree cwd is denied" "$AGENT" \
    "p\"\"ushd $PC_REPO && git checkout -b x" "$PC_WT"
assert_deny_env "pushd <primary> >/dev/null && git switch <branch> from a worktree cwd is denied" "$AGENT" \
    "pushd $PC_REPO >/dev/null && git switch other" "$PC_WT"
assert_deny_env "pushd <primary> &>/dev/null; gh pr checkout from a worktree cwd is denied" "$AGENT" \
    "pushd $PC_REPO &>/dev/null; gh pr checkout 7" "$PC_WT"
assert_deny_env "command pushd <primary> && git commit from a worktree cwd is denied" "$AGENT" \
    "command pushd $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "time pushd <primary> && git commit from a worktree cwd is denied" "$AGENT" \
    "time pushd $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "> /dev/null pushd <primary> && git commit from a worktree cwd is denied" "$AGENT" \
    "> /dev/null pushd $PC_REPO && git commit -m x" "$PC_WT"
assert_deny_env "X=<primary>; pushd \"\$X\" && git commit from a worktree cwd is denied" "$AGENT" \
    "X=$PC_REPO; pushd \"\$X\" && git commit -m x" "$PC_WT"
assert_deny_env "echo \"\$(pushd <primary> >/dev/null && git commit -m z)\": a pushd inside a substitution" "$AGENT" \
    "echo \"\$(pushd $PC_REPO >/dev/null && git commit -m z)\"" "$PC_WT"
assert_deny_env "(pushd <primary> >/dev/null && git commit -m z): a pushd inside a group" "$AGENT" \
    "(pushd $PC_REPO >/dev/null && git commit -m z)" "$PC_WT"
assert_deny_env "pushd +1 moves to a directory-stack entry: pushd +1 && git commit in the primary is denied" "$AGENT" \
    "pushd +1 && git commit -m x" "$PC_REPO"
assert_deny_env "pushd -0 moves to a directory-stack entry: denied in the primary" "$AGENT" \
    "pushd -0 && git commit -m x" "$PC_REPO"
assert_deny_env "pushd - runs to \$OLDPWD: pushd - && git commit in the primary is denied" "$AGENT" \
    "pushd - && git commit -m x" "$PC_REPO"
assert_deny_env "a bare pushd swaps the top two entries: pushd && git commit in the primary is denied" "$AGENT" \
    "pushd && git commit -m x" "$PC_REPO"
assert_deny_env "popd moves to a directory-stack entry: popd && git commit in the primary is denied" "$AGENT" \
    "popd && git commit -m x" "$PC_REPO"
assert_deny_env "popd +0 moves to a directory-stack entry: denied in the primary" "$AGENT" \
    "popd +0 && git commit -m x" "$PC_REPO"
assert_deny_env "pushd <worktree> >/dev/null && popd >/dev/null && git commit from the primary cwd is denied" "$AGENT" \
    "pushd $PC_WT >/dev/null && popd >/dev/null && git commit -m x" "$PC_REPO"
assert_deny_env "pushd <worktree> && git commit && popd && git commit: the second commit is in the primary" "$AGENT" \
    "pushd $PC_WT >/dev/null && git commit -m x && popd >/dev/null && git commit -m x" "$PC_REPO"
assert_allow_env "pushd \"<worktree>\" && git commit from the primary cwd is allowed" "$AGENT" \
    "pushd \"$PC_WT\" && git commit -m x" "$PC_REPO"
assert_allow_env "X=<worktree>; pushd \"\$X\" && git commit from the primary cwd is allowed" "$AGENT" \
    "X=$PC_WT; pushd \"\$X\" && git commit -m x" "$PC_REPO"
assert_allow_env "pushd <worktree> && cd sub && git commit from the primary cwd is allowed" "$AGENT" \
    "pushd $PC_WT && cd sub && git commit -m x" "$PC_REPO"
assert_allow_env "pushd -n <primary> only pushes: the commit stays in the worktree (allowed)" "$AGENT" \
    "pushd -n $PC_REPO && git commit -m x" "$PC_WT"
assert_allow_env "O=-n; pushd \$O <primary> only pushes: allowed from a worktree" "$AGENT" \
    "O=-n; pushd \$O $PC_REPO && git commit -m x" "$PC_WT"
assert_allow_env "popd -n does not move: allowed from a worktree" "$AGENT" "popd -n && git commit -m x" "$PC_WT"
assert_allow_env "popd -n +1 does not move: allowed from a worktree" "$AGENT" "popd -n +1 && git commit -m x" "$PC_WT"
assert_allow_env "pushd \"\" pushes the cwd again and moves nowhere: allowed from a worktree" "$AGENT" \
    "pushd \"\" && git commit -m x" "$PC_WT"
assert_deny_env "pushd \"\" moves nowhere: a commit in the primary stays denied" "$AGENT" \
    "pushd \"\" && git commit -m x" "$PC_REPO"
assert_allow_env "pipeline element: pushd <primary> does not move a later command (worktree)" "$AGENT" \
    "pushd $PC_REPO | cat; git commit -m x" "$PC_WT"
assert_allow_env "( ) group: pushd <primary> does not move a later command (worktree)" "$AGENT" \
    "(pushd $PC_REPO); git commit -m x" "$PC_WT"
assert_allow_env "a backgrounded pushd <primary> does not move the next command (worktree)" "$AGENT" \
    "pushd $PC_REPO & git commit -m x" "$PC_WT"
assert_allow_env "timeout 5 pushd <primary> is not the builtin: the commit stays in the worktree" "$AGENT" \
    "timeout 5 pushd $PC_REPO && git commit -m x" "$PC_WT"
assert_allow_env "pushd +1 without a mutation is allowed (the cwd is unknown, nothing is judged)" "$AGENT" \
    "pushd +1" "$PC_REPO"
assert_allow_env "popd without a mutation is allowed" "$AGENT" "popd" "$PC_REPO"
assert_allow_env "pushd <worktree> && popd is back in the primary with no mutation: allowed" "$AGENT" \
    "pushd $PC_WT && popd" "$PC_REPO"
assert_allow_env "echo pushd <primary>: an argument is not the command word" "$AGENT" "echo pushd $PC_REPO" "$PC_REPO"
assert_allow_env "'pushd' <primary> quoted is a word: an argument is not the command word" "$AGENT" \
    "echo 'pushd' $PC_REPO" "$PC_REPO"
# D. Behind a launcher, a word that is not literally an option or a duration
# ended the walk before `git`, and nothing was recorded. It is what a literal
# assignment earlier in the same command makes of it; one the scan cannot
# resolve may be the duration, an option or an operand, so the walk goes on.
assert_deny_env "timeout \"\$T\" git commit in the primary is denied (T=5 in the agent's shell)" "$AGENT" \
    "timeout \"\$T\" git commit -m z" "$PC_REPO"
assert_deny_env "TIMEOUT=5; timeout \$TIMEOUT git commit in the primary is denied" "$AGENT" \
    "TIMEOUT=5; timeout \$TIMEOUT git commit -m z" "$PC_REPO"
assert_deny_env "nice \"\$N\" git commit in the primary is denied" "$AGENT" "nice \"\$N\" git commit -m z" "$PC_REPO"
assert_deny_env "env \"FOO=bar\" git commit in the primary is denied" "$AGENT" "env \"FOO=bar\" git commit -m z" "$PC_REPO"
assert_deny_env "timeout \$(echo 5) git commit in the primary is denied" "$AGENT" "timeout \$(echo 5) git commit -m z" "$PC_REPO"
assert_deny_env "timeout 5 > /dev/null git commit in the primary is denied" "$AGENT" \
    "timeout 5 > /dev/null git commit -m z" "$PC_REPO"
assert_deny_env "xargs -I \"\$R\" git commit in the primary is denied" "$AGENT" "xargs -I \"\$R\" git commit -m z" "$PC_REPO"
assert_deny_env "timeout \"\$T\" git checkout -b in the primary is denied" "$AGENT" "timeout \"\$T\" git checkout -b x" "$PC_REPO"
assert_deny_env "cd <primary> && timeout \"\$T\" git commit from a worktree cwd is denied" "$AGENT" \
    "cd $PC_REPO && timeout \"\$T\" git commit -m z" "$PC_WT"
assert_allow_env "T=5; timeout \"\$T\" git commit inside a worktree is allowed" "$AGENT" \
    "T=5; timeout \"\$T\" git commit -m z" "$PC_WT"
assert_allow_env "TIMEOUT=5; timeout \$TIMEOUT git commit inside a worktree is allowed" "$AGENT" \
    "TIMEOUT=5; timeout \$TIMEOUT git commit -m z" "$PC_WT"
assert_allow_env "cd <worktree> && timeout \"\$T\" git commit from the primary cwd is allowed" "$AGENT" \
    "cd $PC_WT && timeout \"\$T\" git commit -m z" "$PC_REPO"
assert_allow_env "T=5; timeout \"\$T\" git status is allowed (read-only)" "$AGENT" "T=5; timeout \"\$T\" git status" "$PC_REPO"
assert_allow_env "T=5; timeout \"\$T\" git commit -h is allowed" "$AGENT" "T=5; timeout \"\$T\" git commit -h" "$PC_REPO"
assert_allow_env "T=5; timeout \"\$T\" git checkout main is allowed" "$AGENT" "T=5; timeout \"\$T\" git checkout main" "$PC_REPO"
assert_allow_env "timeout \"\$T\" echo hi is allowed (no mutation)" "$AGENT" "timeout \"\$T\" echo hi" "$PC_REPO"
assert_allow_env "timeout 5 echo git commit names no record: allowed" "$AGENT" "timeout 5 echo git commit -m z" "$PC_REPO"
assert_allow_env "timeout \"\$T\" echo hi && git commit inside a worktree is allowed" "$AGENT" \
    "timeout \"\$T\" echo hi && git commit -m z" "$PC_WT"
assert_allow_env "sudo -u \"\$USER\" echo git commit is allowed (the operand of -u is stepped over)" "$AGENT" \
    "sudo -u \"\$USER\" echo git commit -m z" "$PC_REPO"
assert_allow_env "xargs -I \"\$R\" echo git commit is allowed" "$AGENT" "xargs -I \"\$R\" echo git commit -m z" "$PC_REPO"
assert_allow_env "timeout \"\$T\" bash -c 'git commit -m z' stays out of scope (#14973)" "$AGENT" \
    "timeout \"\$T\" bash -c 'git commit -m z'" "$PC_REPO"
# FAIL-CLOSED on purpose: a word the scan cannot resolve may be the command
# itself, and a git mutation named later in the segment is then its argument.
# A resolved word still ends the walk where it is the command.
assert_deny_env "timeout \"\$CMD\" git commit denies in the primary: the unresolved word may be the command (fail closed)" "$AGENT" \
    "timeout \"\$CMD\" git commit -m z" "$PC_REPO"
assert_allow_env "timeout \"\$T\" echo git commit is no record: the resolved command word ends the walk" "$AGENT" \
    "timeout \"\$T\" echo git commit -m z" "$PC_REPO"
# The deny for an unknown cwd cannot name a checkout; it names -C among its causes.
TOTAL=$((TOTAL + 1))
PC_OUT=$(run_guard_env "$AGENT" "git -C \"\$PRIMARY\" commit -m x" "$PC_WT") || true
if echo "$PC_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason' | grep -q 'cannot resolve' \
   && echo "$PC_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason' | grep -q -- 'git -C /abs/path'; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: the unknown-directory deny names git -C /abs/path as the remedy"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: the unknown-directory deny names git -C /abs/path as the remedy: $PC_OUT"
fi

# --- #17159: the directory option of a launcher --------------------------------
# env changes directory with -C / --chdir and sudo with -D / --chdir, so the
# command behind them runs in that directory. The walk behind a launcher knew
# options, durations and the operand of a lone flag, and nothing about which
# operand relocates the command, so the record carried the cwd of the segment:
# from a worktree, `env -C "$PRIMARY" git commit -m x` committed in the
# primary and was allowed. The operand is resolved like a `git -C` operand
# now: what the scan cannot resolve is the UNKNOWN cwd (#17094). $PRIMARY is
# unset in the hook's own environment; $WT is bound where a row binds it.
# Measured against GNU coreutils 9.4 (`env --chdir <dir>`, `env -iC <dir>`,
# `env --chd=<dir>` and `env -C a -C b` all run the command in the directory
# named) and sudo 1.9.15 (`-D, --chdir=directory`; its `-C` is --close-from).
# A. The five reproductions of the issue, and the same option written apart.
assert_deny_env "env -C \"\$PRIMARY\" git commit from a worktree cwd is denied" "$AGENT" \
    "env -C \"\$PRIMARY\" git commit -m x" "$PC_WT"
assert_deny_env "env --chdir=\"\$PRIMARY\" git commit from a worktree cwd is denied" "$AGENT" \
    "env --chdir=\"\$PRIMARY\" git commit -m x" "$PC_WT"
assert_deny_env "env -i -C \"\$PRIMARY\" git commit from a worktree cwd is denied" "$AGENT" \
    "env -i -C \"\$PRIMARY\" git commit -m x" "$PC_WT"
assert_deny_env "sudo --chdir=\"\$PRIMARY\" git commit from a worktree cwd is denied" "$AGENT" \
    "sudo --chdir=\"\$PRIMARY\" git commit -m x" "$PC_WT"
assert_deny_env "timeout 5 env -C \"\$PRIMARY\" git commit from a worktree cwd is denied" "$AGENT" \
    "timeout 5 env -C \"\$PRIMARY\" git commit -m x" "$PC_WT"
assert_deny_env "env --chdir \"\$PRIMARY\" (written apart) git commit from a worktree cwd is denied" "$AGENT" \
    "env --chdir \"\$PRIMARY\" git commit -m x" "$PC_WT"
assert_deny_env "sudo --chdir \"\$PRIMARY\" (written apart) git commit from a worktree cwd is denied" "$AGENT" \
    "sudo --chdir \"\$PRIMARY\" git commit -m x" "$PC_WT"
assert_deny_env "env -C \"\$PRIMARY\" git switch <branch> from a worktree cwd is denied" "$AGENT" \
    "env -C \"\$PRIMARY\" git switch other" "$PC_WT"
assert_deny_env "env -C \"\$PRIMARY\" git checkout -b from a worktree cwd is denied" "$AGENT" \
    "env -C \"\$PRIMARY\" git checkout -b x" "$PC_WT"
assert_deny_env "env -C \"\$PRIMARY\" gh pr checkout from a worktree cwd is denied" "$AGENT" \
    "env -C \"\$PRIMARY\" gh pr checkout 7" "$PC_WT"
assert_deny_env "X=<primary>; env -C \"\$X\" git commit from a worktree cwd is denied" "$AGENT" \
    "X=$PC_REPO; env -C \"\$X\" git commit -m x" "$PC_WT"
assert_deny_env "env -C \$(echo <primary>) git commit from a worktree cwd is denied" "$AGENT" \
    "env -C \$(echo $PC_REPO) git commit -m x" "$PC_WT"
# B. A directory the scan resolves is judged where the command runs: every
# deny row that starts in a worktree cwd names the primary, and the reverse.
assert_deny_env "env -C <primary> git commit from a worktree cwd is denied" "$AGENT" \
    "env -C $PC_REPO git commit -m x" "$PC_WT"
assert_deny_env "env --chdir=<primary> git commit from a worktree cwd is denied" "$AGENT" \
    "env --chdir=$PC_REPO git commit -m x" "$PC_WT"
assert_deny_env "env --chd=<primary> (an abbreviation) git commit from a worktree cwd is denied" "$AGENT" \
    "env --chd=$PC_REPO git commit -m x" "$PC_WT"
assert_deny_env "env -C<primary> (attached) git commit from a worktree cwd is denied" "$AGENT" \
    "env -C$PC_REPO git commit -m x" "$PC_WT"
assert_deny_env "env -C\"<primary>\" (attached, a quoted operand) git commit from a worktree cwd is denied" "$AGENT" \
    "env -C\"$PC_REPO\" git commit -m x" "$PC_WT"
assert_deny_env "env \"-C<primary>\" (the whole option one word) git commit from a worktree cwd is denied" "$AGENT" \
    "env \"-C$PC_REPO\" git commit -m x" "$PC_WT"
assert_deny_env "env -C\"\$PRIMARY\" (attached, unbound) git commit from a worktree cwd is denied" "$AGENT" \
    "env -C\"\$PRIMARY\" git commit -m x" "$PC_WT"
assert_deny_env "env -iC <primary> (a bundle) git commit from a worktree cwd is denied" "$AGENT" \
    "env -iC $PC_REPO git commit -m x" "$PC_WT"
assert_deny_env "sudo -D <primary> git commit from a worktree cwd is denied" "$AGENT" \
    "sudo -D $PC_REPO git commit -m x" "$PC_WT"
assert_deny_env "sudo --chdir <primary> (written apart) git commit from a worktree cwd is denied" "$AGENT" \
    "sudo --chdir $PC_REPO git commit -m x" "$PC_WT"
assert_deny_env "timeout 5 env -C <primary> git commit from a worktree cwd is denied" "$AGENT" \
    "timeout 5 env -C $PC_REPO git commit -m x" "$PC_WT"
assert_deny_env "sudo -u root env -C <primary> git commit from a worktree cwd is denied" "$AGENT" \
    "sudo -u root env -C $PC_REPO git commit -m x" "$PC_WT"
assert_deny_env "nohup env --chdir <primary> git commit from a worktree cwd is denied" "$AGENT" \
    "nohup env --chdir $PC_REPO git commit -m x" "$PC_WT"
assert_deny_env "time env -C <primary> git commit from a worktree cwd is denied" "$AGENT" \
    "time env -C $PC_REPO git commit -m x" "$PC_WT"
assert_deny_env "> /dev/null env -C <primary> git commit from a worktree cwd is denied" "$AGENT" \
    "> /dev/null env -C $PC_REPO git commit -m x" "$PC_WT"
assert_deny_env "env -C <primary> gh pr checkout from a worktree cwd is denied" "$AGENT" \
    "env -C $PC_REPO gh pr checkout 7" "$PC_WT"
assert_deny_env "env -C <worktree> -C <primary> git commit from a worktree cwd is denied (the last one wins)" "$AGENT" \
    "env -C $PC_WT -C $PC_REPO git commit -m x" "$PC_WT"
# A relative operand joins the cwd the launcher is started in. The suite's
# worktree sits three directories below the primary (.loom/worktrees/issue-1).
assert_deny_env "env -C ../../.. (relative, up into the primary) git commit from a worktree cwd is denied" "$AGENT" \
    "env -C ../../.. git commit -m x" "$PC_WT"
assert_deny_env "cd <primary> && env -C . git commit from a worktree cwd is denied (a relative operand joins the cd)" "$AGENT" \
    "cd $PC_REPO && env -C . git commit -m x" "$PC_WT"
assert_allow_env "env -C \"\$PRIMARY\" -C <worktree> git commit from a worktree cwd is allowed (an absolute operand replaces the unknown cwd)" "$AGENT" \
    "env -C \"\$PRIMARY\" -C $PC_WT git commit -m x" "$PC_WT"
assert_deny_env "echo \"\$(env -C <primary> git commit -m z)\": the relocation inside a substitution" "$AGENT" \
    "echo \"\$(env -C $PC_REPO git commit -m z)\"" "$PC_WT"
assert_deny_env "(env -C <primary> git commit -m z): the relocation inside a group" "$AGENT" \
    "(env -C $PC_REPO git commit -m z)" "$PC_WT"
# C. Allowed: the relocation names a worktree, or nothing is relocated.
assert_allow_env "WT=<worktree>; env -C \"\$WT\" git commit inside a worktree is allowed" "$AGENT" \
    "WT=$PC_WT; env -C \"\$WT\" git commit -m x" "$PC_WT"
assert_allow_env "WT=<worktree>; env -C \"\$WT\" git commit from the primary cwd is allowed" "$AGENT" \
    "WT=$PC_WT; env -C \"\$WT\" git commit -m x" "$PC_REPO"
assert_allow_env "env -C <worktree> git commit from the primary cwd is allowed" "$AGENT" \
    "env -C $PC_WT git commit -m x" "$PC_REPO"
assert_allow_env "env --chdir=<worktree> git commit from the primary cwd is allowed" "$AGENT" \
    "env --chdir=$PC_WT git commit -m x" "$PC_REPO"
assert_allow_env "cd <worktree> && env -C . git commit from the primary cwd is allowed (a relative operand joins the cd)" "$AGENT" \
    "cd $PC_WT && env -C . git commit -m x" "$PC_REPO"
assert_allow_env "env FOO=bar git commit inside a worktree is allowed" "$AGENT" "env FOO=bar git commit -m x" "$PC_WT"
assert_allow_env "env -u K V=1 git commit inside a worktree is allowed" "$AGENT" "env -u K V=1 git commit -m x" "$PC_WT"
assert_allow_env "env -C \"\$PRIMARY\" git status is allowed (read-only)" "$AGENT" "env -C \"\$PRIMARY\" git status" "$PC_WT"
assert_allow_env "env -C <primary> git status from a worktree cwd is allowed (read-only)" "$AGENT" \
    "env -C $PC_REPO git status" "$PC_WT"
assert_allow_env "env -C \"\$PRIMARY\" git commit -h is allowed" "$AGENT" "env -C \"\$PRIMARY\" git commit -h" "$PC_WT"
assert_allow_env "env -C \"\$PRIMARY\" checkout main is allowed" "$AGENT" "env -C \"\$PRIMARY\" git checkout main" "$PC_WT"
assert_allow_env "env -C \"\$PRIMARY\" checkout -- <file> is allowed" "$AGENT" \
    "env -C \"\$PRIMARY\" git checkout -- somefile" "$PC_WT"
# The relocation is the shell's, not this one: a later command of the line
# still runs where the segment started.
assert_deny_env "env -C <worktree> git status && git commit in the primary is denied (the relocation is a child's)" "$AGENT" \
    "env -C $PC_WT git status && git commit -m x" "$PC_REPO"
assert_allow_env "env -C <primary> git status && git commit inside a worktree is allowed (the relocation is a child's)" "$AGENT" \
    "env -C $PC_REPO git status && git commit -m x" "$PC_WT"
# D. `-C` is a directory option of env only: for sudo it is --close-from, and
# for doas a config to check. Those operands relocate nothing.
assert_deny_env "sudo -C 4 git commit in the primary is denied (-C of sudo is --close-from)" "$AGENT" \
    "sudo -C 4 git commit -m x" "$PC_REPO"
assert_allow_env "sudo -C 4 git commit inside a worktree is allowed" "$AGENT" "sudo -C 4 git commit -m x" "$PC_WT"
assert_deny_env "sudo -u \"\$USER\" git commit in the primary is denied (the operand of -u relocates nothing)" "$AGENT" \
    "sudo -u \"\$USER\" git commit -m x" "$PC_REPO"
assert_deny_env "doas -C <worktree> git commit in the primary is denied (-C of doas is a config file)" "$AGENT" \
    "doas -C $PC_WT git commit -m x" "$PC_REPO"
assert_deny_env "env -uKC git commit in the primary is denied (KC is the operand of -u, not a flag before -C)" "$AGENT" \
    "env -uKC git commit -m x" "$PC_REPO"
assert_allow_env "timeout 5 git commit inside a worktree is allowed (no launcher option is read as a directory)" "$AGENT" \
    "timeout 5 git commit -m x" "$PC_WT"
assert_allow_env "echo env -C <primary> git commit is allowed (an argument is not the command word)" "$AGENT" \
    "echo env -C $PC_REPO git commit -m x" "$PC_WT"
# E. What stays out of scope (limitation 11 of the header), pinned so a change
# in either direction is deliberate.
assert_allow_env "env -S\"-C <primary> git commit -m z\" stays out of scope (the string operand of -S, limitation 6)" "$AGENT" \
    "env -S\"-C $PC_REPO git commit -m z\"" "$PC_WT"
assert_allow_env "env -\"\$F\" \"\$PRIMARY\" git commit stays out of scope (a flag through a variable the command does not bind)" "$AGENT" \
    "env -\"\$F\" \"\$PRIMARY\" git commit -m z" "$PC_WT"
assert_deny_env "F=C; env -\"\$F\" \"\$PRIMARY\" git commit from a worktree cwd is denied (the flag is bound in the same command)" "$AGENT" \
    "F=C; env -\"\$F\" \"\$PRIMARY\" git commit -m z" "$PC_WT"
# The deny for an unknown cwd cannot name a checkout; it names env -C among its causes.
TOTAL=$((TOTAL + 1))
PC_OUT=$(run_guard_env "$AGENT" "env -C \"\$PRIMARY\" git commit -m x" "$PC_WT") || true
if echo "$PC_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason' | grep -q 'cannot resolve' \
   && echo "$PC_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason' | grep -q -- 'env -C /abs/path'; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: the unknown-directory deny names env -C /abs/path as the remedy"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: the unknown-directory deny names env -C /abs/path as the remedy: $PC_OUT"
fi

# --- #16138: the cwd tracker blanks a substitution body exactly, and stays
# linear on single-line bodies. Pinned through the guard's VERDICT rather than
# by extracting the awk helper by name (#16469), so the suite also runs against
# a guard that implements the behaviour differently. Two failure modes are
# observable: OVER-blanking eats the text AFTER the body (the commit vanishes
# -> allowed in the primary); UNDER-blanking leaves a `cd` inside the body
# visible (the tracker follows it -> allowed in the primary). Both deny; the
# same command in a worktree allows. Body lengths are deliberately not powers
# of two -- the blanker grows its pad by doubling, so an off-by-one in that
# loop shows on these lengths first.
_pc_40k=$(printf '%*s' 40960 '' | tr ' ' a)
_pc_7=$(printf '%*s' 7 '' | tr ' ' a)
for _pcm_pad in 'aaa' "$_pc_7" "$_pc_40k"; do
    assert_deny_env "#16138: ${#_pcm_pad}-byte substitution body ending in cd <worktree>; primary commit after it is denied" "$AGENT" \
        "echo \"\$(echo ${_pcm_pad}; cd $PC_WT && echo hi)\"; git commit -m z" "$PC_REPO"
    assert_allow_env "#16138: ${#_pcm_pad}-byte substitution body ending in cd <worktree>; worktree commit after it is allowed" "$AGENT" \
        "echo \"\$(echo ${_pcm_pad}; cd $PC_WT && echo hi)\"; git commit -m z" "$PC_WT"
done

assert_deny_env "empty substitution body before primary commit is denied (#16138)" "$AGENT" \
    'echo "$()"; git commit -m z' "$PC_REPO"
assert_allow_env "empty substitution body before worktree commit is allowed (#16138)" "$AGENT" \
    'echo "$()"; git commit -m z' "$PC_WT"
assert_deny_env "1-byte substitution body before primary commit is denied (#16138)" "$AGENT" \
    'echo "$(:)"; git commit -m z' "$PC_REPO"
assert_deny_env "blank-padded and empty segments around substitution still deny primary commit (#16138)" "$AGENT" \
    "  ${PC_TAB}echo \"\$(echo hi)\" ${PC_TAB} ;   ${PC_TAB}  ;  git commit -m z  ${PC_TAB}" "$PC_REPO"
assert_allow_env "blank-padded and empty segments around substitution still allow worktree commit (#16138)" "$AGENT" \
    "  ${PC_TAB}echo \"\$(echo hi)\" ${PC_TAB} ;   ${PC_TAB}  ;  git commit -m z  ${PC_TAB}" "$PC_WT"
assert_deny_env "40 KB single-line substitution body before primary commit is denied (#16138)" "$AGENT" \
    "echo \"\$(${_pc_40k})\"; git commit -m z" "$PC_REPO"
assert_allow_env "40 KB single-line substitution body before worktree commit is allowed (#16138)" "$AGENT" \
    "echo \"\$(${_pc_40k})\"; git commit -m z" "$PC_WT"

# Quadratic-cost regression check: 100 KB single-line substitution body took ~26s
# pre-#16138 (O(n^2) in pcm_blank under mawk and in segment trailing-blank trim
# under both gawk and mawk) vs ~0.35s linear. A 10s cap catches a quadratic
# regression without flaking under CI load.
_pc_100k=$(printf '%*s' 102400 '' | tr ' ' a)
_pc_100k_out="$PC_REGISTRY_DIR/pcm-100k.out"
rm -f "$_pc_100k_out"
make_input "echo \"\$(${_pc_100k})\"; git commit -m z" "$PC_REPO" > "$PC_REGISTRY_DIR/pcm-100k.in"
env LOOM_SWEEP_ID=step-builder-1-1 "$GUARD" < "$PC_REGISTRY_DIR/pcm-100k.in" > "$_pc_100k_out" 2>&1 &
_pc_100k_pid=$!
_pc_100k_timed_out=1
for ((_pc_i = 0; _pc_i < 100; _pc_i++)); do
    if ! kill -0 "$_pc_100k_pid" 2>/dev/null; then
        _pc_100k_timed_out=0
        break
    fi
    sleep 0.1
done
TOTAL=$((TOTAL + 1))
if [[ "$_pc_100k_timed_out" -eq 0 ]] && jq -e '.hookSpecificOutput.permissionDecision == "deny"' < "$_pc_100k_out" >/dev/null 2>&1; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: 100 KB single-line substitution body denies within 10s (#16138)"
else
    pkill -P "$_pc_100k_pid" 2>/dev/null || true
    kill "$_pc_100k_pid" 2>/dev/null || true
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: 100 KB single-line substitution body denies within 10s (#16138)"
fi
wait "$_pc_100k_pid" 2>/dev/null || true
rm -f "$PC_REGISTRY_DIR/pcm-100k.in" "$_pc_100k_out"
unset _pc_40k _pc_7 _pcm_pad _pc_100k _pc_100k_out _pc_100k_pid _pc_100k_timed_out _pc_i

# Behavioural pin for the one-true-awk quadratic behind that row (#16267,
# rewritten to drive the guard's verdict without extracting internal function
# names per #16469). One-true-awk >= 20220531 makes every substr(s, ...) walk
# length(s) bytes, turning a per-character substr(s, i, 1) loop into O(n^2) even
# when gawk's O(1) substr finishes fast by wall clock. A BASH_ENV awk shim
# meters simulated one-true-awk substr byte-walks across 2 KB vs 8 KB inputs
# (4x size): subtracting the non-PCM control (`true`) isolates the primary-
# checkout scanner's own substr work, which must scale linearly (<= 6.5x, not
# ~16x quadratic) while still denying the primary-checkout commit.
PC_OTAWK_ENV="$PC_REGISTRY_DIR/otawk-meter.bash"
cat >"$PC_OTAWK_ENV" <<'EOF'
awk() {
    local _ot_args=() _ot_done=0 _ot_skip=0 _ot_arg _ot_rw
    for _ot_arg in "$@"; do
        if [[ $_ot_skip -eq 1 ]]; then
            _ot_args+=("$_ot_arg"); _ot_skip=0; continue
        fi
        if [[ $_ot_done -eq 0 ]]; then
            case "$_ot_arg" in
                -F|-v) _ot_args+=("$_ot_arg"); _ot_skip=1; continue ;;
                -f) command awk "$@"; return $? ;;
                -F*|-v*|--*) _ot_args+=("$_ot_arg"); continue ;;
                *)
                    _ot_rw=$(printf '%s' "$_ot_arg" | command awk '
                    function rw(src,   out, n, i, c, q, dep, a1, a2, c1, c2, j, ch, C, DQ, BS) {
                        DQ = sprintf("%c", 34); BS = sprintf("%c", 92)
                        n = split(src, C, ""); out = ""; i = 1; q = ""
                        while (i <= n) {
                            c = C[i]
                            if (q == DQ) {
                                out = out c
                                if (c == BS && i < n) { i++; out = out C[i] }
                                else if (c == DQ) q = ""
                                i++; continue
                            }
                            if (c == "#") {
                                while (i <= n && C[i] != "\n") { out = out C[i]; i++ }
                                continue
                            }
                            if (c == DQ) { q = DQ; out = out c; i++; continue }
                            if (c == "s" && substr(src, i, 7) == "substr(" && (i == 1 || C[i - 1] !~ /[A-Za-z0-9_]/)) {
                                j = i + 7; dep = 1; c1 = 0; c2 = 0; q = ""
                                while (j <= n && dep > 0) {
                                    ch = C[j]
                                    if (q == DQ) {
                                        if (ch == BS && j < n) j++
                                        else if (ch == DQ) q = ""
                                    } else {
                                        if (ch == DQ) q = DQ
                                        else if (ch == "(") dep++
                                        else if (ch == ")") { dep--; if (dep == 0) break }
                                        else if (ch == "," && dep == 1) {
                                            if (c1 == 0) c1 = j; else if (c2 == 0) c2 = j
                                        }
                                    }
                                    j++
                                }
                                if (dep == 0 && c1 > 0) {
                                    a1 = rw(substr(src, i + 7, c1 - (i + 7)))
                                    if (c2 == 0) {
                                        a2 = rw(substr(src, c1 + 1, j - c1 - 1))
                                        out = out "_otawk2(" a1 "," a2 ")"
                                    } else {
                                        a2 = rw(substr(src, c1 + 1, c2 - c1 - 1))
                                        out = out "_otawk3(" a1 "," a2 "," rw(substr(src, c2 + 1, j - c2 - 1)) ")"
                                    }
                                    i = j + 1; q = ""; continue
                                }
                            }
                            out = out c; i++
                        }
                        return out
                    }
                    BEGIN { src = "" }
                    { src = src (NR > 1 ? "\n" : "") $0 }
                    END {
                        hdr = "function _otawk2(s,p){_OTAWK_W+=length(s);return substr(s,p)}\n"
                        hdr = hdr "function _otawk3(s,p,l){_OTAWK_W+=length(s);return substr(s,p,l)}\n"
                        trl = "\nEND{if(ENVIRON[\"OTAWK_LOG\"]!=\"\")printf \"%d\\n\",_OTAWK_W+0 >> ENVIRON[\"OTAWK_LOG\"]}\n"
                        printf "%s", hdr rw(src) trl
                    }')
                    _ot_args+=("$_ot_rw"); _ot_done=1; continue ;;
            esac
        fi
        _ot_args+=("$_ot_arg")
    done
    command awk ${_ot_args[@]+"${_ot_args[@]}"}
}
EOF
_pc_otawk_work() {
    local cmd="$1" log="$PC_REGISTRY_DIR/otawk.log" out_f="$PC_REGISTRY_DIR/otawk.out"
    rm -f "$log" "$out_f"
    make_input "$cmd" "$PC_REPO" \
        | env "$AGENT" "BASH_ENV=$PC_OTAWK_ENV" "OTAWK_LOG=$log" "$GUARD" >"$out_f" 2>&1 || true
    awk '{s+=$1} END{print s+0}' "$log" 2>/dev/null || echo 0
}
_pc_p2=$(printf '%*s' 2000 '' | tr ' ' a)
_pc_p8=$(printf '%*s' 8000 '' | tr ' ' a)
_pc_d2=$(( -$(_pc_otawk_work "echo \"\$(${_pc_p2})\"; true '${_pc_p2}'") + $(_pc_otawk_work "echo \"\$(${_pc_p2})\"; git commit -m '${_pc_p2}'") ))
_pc_d8=$(( -$(_pc_otawk_work "echo \"\$(${_pc_p8})\"; true '${_pc_p8}'") + $(_pc_otawk_work "echo \"\$(${_pc_p8})\"; git commit -m '${_pc_p8}'") ))
TOTAL=$((TOTAL + 1))
if jq -e '.hookSpecificOutput.permissionDecision == "deny"' < "$PC_REGISTRY_DIR/otawk.out" >/dev/null 2>&1 \
   && [[ "$_pc_d2" -gt 0 && "$_pc_d8" -gt 0 ]] \
   && (( _pc_d8 * 10 <= _pc_d2 * 65 )); then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: primary-checkout substr byte-walk scales linearly (2KB=${_pc_d2}, 8KB=${_pc_d8}; #16267)"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: primary-checkout substr byte-walk must scale linearly (2KB=${_pc_d2}, 8KB=${_pc_d8}; #16267)"
fi
rm -f "$PC_OTAWK_ENV" "$PC_REGISTRY_DIR/otawk.log" "$PC_REGISTRY_DIR/otawk.out"
unset PC_OTAWK_ENV _pc_p2 _pc_p8 _pc_d2 _pc_d8
unset -f _pc_otawk_work

# --- #15003 gap 1: a quoted positional is unquoted before classification ---
assert_allow_env "git checkout '<quoted pathspec>' is allowed" "$AGENT" "git checkout '*.md'" "$PC_REPO"
assert_allow_env "git checkout \"<quoted pathspec>\" is allowed" "$AGENT" 'git checkout "*.md"' "$PC_REPO"
assert_allow_env "git checkout \"<path with spaces>\" (present) is allowed" "$AGENT" 'git checkout "space file"' "$PC_REPO"
assert_allow_env "git checkout '<deleted tracked path with spaces>' is allowed" "$AGENT" "git checkout 'space gone'" "$PC_REPO"
assert_allow_env "git checkout 'main' (quoted default branch) is allowed" "$AGENT" "git checkout 'main'" "$PC_REPO"
assert_allow_env "git checkout \"main\" (quoted default branch) is allowed" "$AGENT" 'git checkout "main"' "$PC_REPO"
assert_allow_env "git switch 'main' (quoted default branch) is allowed" "$AGENT" "git switch 'main'" "$PC_REPO"
assert_deny_env "git checkout 'other' (quoted non-default branch) is denied" "$AGENT" "git checkout 'other'" "$PC_REPO"
assert_deny_env "git checkout \"nosuchref\" (quoted unknown target) is denied" "$AGENT" 'git checkout "nosuchref"' "$PC_REPO"

assert_allow_env "double quotes preserve apostrophes in a tracked path" "$AGENT" \
    "git checkout \"$PC_NOTES\"" "$PC_REPO"
assert_allow_env "a bound path keeps apostrophes after expansion" "$AGENT" \
    "FILE=\"$PC_NOTES\"; git checkout \"\$FILE\"" "$PC_REPO"
assert_allow_env "single quotes preserve a literal dollar in a tracked path" "$AGENT" \
    "git checkout '\$UNBOUND'" "$PC_REPO"
assert_deny_env "unknown expansion cannot match a literal dollar filename" "$AGENT" \
    'git checkout "$UNBOUND"' "$PC_REPO"
assert_allow_env "a dollar before a period is literal in an unquoted path" "$AGENT" \
    'git checkout prices$.md' "$PC_REPO"
assert_allow_env "a dollar before a period is literal in a double-quoted path" "$AGENT" \
    'git checkout "prices$.md"' "$PC_REPO"
assert_allow_env "a literal dollar is preserved in an assigned path" "$AGENT" \
    'FILE=prices$.md; git checkout "$FILE"' "$PC_REPO"
assert_deny_env "a positional parameter cannot establish a literal dollar path" "$AGENT" \
    'git checkout "prices$1.md"' "$PC_REPO"

# --- #15003 gap 2: gh global flags before `pr checkout` ---
assert_deny_env "gh --repo owner/repo pr checkout in primary is denied" "$AGENT" \
    "gh --repo 2AMLogic/loom pr checkout 7" "$PC_REPO"
assert_deny_env "gh -R owner/repo pr checkout in primary is denied" "$AGENT" \
    "gh -R 2AMLogic/loom pr checkout 7" "$PC_REPO"
assert_deny_env "gh --repo=owner/repo pr checkout in primary is denied" "$AGENT" \
    "gh --repo=2AMLogic/loom pr checkout 7" "$PC_REPO"
assert_deny_env "gh -Rowner/repo (attached) pr checkout in primary is denied" "$AGENT" \
    "gh -R2AMLogic/loom pr checkout 7" "$PC_REPO"
assert_deny_env "cd <primary> && gh --repo owner/repo pr checkout from a worktree cwd is denied" "$AGENT" \
    "cd $PC_REPO && gh --repo 2AMLogic/loom pr checkout 7" "$PC_WT"
assert_allow_env "gh -h before pr checkout is help, allowed" "$AGENT" "gh -h pr checkout 7" "$PC_REPO"
assert_allow_env "gh ... pr checkout --help is allowed" "$AGENT" \
    "gh -R 2AMLogic/loom pr checkout 7 --help" "$PC_REPO"
assert_allow_env "gh --repo owner/repo pr checkout inside a worktree is allowed" "$AGENT" \
    "gh --repo 2AMLogic/loom pr checkout 7" "$PC_WT"
assert_allow_env "operator session gh --repo ... pr checkout (no agent env) is untouched" "" \
    "gh --repo 2AMLogic/loom pr checkout 7" "$PC_REPO"

# The harness feeds these strings to the hook as JSON. It never executes them.
assert_deny_env "flag-shaped commit message is an operand" "$AGENT" \
    'git commit --dry-run -m "--help"' "$PC_REPO"
assert_allow_env "a separate commit help flag after a message is recognized" "$AGENT" \
    'git commit -m "message" -h' "$PC_REPO"
assert_deny_env "bundled message option still takes an operand" "$AGENT" \
    'git commit --dry-run -qm "-h"' "$PC_REPO"
assert_allow_env "help after an attached message is recognized" "$AGENT" \
    'git commit -mtext -h' "$PC_REPO"
assert_allow_env "help after a flag without an operand is recognized" "$AGENT" \
    'git commit --dry-run -h' "$PC_REPO"
assert_deny_env "global repository operand is distinct from gh help" "$AGENT" \
    'gh --repo "--help" pr checkout 7' "$PC_REPO"
assert_deny_env "checkout branch operand is distinct from gh help" "$AGENT" \
    'gh pr checkout 7 --branch "-h"' "$PC_REPO"
assert_allow_env "gh help remains available after a branch operand" "$AGENT" \
    'gh pr checkout 7 --branch topic --help' "$PC_REPO"

# Known option position with an unknown ($VAR) attached value keeps the option
# name, so help is still recognized and an operand is not mistaken for one.
assert_allow_env "gh --repo=\$VAR with trailing --help is help" "$AGENT" \
    'gh pr checkout --repo="$REVIEW_REPO" --help' "$PC_REPO"
assert_allow_env "gh --branch=\$VAR with trailing --help is help" "$AGENT" \
    'gh pr checkout --branch="$REVIEW_BRANCH" --help' "$PC_REPO"
assert_allow_env "git commit --message=\$VAR -h is help" "$AGENT" \
    'git commit --message="$MSG" -h' "$PC_REPO"
assert_allow_env "git checkout --conflict=\$VAR -h is help" "$AGENT" \
    'git checkout --conflict="$STYLE" -h' "$PC_REPO"
assert_allow_env "git switch --conflict=\$VAR -h is help" "$AGENT" \
    'git switch --conflict="$STYLE" -h' "$PC_REPO"
assert_deny_env "gh --repo=\$VAR pr checkout without help is still denied" "$AGENT" \
    'gh --repo="$REVIEW_REPO" pr checkout 7' "$PC_REPO"
assert_deny_env "git checkout --conflict=\$VAR <unknown target> stays denied" "$AGENT" \
    'git checkout --conflict="$STYLE" "$TARGET"' "$PC_REPO"
# Explicit gh help spellings: affirmative values and short-flag bundles.
assert_allow_env "gh --help=true before pr checkout is help" "$AGENT" \
    'gh --help=true pr checkout 7' "$PC_REPO"
assert_allow_env "gh pr checkout --help=true is help" "$AGENT" \
    'gh pr checkout --help=true' "$PC_REPO"
assert_allow_env "gh pr checkout -fh bundle is help" "$AGENT" \
    'gh pr checkout -fh' "$PC_REPO"
assert_deny_env "gh pr checkout --help=false is not help" "$AGENT" \
    'gh pr checkout 7 --help=false' "$PC_REPO"
assert_deny_env "gh pr checkout -bh (h is the branch value) is not help" "$AGENT" \
    'gh pr checkout 7 -bh' "$PC_REPO"
# Last explicit boolean wins on gh's help flag (both orderings, leading and
# trailing positions).
assert_deny_env "gh --help --help=false pr checkout: last value wins (not help)" "$AGENT" \
    'gh --help --help=false pr checkout 7' "$PC_REPO"
assert_allow_env "gh --help=false --help pr checkout: last value wins (help)" "$AGENT" \
    'gh --help=false --help pr checkout 7' "$PC_REPO"
assert_deny_env "gh --help pr checkout --help=false: trailing false overrides leading" "$AGENT" \
    'gh --help pr checkout 7 --help=false' "$PC_REPO"
assert_allow_env "gh --help=false pr checkout --help: trailing true overrides leading" "$AGENT" \
    'gh --help=false pr checkout 7 --help' "$PC_REPO"
assert_deny_env "gh pr checkout --help --help=false is not help" "$AGENT" \
    'gh pr checkout 7 --help --help=false' "$PC_REPO"
assert_allow_env "gh pr checkout --help=false --help is help" "$AGENT" \
    'gh pr checkout 7 --help=false --help' "$PC_REPO"

# A nonempty short operand and an equals-delimited long operand both leave
# the following word in option position.
assert_allow_env "gh -R\"\$VAR\" --help is help" "$AGENT" \
    'REVIEW_REPO=owner/repo; gh pr checkout -R"$REVIEW_REPO" --help' "$PC_REPO"
assert_allow_env "gh -b\"\$VAR\" --help is help" "$AGENT" \
    'TOPIC=topic; gh pr checkout -b"$TOPIC" --help' "$PC_REPO"
assert_allow_env "gh quoted \"--repo=\$VAR\" --help is help" "$AGENT" \
    'gh pr checkout "--repo=$REVIEW_REPO" --help' "$PC_REPO"
assert_allow_env "git commit -m\"\$VAR\" -h is help" "$AGENT" \
    'MSG=sample; git commit -m"$MSG" -h' "$PC_REPO"
assert_allow_env "git commit quoted \"--message=\$VAR\" -h is help" "$AGENT" \
    'git commit "--message=$MSG" -h' "$PC_REPO"
assert_allow_env "git checkout -b\"\$VAR\" -h is help" "$AGENT" \
    'TOPIC=topic; git checkout -b"$TOPIC" -h' "$PC_REPO"
assert_allow_env "git switch -c\"\$VAR\" -h is help" "$AGENT" \
    'TOPIC=topic; git switch -c"$TOPIC" -h' "$PC_REPO"
assert_deny_env "gh -R\"\$VAR\" without help stays denied" "$AGENT" \
    'gh pr checkout -R"$REVIEW_REPO" 7' "$PC_REPO"
assert_deny_env "git commit -m\"\$VAR\" without help stays denied" "$AGENT" \
    'git commit -m"$MSG"' "$PC_REPO"

# Exercise raw argument words directly. Both operand boundaries must establish
# help, including when the same option is parsed before the gh subcommand.
# Driven through the guard's VERDICT (#16469) rather than by extracting the
# parser's awk functions by name: a command that reaches help is ALLOWED in the
# primary, one that stays ordinary is DENIED there. `$EMPTY`/`$SET` are bound
# by an assignment prefix in the same command (the shell shape of the parser
# table's bindings); `$UNKNOWN` is left unbound -- its unresolvable value.
assert_env_help() { # <help|ordinary> <subcommand> <shell words...>
    local expected="$1" subcmd="$2" cmd
    shift 2
    case "$subcmd" in
        commit) cmd="git commit" ;;
        switch) cmd="git switch" ;;
        checkout) cmd="git checkout" ;;
        gh-pr-checkout) cmd="gh pr checkout" ;;
        gh-global) cmd="gh" ;;
        *) FAIL=$((FAIL + 1)); printf 'FAIL: unknown parser subcommand %s\n' "$subcmd"; return ;;
    esac
    cmd="EMPTY= SET=sample; $cmd $*"
    if [[ "$expected" == "help" ]]; then
        assert_allow_env "parser: $subcmd $* reaches help" "$AGENT" "$cmd" "$PC_REPO"
    else
        assert_deny_env "parser: $subcmd $* stays ordinary" "$AGENT" "$cmd" "$PC_REPO"
    fi
}
for spec in 'commit:-m' 'commit:-qF' 'switch:-c' 'checkout:-b' 'gh-pr-checkout:-b' 'gh-pr-checkout:-R'; do
    subcmd="${spec%:*}"
    flag="${spec#*:}"
    assert_env_help ordinary "$subcmd" "${flag}"'$EMPTY' --help
    assert_env_help help    "$subcmd" "${flag}"'"$SET"' --help
    assert_env_help ordinary "$subcmd" "${flag}"'"$UNKNOWN"' --help
    assert_env_help help    "$subcmd" "${flag}"'"$UNKNOWN"' sample --help
done
assert_env_help ordinary gh-global '-R"$UNKNOWN"' sample pr checkout
assert_env_help ordinary gh-global '-R"$UNKNOWN"' --help pr checkout
assert_env_help help    gh-global '-R"$UNKNOWN"' --help pr checkout --help
assert_env_help ordinary gh-global '-R"$EMPTY"' --help pr checkout
assert_env_help help    gh-global '-R"$SET"' --help pr checkout
for flag in -h --help; do
    assert_env_help ordinary gh-global --help "${flag}=\"\$UNKNOWN\"" pr checkout
    assert_env_help ordinary gh-global --help pr checkout "${flag}=\"\$UNKNOWN\""
    assert_env_help help    gh-global "${flag}=\"\$UNKNOWN\"" --help pr checkout
    assert_env_help help    gh-global "${flag}=\"\$UNKNOWN\"" --help pr checkout --help
    assert_env_help help    gh-pr-checkout "${flag}=\"\$UNKNOWN\"" "${flag}=true"
done

# Optional attached operands (git commit -S[<key-id>] / -u[<mode>]): letters in
# the attached text are not short flags, and the next word is not consumed.
assert_deny_env "git commit -Sabch: h in the key id is not help" "$AGENT" \
    'git commit -Sabch -m x' "$PC_REPO"
assert_deny_env "git commit -uhello: h in the mode is not help" "$AGENT" \
    'git commit -uhello -m x' "$PC_REPO"
assert_deny_env "git commit -S\"\$KEY\" without help is denied" "$AGENT" \
    'git commit -S"$KEY" -m x' "$PC_REPO"
assert_allow_env "git commit -S -h (bare -S takes no next word) is help" "$AGENT" \
    'git commit -S -h' "$PC_REPO"
assert_allow_env "git commit -Sabc -h is help" "$AGENT" \
    'git commit -Sabc -h' "$PC_REPO"
assert_allow_env "git commit -vh bundle (booleans) is help" "$AGENT" \
    'git commit -vh' "$PC_REPO"

# --- #15003 gap 3: bare `git checkout -` is a branch switch, not a flag ---
assert_deny_env "git checkout - (previous-branch switch) is denied" "$AGENT" "git checkout -" "$PC_REPO"
assert_deny_env "git checkout - stays denied with a tracked file named -" "$AGENT" "git checkout -" "$PC_REPO"
assert_allow_env "checkout reads pathspecs from stdin (separate operand)" "$AGENT" \
    'git checkout --pathspec-from-file -' "$PC_REPO"
assert_allow_env "checkout reads pathspecs from stdin (attached operand)" "$AGENT" \
    'git checkout --pathspec-from-file=-' "$PC_REPO"
assert_allow_env "git checkout -- - (path restore) is allowed" "$AGENT" "git checkout -- -" "$PC_REPO"
assert_allow_env "git checkout - inside a worktree is allowed" "$AGENT" "git checkout -" "$PC_WT"

# --- #15003: the new deny shapes log their documented decision-log tags ---
# (the tag is the JSONL record's pattern field, #3772 — same seam the
# decision-log suite asserts on, see test-guard-destructive-decision-log.sh)
for _pcm_probe in "gh --repo 2AMLogic/loom pr checkout 7:primary-checkout-mutation:gh-pr-checkout" \
                  "git checkout -:primary-checkout-mutation:checkout" \
                  "cd \"\$PRIMARY\" && git commit -m x:primary-checkout-mutation:commit"; do
    _pcm_cmd="${_pcm_probe%%:*}"
    _pcm_want="${_pcm_probe#*:}"
    _pcm_dl="$(mktemp)"
    make_input "$_pcm_cmd" "$PC_REPO" | \
        env LOOM_SWEEP_ID=step-builder-1-1 LOOM_GUARD_DECISION_LOG=1 \
            LOOM_GUARD_DECISION_LOG_FILE="$_pcm_dl" "$GUARD" >/dev/null 2>&1 || true
    TOTAL=$((TOTAL + 1))
    if [[ "$(tail -1 "$_pcm_dl" 2>/dev/null | jq -r '.pattern' 2>/dev/null)" == "$_pcm_want" ]]; then
        PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: $_pcm_cmd denies with tag $_pcm_want"
    else
        FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: $_pcm_cmd denies with tag $_pcm_want"
        echo "       Record: $(cat "$_pcm_dl" 2>/dev/null)"
    fi
    rm -f "$_pcm_dl"
done
unset _pcm_probe _pcm_cmd _pcm_want _pcm_dl


# --- #15003: same-command literal assignment resolves a "$VAR" checkout target ---
assert_allow_env "BR=main; git checkout \"\$BR\" matches the literal branch" "$AGENT" \
    'BR=main; git checkout "$BR"' "$PC_REPO"
assert_allow_env "a literal default branch after pwd is allowed" "$AGENT" \
    'pwd; BR=main; git checkout main' "$PC_REPO"
assert_allow_env "a fresh assignment after pwd matches the literal checkout" "$AGENT" \
    'pwd; BR=main; git checkout "$BR"' "$PC_REPO"
assert_allow_env "a fresh export after pwd matches the literal checkout" "$AGENT" \
    'pwd; export BR=main; git checkout "$BR"' "$PC_REPO"
assert_allow_env "a fresh assignment after pwd establishes the switch target" "$AGENT" \
    'pwd; BR=main; git switch "$BR"' "$PC_REPO"
assert_allow_env "a new assignment on its own line supersedes a skipped assignment" "$AGENT" \
    $'false && BR=other\nBR=main\ngit checkout "$BR"' "$PC_REPO"
assert_allow_env "an ordinary command with a variable argument permits a fresh assignment" "$AGENT" \
    'git status --short -- "$FILE"; BR=main; git switch "$BR"' "$PC_REPO"
assert_allow_env "a fresh literal assignment supersedes an unknown value" "$AGENT" \
    'BR="$UNBOUND"; BR=main; git checkout "$BR"' "$PC_REPO"
assert_deny_env "an unknown value supersedes an earlier literal assignment" "$AGENT" \
    'pwd; BR=main; BR="$UNBOUND"; git checkout "$BR"' "$PC_REPO"
assert_deny_env "a new assignment does not revive a stale binding of another name" "$AGENT" \
    'BR=main; unset BR; FILE=somefile; git checkout "$BR"' "$PC_REPO"
assert_deny_env "a conditional assignment after a continued operator stays unknown" "$AGENT" \
    $'false &&\n\nBR=main; git checkout "$BR"' "$PC_REPO"
assert_deny_env "assignments in a skipped compound command stay unknown" "$AGENT" \
    'if false; then pwd; BR=main; fi; git checkout "$BR"' "$PC_REPO"
assert_deny_env "a later assignment to a readonly variable stays unknown" "$AGENT" \
    'readonly BR=other; BR=main; git checkout "$BR"' "$PC_REPO"
assert_allow_env "a literal assignment on the preceding line establishes the branch" "$AGENT" \
    $'BR=main\ngit checkout "$BR"' "$PC_REPO"
assert_allow_env "a later literal export on its own line updates the binding" "$AGENT" \
    $'BR=other\nexport BR=main;\n\ngit checkout "$BR"' "$PC_REPO"
assert_deny_env "a skipped assignment on the preceding line stays unknown" "$AGENT" \
    $'false && BR=main\ngit checkout "$BR"' "$PC_REPO"
assert_deny_env "a background assignment on the preceding line stays unknown" "$AGENT" \
    $'BR=main &\ngit checkout "$BR"' "$PC_REPO"
assert_allow_env "BR=main && git switch \"\$BR\" matches the literal branch" "$AGENT" \
    'BR=main && git switch "$BR"' "$PC_REPO"
assert_allow_env "BR=main; git checkout \$BR (unquoted) matches the literal branch" "$AGENT" \
    'BR=main; git checkout $BR' "$PC_REPO"
assert_deny_env "BR=other; git checkout \"\$BR\" (non-default) is denied" "$AGENT" \
    'BR=other; git checkout "$BR"' "$PC_REPO"
assert_deny_env "BR=nosuchref; git checkout \"\$BR\" (unknown value) stays denied" "$AGENT" \
    'BR=nosuchref; git checkout "$BR"' "$PC_REPO"
assert_deny_env "single-quoted '\$BR' stays a literal, unresolved target" "$AGENT" \
    'BR=main; git checkout '"'"'$BR'"'"'' "$PC_REPO"
assert_deny_env "env-prefix BR=main git checkout \"\$BR\" stays unresolved" "$AGENT" \
    'BR=main git checkout "$BR"' "$PC_REPO"

assert_deny_env "a skipped assignment cannot establish the target" "$AGENT" \
    'false && BR=main; git checkout "$BR"' "$PC_REPO"
assert_deny_env "a background assignment cannot establish the target" "$AGENT" \
    'BR=main & git checkout "$BR"' "$PC_REPO"
assert_deny_env "a later export supersedes the initial assignment" "$AGENT" \
    'BR=main; export BR=other; git checkout "$BR"' "$PC_REPO"
assert_allow_env "a later literal export can establish the default target" "$AGENT" \
    'BR=other; export BR=main; git checkout "$BR"' "$PC_REPO"
assert_deny_env "unset invalidates a previous assignment" "$AGENT" \
    'BR=main; unset BR; git checkout "$BR"' "$PC_REPO"

# --- ALLOW: worktrees unaffected ---
assert_allow_env "git commit inside a worktree is allowed" "$AGENT" "git commit -m x" "$PC_WT"
assert_allow_env "git checkout -b inside a worktree is allowed" "$AGENT" "git checkout -b y" "$PC_WT"
assert_allow_env "git switch inside a worktree is allowed" "$AGENT" "git switch other" "$PC_WT"
assert_allow_env "cd <worktree> && git commit from primary cwd is allowed" "$AGENT" \
    "cd $PC_WT && git commit -m x" "$PC_REPO"

# --- ALLOW: legitimate primary-clone shapes ---
assert_allow_env "git checkout main (Auditor) in primary is allowed" "$AGENT" "git checkout main" "$PC_REPO"
assert_allow_env "git checkout -B main origin/main (Auditor) is allowed" "$AGENT" "git checkout -B main origin/main" "$PC_REPO"
assert_allow_env "git switch main in primary is allowed" "$AGENT" "git switch main" "$PC_REPO"
assert_allow_env "git checkout -- <file> restore is allowed" "$AGENT" "git checkout -- somefile" "$PC_REPO"
assert_allow_env "git checkout <path> (not a ref) is allowed" "$AGENT" "git checkout somefile" "$PC_REPO"
assert_allow_env "git checkout of a tracked file deleted from the worktree is allowed" "$AGENT" \
    "git checkout gonefile" "$PC_REPO"
assert_allow_env "git switch --help is allowed" "$AGENT" "git switch --help" "$PC_REPO"
assert_allow_env "read-only git status is allowed" "$AGENT" "git status" "$PC_REPO"
assert_allow_env "read-only git log is allowed" "$AGENT" "git log --oneline" "$PC_REPO"
assert_allow_env "git commit-tree is not git commit" "$AGENT" "git commit-tree HEAD^{tree} -m x" "$PC_REPO"
assert_allow_env "quoted text mentioning git commit is inert" "$AGENT" "echo 'git commit -m x'" "$PC_REPO"

# Documentation passed to the hook as command text, never executed (#15487).
cat_doc="cat > $PC_WT/examples.md <<'EOF'
git checkout nosuchref
| gh pr checkout 7 |
EOF"
verdict_doc="./.loom/scripts/post-verdict.sh 1 approved abc --body-file - <<'EOF'
| git commit -m x |
EOF"
issue_doc="gh issue create --title t --body 'line one
git checkout nosuchref
'"
assert_allow_env "quoted cat heredoc contains checkout examples" "$AGENT" "$cat_doc" "$PC_REPO"
assert_allow_env "quoted verdict stdin contains a commit table row" "$AGENT" "$verdict_doc" "$PC_REPO"
assert_allow_env "single-quoted multiline gh issue body contains a checkout example" "$AGENT" "$issue_doc" "$PC_REPO"

assert_deny_env "checkout after the heredoc terminator" "$AGENT" \
    "cat > $PC_WT/examples.md <<'EOF'
literal
EOF
git checkout nosuchref" "$PC_REPO"
assert_deny_env "commit chained after the closing body quote" "$AGENT" \
    "gh issue create --body 'line one
line two' && git commit -m x" "$PC_REPO"
assert_deny_env "PR checkout after a semicolon" "$AGENT" \
    "gh issue create --body 'line one
line two'; gh pr checkout 7" "$PC_REPO"
assert_deny_env "quoted heredoc fed to bash executes" "$AGENT" \
    "bash <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "multiline bash -c argument executes" "$AGENT" \
    "bash -c '
git checkout nosuchref
'" "$PC_REPO"
assert_deny_env "unquoted cat heredoc keeps its existing decision" "$AGENT" \
    "cat > $PC_WT/examples.md <<EOF
git checkout nosuchref
EOF" "$PC_REPO"

# --- #15504: the sanctioned issue-filing and verdict-posting forms -------------
# Same state as the #15487 block above. Every approval carries --review-started
# and one --issue-body-sha per linked issue (judge.md, #12614), and
# create-issue.sh is the mandated way to file (CLAUDE.md, #5047). Each new
# allowance below is pinned by its own executable controls.
verdict_ts=2026-01-01T00:00:00Z
verdict_flag_doc="./.loom/scripts/post-verdict.sh 1 approved abc --review-started $verdict_ts --body-file - <<'EOF'
| git commit -m x |
EOF"
assert_allow_env "verdict stdin with --review-started contains a commit table row" "$AGENT" "$verdict_flag_doc" "$PC_REPO"
verdict_set_doc="./.loom/scripts/post-verdict.sh 1 approved abc --issue-body-sha 7=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef --review-started 2026-11-30T07:03:23.880119535+00:00 --issue-body-sha 8=ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789 --body-file - <<'EOF'
| git commit -m x |
EOF"
assert_allow_env "verdict flags are a set in any order and --issue-body-sha repeats" "$AGENT" "$verdict_set_doc" "$PC_REPO"
assert_allow_env "verdict stdin without the leading ./ is the same script" "$AGENT" \
    ".loom/scripts/post-verdict.sh 1 approved abc --body-file - <<'EOF'
| git commit -m x |
EOF" "$PC_REPO"
assert_allow_env "verdict stdin without the leading ./ accepts the flag set too" "$AGENT" \
    ".loom/scripts/post-verdict.sh 1 changes-requested abc --review-started $verdict_ts --body-file - <<'EOF'
| git commit -m x |
EOF" "$PC_REPO"
assert_deny_env "verdict: unknown flag" "$AGENT" \
    "./.loom/scripts/post-verdict.sh 1 approved abc --bogus x --body-file - <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "verdict: --acknowledged-comment is outside the admitted flag set" "$AGENT" \
    "./.loom/scripts/post-verdict.sh 1 approved abc --acknowledged-comment 123 --body-file - <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "verdict: --reviews-reconciled is outside the admitted flag set" "$AGENT" \
    "./.loom/scripts/post-verdict.sh 1 approved abc --reviews-reconciled 'x' --body-file - <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "verdict: --body-file names a path, not stdin" "$AGENT" \
    "./.loom/scripts/post-verdict.sh 1 approved abc --review-started $verdict_ts --body-file notes.md <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "verdict: no --body-file at all" "$AGENT" \
    "./.loom/scripts/post-verdict.sh 1 approved abc --review-started $verdict_ts <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "verdict: non-hex sha" "$AGENT" \
    "./.loom/scripts/post-verdict.sh 1 approved zzzz --review-started $verdict_ts --body-file - <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "verdict: non-hex --issue-body-sha" "$AGENT" \
    "./.loom/scripts/post-verdict.sh 1 approved abc --issue-body-sha 7=zzzz --body-file - <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "verdict: --issue-body-sha without N=HASH" "$AGENT" \
    "./.loom/scripts/post-verdict.sh 1 approved abc --issue-body-sha 0123456789abcdef --body-file - <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "verdict: --review-started value is not RFC 3339" "$AGENT" \
    "./.loom/scripts/post-verdict.sh 1 approved abc --review-started 2026-01-01 --body-file - <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "verdict: a flag before the positional arguments" "$AGENT" \
    "./.loom/scripts/post-verdict.sh --review-started $verdict_ts 1 approved abc --body-file - <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "verdict: commit chained on the opener line" "$AGENT" \
    "./.loom/scripts/post-verdict.sh 1 approved abc --review-started $verdict_ts --body-file - <<'EOF' && git commit -m x
y
EOF" "$PC_REPO"
assert_deny_env "verdict: checkout after the heredoc terminator" "$AGENT" \
    "./.loom/scripts/post-verdict.sh 1 approved abc --review-started $verdict_ts --body-file - <<'EOF'
y
EOF
git checkout nosuchref" "$PC_REPO"
assert_deny_env "verdict: unquoted heredoc delimiter" "$AGENT" \
    "./.loom/scripts/post-verdict.sh 1 approved abc --review-started $verdict_ts --body-file - <<EOF
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "verdict: heredoc fed to bash executes" "$AGENT" \
    "bash <<'EOF'
./.loom/scripts/post-verdict.sh 1 approved abc --review-started $verdict_ts --body-file -
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "verdict: heredoc fed to python3 executes" "$AGENT" \
    "python3 - <<'EOF'
./.loom/scripts/post-verdict.sh 1 approved abc --review-started $verdict_ts --body-file -
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "verdict: multiline bash -c argument executes" "$AGENT" \
    "bash -c './.loom/scripts/post-verdict.sh 1 approved abc --review-started $verdict_ts --body-file - <<EOF
y
EOF
git checkout nosuchref'" "$PC_REPO"
assert_deny_env "verdict: a file write before it could replace its script" "$AGENT" \
    "cat > .loom/scripts/post-verdict.sh <<'EOF'
x
EOF
./.loom/scripts/post-verdict.sh 1 approved abc --review-started $verdict_ts --body-file - <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "verdict: reached through a path other than [.]/.loom/scripts/post-verdict.sh" "$AGENT" \
    "../.loom/scripts/post-verdict.sh 1 approved abc --body-file - <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"

issue_ci_doc="./.loom/scripts/create-issue.sh --title t --label loom:triage --body 'line one
git checkout nosuchref
'"
assert_allow_env "create-issue.sh --body carries a checkout example" "$AGENT" "$issue_ci_doc" "$PC_REPO"
assert_allow_env "create-issue.sh without the leading ./ carries a checkout example" "$AGENT" \
    ".loom/scripts/create-issue.sh --title t --body 'line one
git checkout nosuchref
'" "$PC_REPO"
assert_allow_env "gh issue comment --body carries a checkout example" "$AGENT" \
    "gh issue comment 1 --body 'line one
git checkout nosuchref
'" "$PC_REPO"
assert_allow_env "gh pr create --body carries a checkout example" "$AGENT" \
    "gh pr create --title t --body 'line one
git checkout nosuchref
'" "$PC_REPO"
assert_deny_env "gh pr create: commit chained after the closing body quote" "$AGENT" \
    "gh pr create --body 'line one
line two' && git commit -m x" "$PC_REPO"
assert_deny_env "gh issue comment: PR checkout after a semicolon" "$AGENT" \
    "gh issue comment 1 --body 'line one
line two'; gh pr checkout 7" "$PC_REPO"
assert_deny_env "create-issue.sh: checkout on the line after the closing body quote" "$AGENT" \
    "./.loom/scripts/create-issue.sh --title t --body 'line one'
git checkout nosuchref" "$PC_REPO"
assert_deny_env "create-issue.sh: multiline bash -c argument executes" "$AGENT" \
    "bash -c './.loom/scripts/create-issue.sh --title t --body \"line one\"
git checkout nosuchref'" "$PC_REPO"
assert_deny_env "create-issue.sh: double-quoted body can expand, so it stays visible" "$AGENT" \
    "./.loom/scripts/create-issue.sh --title t --body \"line one
git checkout nosuchref\"" "$PC_REPO"
assert_deny_env "gh pr create: unquoted body is a command line" "$AGENT" \
    "gh pr create --title t --body line_one
git checkout nosuchref" "$PC_REPO"
assert_deny_env "gh pr create: command substitution in an option word stays visible" "$AGENT" \
    "gh pr create --title \"\$(git checkout nosuchref)\" --body 'line one
line two'" "$PC_REPO"
assert_deny_env "create-issue.sh reached through a path other than [.]/.loom/scripts" "$AGENT" \
    "../.loom/scripts/create-issue.sh --title t --body 'line one
git checkout nosuchref
'" "$PC_REPO"

issue_stdin_doc="gh issue create --title t --body-file - <<'EOF'
git checkout nosuchref
EOF"
assert_allow_env "gh issue create reads a checkout example from stdin" "$AGENT" "$issue_stdin_doc" "$PC_REPO"
assert_allow_env "gh issue create stdin form with a double-quoted title and a label" "$AGENT" \
    "gh issue create --title \"fix: thing\" --label loom:triage --body-file - <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "gh issue create: commit chained on the opener line" "$AGENT" \
    "gh issue create --title t --body-file - <<'EOF' && git commit -m x
y
EOF" "$PC_REPO"
assert_deny_env "gh issue create: checkout after the heredoc terminator" "$AGENT" \
    "gh issue create --title t --body-file - <<'EOF'
y
EOF
git checkout nosuchref" "$PC_REPO"
assert_deny_env "gh issue create: unquoted heredoc delimiter" "$AGENT" \
    "gh issue create --title t --body-file - <<EOF
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "gh issue create: heredoc fed to bash executes" "$AGENT" \
    "bash <<'EOF'
gh issue create --title t --body-file -
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "gh issue create: heredoc fed to python3 executes" "$AGENT" \
    "python3 - <<'EOF'
gh issue create --title t --body-file -
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "gh issue create: multiline bash -c argument executes" "$AGENT" \
    "bash -c 'gh issue create --title t --body-file - <<EOF
y
EOF
git checkout nosuchref'" "$PC_REPO"
assert_deny_env "gh issue create: --body-file names a path, not stdin" "$AGENT" \
    "gh issue create --title t --body-file notes.md <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "gh issue create: command substitution in an option word stays visible" "$AGENT" \
    "gh issue create --title \"\$(git checkout nosuchref)\" --body-file - <<'EOF'
y
EOF" "$PC_REPO"
# The delimiter is read from the FIRST `<<` on the line, so a `<` inside an
# option word could point that read at the word. The second shape is the
# bypass that would otherwise open: a one-space "terminator" found only after
# a real `git checkout`, hiding that line inside the masked block.
assert_deny_env "gh issue create: a '<' inside a quoted word misplaces the delimiter read" "$AGENT" \
    "gh issue create --title 'a<<' --body-file - <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "gh issue create: '<' in a quoted word plus a fake terminator after the real one" "$AGENT" \
    "gh issue create --title 'a<<' 'x' --body-file - <<'EOF'
y
EOF
git checkout nosuchref
 
" "$PC_REPO"
assert_deny_env "gh issue create: a file write before it could replace gh" "$AGENT" \
    "cat > gh <<'EOF'
x
EOF
gh issue create --title t --body-file - <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"

ci_stdin_doc="./.loom/scripts/create-issue.sh --title t --body-file - <<'EOF'
git checkout nosuchref
EOF"
assert_allow_env "create-issue.sh reads a checkout example from stdin" "$AGENT" "$ci_stdin_doc" "$PC_REPO"
assert_allow_env "create-issue.sh without the leading ./, with a single-quoted title" "$AGENT" \
    ".loom/scripts/create-issue.sh --title 'fix: thing' --body-file - <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "create-issue.sh: checkout after the heredoc terminator" "$AGENT" \
    "./.loom/scripts/create-issue.sh --title t --body-file - <<'EOF'
y
EOF
git checkout nosuchref" "$PC_REPO"
assert_deny_env "create-issue.sh: unquoted heredoc delimiter" "$AGENT" \
    "./.loom/scripts/create-issue.sh --title t --body-file - <<EOF
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "create-issue.sh: heredoc fed to bash executes" "$AGENT" \
    "bash <<'EOF'
./.loom/scripts/create-issue.sh --title t --body-file -
git checkout nosuchref
EOF" "$PC_REPO"

# --- #16098: the judge.md approval spelling, with double-quoted variables ------
# Same state as the #15504 block above. judge.md writes every approval as
# `post-verdict.sh <number> approved "$VERDICT_SHA" --review-started
# "$REVIEW_STARTED" --issue-body-sha "<N>=$ISSUE_HASH_N"`, because a Judge
# captures those values at review start, and #15504 admitted literals only --
# so the prescribed spelling was still denied in a primary checkout during an
# agent step. Inside double quotes a BARE name performs no substitution, no
# word splitting and no globbing, so it is admitted in the four value
# positions of the verdict opener and nowhere else; the deny rows below pin
# every neighbouring spelling that could execute back to deny.
vq='./.loom/scripts/post-verdict.sh'
vq_body="git checkout nosuchref
EOF"
assert_allow_env "verdict variable: --review-started takes a double-quoted variable" "$AGENT" \
    "$vq 1 approved abc --review-started \"\$REVIEW_STARTED\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_allow_env "verdict variable: --review-started takes a braced double-quoted variable" "$AGENT" \
    "$vq 1 approved abc --review-started \"\${REVIEW_STARTED}\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_allow_env "verdict variable: the judge.md approval spelling in every value position" "$AGENT" \
    "$vq 1 approved \"\$VERDICT_SHA\" --review-started \"\$REVIEW_STARTED\" --issue-body-sha \"7=\$ISSUE_HASH_7\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_allow_env "verdict variable: braced variables, a variable PR number and a variable issue number" "$AGENT" \
    "$vq \"\$N\" approved \"\$VERDICT_SHA\" --review-started \"\${REVIEW_STARTED}\" --issue-body-sha \"\$N=\${ISSUE_HASH_N}\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_allow_env "verdict variable: --issue-body-sha takes a double-quoted variable" "$AGENT" \
    "$vq 1 approved abc --issue-body-sha \"\$ISSUE_SHA\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_allow_env "verdict variable: --issue-body-sha mixes a variable number with a literal hash" "$AGENT" \
    "$vq 1 approved abc --issue-body-sha \"\$N=0123456789abcdef\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_allow_env "verdict variable: a variable sha on its own" "$AGENT" \
    "$vq 1 approved \"\$VERDICT_SHA\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_allow_env "verdict variable: variable flag values in either order, --issue-body-sha repeating" "$AGENT" \
    "$vq 1 approved abc --issue-body-sha \"7=\$ISSUE_HASH_7\" --review-started \"\$REVIEW_STARTED\" --issue-body-sha \"8=\$ISSUE_HASH_8\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_allow_env "verdict variable: literal and variable values side by side" "$AGENT" \
    "$vq 1 approved abc --review-started $verdict_ts --issue-body-sha \"7=\$ISSUE_HASH_7\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_allow_env "verdict variable: changes-requested with variable values" "$AGENT" \
    "$vq 1 changes-requested \"\$VERDICT_SHA\" --review-started \"\$REVIEW_STARTED\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_allow_env "verdict variable: without the leading ./" "$AGENT" \
    ".loom/scripts/post-verdict.sh \"\$N\" approved \"\$VERDICT_SHA\" --review-started \"\$REVIEW_STARTED\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_allow_env "verdict variable: a name may begin with an underscore and carry digits" "$AGENT" \
    "$vq 1 approved abc --review-started \"\$_REVIEW_STARTED_1\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_allow_env "verdict variable: a cat file-write block may follow the variable-valued opener" "$AGENT" \
    "$vq \"\$N\" approved \"\$VERDICT_SHA\" --review-started \"\$REVIEW_STARTED\" --body-file - <<'EOF'
$vq_body
cat > $PC_WT/examples.md <<'EOF'
git commit -m x
EOF" "$PC_REPO"
assert_deny_env "verdict variable: command substitution in a flag value" "$AGENT" \
    "$vq 1 approved abc --review-started \"\$(git checkout nosuchref)\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: backtick substitution in a flag value" "$AGENT" \
    "$vq 1 approved abc --review-started \"\`git checkout nosuchref\`\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: a :- modifier carrying command substitution" "$AGENT" \
    "$vq 1 approved abc --review-started \"\${REVIEW_STARTED:-\$(git checkout nosuchref)}\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: an array subscript carrying command substitution" "$AGENT" \
    "$vq 1 approved abc --review-started \"\${REVIEW_STARTED[\$(git checkout nosuchref)]}\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: command substitution adjacent after the variable" "$AGENT" \
    "$vq 1 approved abc --review-started \"\$REVIEW_STARTED\$(git checkout nosuchref)\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: backticks adjacent after the variable" "$AGENT" \
    "$vq 1 approved abc --review-started \"\$REVIEW_STARTED\`git checkout nosuchref\`\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: command substitution adjacent after a braced variable" "$AGENT" \
    "$vq 1 approved abc --review-started \"\${REVIEW_STARTED}\$(git checkout nosuchref)\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: arithmetic expansion" "$AGENT" \
    "$vq 1 approved abc --review-started \"\$((1+1))\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: command substitution in the positional sha" "$AGENT" \
    "$vq 1 approved \"\$(git checkout nosuchref)\" --review-started \"\$REVIEW_STARTED\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: command substitution in the PR number" "$AGENT" \
    "$vq \"\$(git checkout nosuchref)\" approved abc --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: command substitution inside --issue-body-sha" "$AGENT" \
    "$vq 1 approved abc --issue-body-sha \"7=\$(git checkout nosuchref)\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: unquoted variable reference in a flag value" "$AGENT" \
    "$vq 1 approved abc --review-started \$REVIEW_STARTED --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: unquoted variable reference in the positional sha" "$AGENT" \
    "$vq 1 approved \$VERDICT_SHA --body-file - <<'EOF'
$vq_body" "$PC_REPO"
# The masker requires the verdict opener to be the first non-blank line, so no
# assignment in the same command can establish an admitted variable -- with or
# without a live substitution on that earlier line.
assert_deny_env "verdict variable: an assignment on the line before the opener" "$AGENT" \
    "REVIEW_STARTED=$verdict_ts
$vq 1 approved abc --review-started \"\$REVIEW_STARTED\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: an assignment carrying command substitution on the line before the opener" "$AGENT" \
    "REVIEW_STARTED=\$(git checkout nosuchref)
$vq 1 approved abc --review-started \"\$REVIEW_STARTED\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: an assignment prefix on the opener line" "$AGENT" \
    "REVIEW_STARTED=x $vq 1 approved abc --review-started \"\$REVIEW_STARTED\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: a non-variable double-quoted timestamp" "$AGENT" \
    "$vq 1 approved abc --review-started \"not-a-ts\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: a double-quoted RFC 3339 timestamp is not a variable" "$AGENT" \
    "$vq 1 approved abc --review-started \"$verdict_ts\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: a non-hex --issue-body-sha composite" "$AGENT" \
    "$vq 1 approved abc --issue-body-sha \"7=zzzz\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: an --issue-body-sha composite with an empty hash" "$AGENT" \
    "$vq 1 approved abc --issue-body-sha \"7=\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: an indirect expansion" "$AGENT" \
    "$vq 1 approved abc --review-started \"\${!REVIEW_STARTED}\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: a length expansion" "$AGENT" \
    "$vq 1 approved abc --review-started \"\${#REVIEW_STARTED}\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: a :- modifier without command substitution" "$AGENT" \
    "$vq 1 approved abc --review-started \"\${REVIEW_STARTED:-x}\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: a variable in a flag name" "$AGENT" \
    "$vq 1 approved abc \"\$FLAG\" x --review-started \"\$REVIEW_STARTED\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: a blank inside the quotes" "$AGENT" \
    "$vq 1 approved abc --review-started \"\$REVIEW_STARTED \" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: two quoted variables glued together" "$AGENT" \
    "$vq 1 approved abc --review-started \"\$REVIEW_STARTED\"\"\$X\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: '<' after the variable name" "$AGENT" \
    "$vq 1 approved abc --review-started \"\$REVIEW_STARTED<<\" --body-file - <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: --body-file takes a variable, not stdin" "$AGENT" \
    "$vq 1 approved abc --review-started \"\$REVIEW_STARTED\" --body-file \"\$BODY\" <<'EOF'
$vq_body" "$PC_REPO"
assert_deny_env "verdict variable: commit chained on the opener line" "$AGENT" \
    "$vq 1 approved abc --review-started \"\$REVIEW_STARTED\" --body-file - <<'EOF' && git commit -m x
y
EOF" "$PC_REPO"
assert_deny_env "verdict variable: checkout after the heredoc terminator" "$AGENT" \
    "$vq 1 approved abc --review-started \"\$REVIEW_STARTED\" --body-file - <<'EOF'
y
EOF
git checkout nosuchref" "$PC_REPO"
assert_deny_env "verdict variable: unquoted heredoc delimiter" "$AGENT" \
    "$vq 1 approved abc --review-started \"\$REVIEW_STARTED\" --body-file - <<EOF
git checkout nosuchref
EOF" "$PC_REPO"
# The allowance is scoped to the verdict opener: the issue-filing and file-write
# openers take literal words only, as before.
assert_deny_env "gh issue create: a double-quoted variable title stays outside the allowance" "$AGENT" \
    "gh issue create --title \"\$TITLE\" --body-file - <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "create-issue.sh: a double-quoted variable title stays outside the allowance" "$AGENT" \
    "./.loom/scripts/create-issue.sh --title \"\$TITLE\" --body-file - <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"
assert_deny_env "cat: a double-quoted variable target stays outside the allowance" "$AGENT" \
    "cat > \"\$NOTES\" <<'EOF'
git checkout nosuchref
EOF" "$PC_REPO"

assert_allow_env "worktree.sh invocation is allowed" "$AGENT" "./.loom/scripts/worktree.sh 5" "$PC_REPO"
assert_allow_env "merge-pr.sh invocation is allowed" "$AGENT" "./.loom/scripts/merge-pr.sh 5" "$PC_REPO"
assert_allow_env "resync-installed.sh invocation is allowed" "$AGENT" "./.loom/scripts/resync-installed.sh" "$PC_REPO"

# --- #15483: LOOM_WORKSPACE narrows the guard to the workspace's own clone ---
# The dispatcher exports LOOM_SWEEP_ID and LOOM_WORKSPACE together. run_guard_env
# takes one assignment, so this block exports the sweep id for its duration and
# passes the workspace per invocation. Every case above ran with LOOM_WORKSPACE
# unset — the fail-closed half of the rule — so the two halves together cover
# each shape with and without the signal.
export LOOM_SWEEP_ID=step-builder-1-1
PC_WS="LOOM_WORKSPACE=$PC_REPO"
PC_FIXTURE=$(make_standalone_repo)
PC_OUTSIDE=$(mktemp -d 2>/dev/null)   # a cwd inside no repository at all
PC_NESTED="$PC_REPO/throwaway-clone"  # a second repository INSIDE the workspace dir
mkdir -p "$PC_NESTED"
git -C "$PC_NESTED" init -q >/dev/null 2>&1

# ALLOW: a repository other than the workspace's is out of scope
assert_allow_env "A: git commit in an independent repository (tool-call cwd) is allowed" "$PC_WS" \
    "git commit -q -m second" "$PC_FIXTURE"
assert_allow_env "cd <independent> && git commit from the workspace cwd is allowed" "$PC_WS" \
    "cd $PC_FIXTURE && git commit -q -m second" "$PC_REPO"
assert_allow_env "cd <independent> && git commit from a worktree cwd is allowed" "$PC_WS" \
    "cd $PC_FIXTURE && git commit -q -m second" "$PC_WT"
assert_allow_env "B: git -C <independent> commit from a cwd outside any repository is allowed" "$PC_WS" \
    "git -C $PC_FIXTURE commit -q -m second" "$PC_OUTSIDE"
assert_allow_env "git -C <independent> commit from the workspace cwd is allowed" "$PC_WS" \
    "git -C $PC_FIXTURE commit -q -m second" "$PC_REPO"
assert_allow_env "D: mkdir + init + commit of a directory that already exists is allowed" "$PC_WS" \
    "mkdir -p $PC_FIXTURE && cd $PC_FIXTURE && git init -q -b main && git commit --allow-empty -q -m first" "$PC_OUTSIDE"
assert_allow_env "git checkout -b in an independent repository is allowed" "$PC_WS" "git checkout -b x" "$PC_FIXTURE"
assert_allow_env "git switch -c in an independent repository is allowed" "$PC_WS" "git switch -c x" "$PC_FIXTURE"
assert_allow_env "a second repository nested inside the workspace directory is allowed" "$PC_WS" \
    "git commit -q -m second" "$PC_NESTED"

# DENY: the workspace's own primary checkout stays protected
assert_deny_env "F: git commit in the workspace primary is still denied" "$PC_WS" "git commit -m x" "$PC_REPO"
assert_deny_env "git checkout -b in the workspace primary is still denied" "$PC_WS" "git checkout -b x" "$PC_REPO"
assert_deny_env "git switch <branch> in the workspace primary is still denied" "$PC_WS" "git switch other" "$PC_REPO"
assert_deny_env "fetch-chain checkout in the workspace primary is still denied" "$PC_WS" \
    "git fetch origin pull/7/head:pr7 && git checkout pr7" "$PC_REPO"
assert_deny_env "gh pr checkout in the workspace primary is still denied" "$PC_WS" "gh pr checkout 7" "$PC_REPO"
assert_deny_env "git -C <workspace primary> commit from a worktree cwd is still denied" "$PC_WS" \
    "git -C $PC_REPO commit -m x" "$PC_WT"
assert_deny_env "git -C <workspace primary> commit from an independent repository is still denied" "$PC_WS" \
    "git -C $PC_REPO commit -m x" "$PC_FIXTURE"
assert_deny_env "cd <workspace primary> && git commit from a worktree cwd is still denied" "$PC_WS" \
    "cd $PC_REPO && git commit -m x" "$PC_WT"

# The workspace value may itself be a linked worktree (`loom-daemon spawn
# --worktree` exports the worktree): the clone behind it stays protected.
PC_WSWT="LOOM_WORKSPACE=$PC_WT"
assert_deny_env "LOOM_WORKSPACE naming a linked worktree still denies a commit in its clone" "$PC_WSWT" \
    "git commit -m x" "$PC_REPO"
assert_deny_env "LOOM_WORKSPACE naming a linked worktree still denies git -C <clone> commit" "$PC_WSWT" \
    "git -C $PC_REPO commit -m x" "$PC_WT"
assert_allow_env "LOOM_WORKSPACE naming a linked worktree allows a commit in that worktree" "$PC_WSWT" \
    "git commit -m x" "$PC_WT"
assert_allow_env "LOOM_WORKSPACE naming a linked worktree allows an independent repository" "$PC_WSWT" \
    "git commit -q -m second" "$PC_FIXTURE"
assert_deny_env "LOOM_WORKSPACE naming a repository makes THAT repository the protected one" \
    "LOOM_WORKSPACE=$PC_FIXTURE" "git commit -q -m second" "$PC_FIXTURE"

# A separate Git directory can live inside another repository's working tree.
PC_SEPARATE="$PC_OUTSIDE/workspace"
PC_SEPARATE_WT="$PC_OUTSIDE/linked"
git clone -q --separate-git-dir="$PC_FIXTURE/metadata" "$PC_REPO" "$PC_SEPARATE"
git -C "$PC_SEPARATE" worktree add -q --detach "$PC_SEPARATE_WT"
assert_deny_env "a workspace with a separate Git directory protects its primary checkout" \
    "LOOM_WORKSPACE=$PC_SEPARATE" "git commit -m x" "$PC_SEPARATE"
assert_allow_env "the independent repository containing workspace metadata is allowed" \
    "LOOM_WORKSPACE=$PC_SEPARATE" "git commit -m x" "$PC_FIXTURE"
assert_allow_env "a workspace with a separate Git directory allows its linked worktree" \
    "LOOM_WORKSPACE=$PC_SEPARATE" "git commit -m x" "$PC_SEPARATE_WT"
assert_deny_env "a linked workspace still protects its primary checkout with a separate Git directory" \
    "LOOM_WORKSPACE=$PC_SEPARATE_WT" "git commit -m x" "$PC_SEPARATE"
assert_deny_env "LOOM_WORKSPACE unset: a primary checkout with a separate Git directory is denied" \
    "" "git commit -m x" "$PC_SEPARATE"

# --- #15499: a root the machine workspace registry lists is protected too ---
# On a multi-workspace host a sibling Loom workspace's primary clone is "a
# repository other than LOOM_WORKSPACE's" — exactly the #15483 allowance above
# — yet a stray commit there parks it off the default branch as surely as in
# the agent's own. The guard consults the daemon's registry only at that point
# (LOOM_WORKSPACES_PATH, exported above to a scratch file), and identifies a
# registered root by its Git common directory, never by its path string.
PC_SIBLING="$PC_OUTSIDE/sibling"          # a registered sibling's primary clone
PC_SIBLING_WT="$PC_OUTSIDE/sibling-wt"    # a linked worktree of that clone
git clone -q "$PC_REPO" "$PC_SIBLING" >/dev/null 2>&1
git -C "$PC_SIBLING" branch other >/dev/null 2>&1
git -C "$PC_SIBLING" worktree add -q --detach "$PC_SIBLING_WT" >/dev/null 2>&1
pc_registry() {   # list exactly the given roots in the scratch registry
    jq -n --args '{version: 1, workspaces: [$ARGS.positional[] | {root: ., weight: 1}]}' "$@" \
        > "$LOOM_WORKSPACES_PATH"
}
# run_guard_env takes one assignment; this takes any number ahead of the hook.
pc_check() {   # $1 = deny|allow, $2 = description, $3 = hook output, $4 = exit code, $5 = FAIL context
    local want="$1" desc="$2" out="$3" code="${4:-0}" ctx="${5:-}" got=none
    if echo "$out" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1; then
        got=deny
    elif [[ $code -eq 0 ]] && ! echo "$out" | jq -e '.hookSpecificOutput.permissionDecision' >/dev/null 2>&1; then
        got=allow
    fi
    TOTAL=$((TOTAL + 1))
    if [[ "$got" == "$want" ]]; then
        PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: $desc"
    else
        FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: $desc"
        [[ -n "$ctx" ]] && echo -e "       $ctx"
        echo -e "       Expected: $want (exit $code); got: $got"
        echo -e "       $out"
    fi
}
pc_verdict() {   # $1 = deny|allow, $2 = description, $3 = command, $4 = cwd, $5... = VAR=value
    local want="$1" desc="$2" cmd="$3" cwd="$4" out code=0
    shift 4
    out=$(make_input "$cmd" "$cwd" | env "$@" "$GUARD" 2>&1) || code=$?
    pc_check "$want" "$desc" "$out" "$code" "Command: $cmd (env: $*, cwd: $cwd)"
}

# DENY: a registered sibling's primary clone, LOOM_WORKSPACE naming repo A
pc_registry "$PC_SIBLING"
assert_deny_env "registered sibling: git commit in its primary is denied" "$PC_WS" \
    "git commit -q -m second" "$PC_SIBLING"
assert_deny_env "registered sibling: git switch <branch> in its primary is denied" "$PC_WS" \
    "git switch other" "$PC_SIBLING"
assert_deny_env "registered sibling: git checkout <branch> in its primary is denied" "$PC_WS" \
    "git checkout other" "$PC_SIBLING"
assert_deny_env "registered sibling: git checkout -b in its primary is denied" "$PC_WS" \
    "git checkout -b x" "$PC_SIBLING"
assert_deny_env "registered sibling: gh pr checkout in its primary is denied" "$PC_WS" \
    "gh pr checkout 7" "$PC_SIBLING"
assert_deny_env "registered sibling: cd <sibling> && git commit from the workspace cwd is denied" "$PC_WS" \
    "cd $PC_SIBLING && git commit -q -m second" "$PC_REPO"
assert_deny_env "registered sibling: git -C <sibling> commit from a worktree cwd is denied" "$PC_WS" \
    "git -C $PC_SIBLING commit -q -m second" "$PC_WT"
assert_deny_env "registered sibling: LOOM_WORKSPACE naming a linked worktree still denies it" \
    "LOOM_WORKSPACE=$PC_WT" "git commit -q -m second" "$PC_SIBLING"

# ALLOW: everything that was out of scope stays out of scope
assert_allow_env "registered sibling: an unregistered independent repository is still allowed" "$PC_WS" \
    "git commit -q -m second" "$PC_FIXTURE"
assert_allow_env "registered sibling: the unregistered repository nested in the workspace is still allowed" \
    "$PC_WS" "git commit -q -m second" "$PC_NESTED"
assert_allow_env "registered sibling: a commit inside the sibling's own linked worktree is allowed" "$PC_WS" \
    "git commit -q -m second" "$PC_SIBLING_WT"
assert_allow_env "registered sibling: a file restore in the sibling primary is allowed" "$PC_WS" \
    "git checkout -- somefile" "$PC_SIBLING"
assert_allow_env "registered sibling: a return to the default branch in the sibling primary is allowed" \
    "$PC_WS" "git checkout $DEFAULT_BR" "$PC_SIBLING"
assert_allow_env "registered sibling: read-only git in the sibling primary is allowed" "$PC_WS" \
    "git status" "$PC_SIBLING"

# ADDED to the workspace's own protection, not substituted for it
assert_deny_env "registered sibling: the workspace's own primary is still denied" "$PC_WS" \
    "git commit -m x" "$PC_REPO"
assert_deny_env "registered sibling: git -C <workspace primary> commit from the sibling is still denied" \
    "$PC_WS" "git -C $PC_REPO commit -m x" "$PC_SIBLING"

# LOOM_WORKSPACES_PATH is the seam (and what keeps this suite off the real
# registry): pointed elsewhere, the sibling is a stranger again.
pc_verdict allow "LOOM_WORKSPACES_PATH naming another file: the sibling is allowed" \
    "git commit -q -m second" "$PC_SIBLING" "LOOM_WORKSPACE=$PC_REPO" \
    "LOOM_WORKSPACES_PATH=$PC_REGISTRY_DIR/none.json"
pc_verdict deny "LOOM_WORKSPACES_PATH naming the listing: the sibling is denied" \
    "git commit -q -m second" "$PC_SIBLING" "LOOM_WORKSPACE=$PC_REPO" \
    "LOOM_WORKSPACES_PATH=$LOOM_WORKSPACES_PATH"

# With LOOM_WORKSPACES_PATH unset the registry is ~/.loom/workspaces.json —
# the daemon's own default — and is honoured the same way.
PC_HOME="$PC_REGISTRY_DIR/home"
mkdir -p "$PC_HOME/.loom"
pc_registry "$PC_SIBLING"
cp "$LOOM_WORKSPACES_PATH" "$PC_HOME/.loom/workspaces.json"
pc_code=0
pc_out=$( unset LOOM_WORKSPACES_PATH; make_input "git commit -q -m second" "$PC_SIBLING" \
    | HOME="$PC_HOME" LOOM_WORKSPACE="$PC_REPO" "$GUARD" 2>&1 ) || pc_code=$?
pc_check deny "LOOM_WORKSPACES_PATH unset: a root under the default ~/.loom path is denied" "$pc_out" "$pc_code" \
    "Command: git commit -q -m second (HOME=$PC_HOME, cwd: $PC_SIBLING)"
: > "$PC_HOME/.loom/workspaces.json"
pc_code=0
pc_out=$( unset LOOM_WORKSPACES_PATH; make_input "git commit -q -m second" "$PC_SIBLING" \
    | HOME="$PC_HOME" LOOM_WORKSPACE="$PC_REPO" "$GUARD" 2>&1 ) || pc_code=$?
pc_check allow "LOOM_WORKSPACES_PATH unset: an empty default registry protects nothing extra" "$pc_out" "$pc_code" \
    "Command: git commit -q -m second (HOME=$PC_HOME, cwd: $PC_SIBLING)"
unset pc_out pc_code

# A missing, unreadable or malformed registry means "no extra roots": the
# stranger stays allowed exactly as on main, the workspace's own protection is
# untouched, and nothing reaches hook-errors.log (the hook logs errors there,
# not to stderr). Where a shape could carry the sibling's root it does, so a
# lenient parser would turn these allows into denies.
#
# The log these cases watch is a PRIVATE one. The guard writes hook errors to
# <consumer root>/.loom/logs, and without LOOM_PROJECT_ROOT that is this
# repository's own .loom/logs — one file shared by every guard suite, which
# run-ci-suites.sh runs concurrently. test-guard-destructive-rm-scope.sh sits
# in the same shard and deliberately drives the guard from a cwd that does not
# exist ("cwd does not exist: /opt/vendor"), so counting lines in the shared
# file failed whenever one of its writes landed inside this window.
# LOOM_PROJECT_ROOT only names the log directory (it decides no verdict), so
# pointing it at a scratch root makes "nothing was logged" a statement about
# these invocations alone.
PC_LOGROOT="$PC_REGISTRY_DIR/logroot"
mkdir -p "$PC_LOGROOT"
pc_hookerr="$PC_LOGROOT/.loom/logs/hook-errors.log"
pc_bad_registry() {   # $1 = shape; rewrites the scratch registry in that shape
    local shape="$1"
    [[ -d "$LOOM_WORKSPACES_PATH" ]] && rmdir "$LOOM_WORKSPACES_PATH"
    rm -f "$LOOM_WORKSPACES_PATH"
    case "$shape" in
        missing) ;;
        unreadable) mkdir "$LOOM_WORKSPACES_PATH" ;;   # unparseable for every user, root included
        empty) : > "$LOOM_WORKSPACES_PATH" ;;
        truncated) printf '{"version": 1, "workspaces": [{"root": "%s"' "$PC_SIBLING" > "$LOOM_WORKSPACES_PATH" ;;
        not-json) printf 'not json at all' > "$LOOM_WORKSPACES_PATH" ;;
        wrong-shape) printf '{"workspaces": "%s"}' "$PC_SIBLING" > "$LOOM_WORKSPACES_PATH" ;;
        bare-array) printf '[{"root": "%s"}]' "$PC_SIBLING" > "$LOOM_WORKSPACES_PATH" ;;
        rootless) printf '%s' '{"workspaces": [{}, {"weight": 1}, {"root": 42}, {"root": ""}, {"root": "relative"}]}' \
            > "$LOOM_WORKSPACES_PATH" ;;
    esac
}
for _pc_shape in missing unreadable empty truncated not-json wrong-shape bare-array rootless; do
    pc_bad_registry "$_pc_shape"
    _pc_err_before="$( [[ -f "$pc_hookerr" ]] && wc -l < "$pc_hookerr" || echo 0 )"
    pc_verdict allow "bad registry ($_pc_shape): the sibling is allowed, as on main" \
        "git commit -q -m second" "$PC_SIBLING" "$PC_WS" "LOOM_PROJECT_ROOT=$PC_LOGROOT"
    pc_verdict deny "bad registry ($_pc_shape): the workspace's own primary is still denied" \
        "git commit -m x" "$PC_REPO" "$PC_WS" "LOOM_PROJECT_ROOT=$PC_LOGROOT"
    _pc_err_after="$( [[ -f "$pc_hookerr" ]] && wc -l < "$pc_hookerr" || echo 0 )"
    TOTAL=$((TOTAL + 1))
    if [[ "$_pc_err_before" -eq "$_pc_err_after" ]]; then
        PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: bad registry ($_pc_shape): no hook error"
    else
        FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: bad registry ($_pc_shape): no hook error"
        echo "       hook-errors.log grew by:"; tail -n +"$((_pc_err_before + 1))" "$pc_hookerr"
    fi
done
unset _pc_shape _pc_err_before _pc_err_after

# Edge: an entry that no longer exists on disk is skipped; the rest still count.
pc_registry "$PC_OUTSIDE/removed-long-ago" "$PC_SIBLING"
assert_deny_env "stale entry: a registered sibling beside a root that no longer exists is denied" "$PC_WS" \
    "git commit -q -m second" "$PC_SIBLING"
pc_registry "$PC_OUTSIDE/removed-long-ago"
assert_allow_env "stale entry: a registry of only missing roots protects nothing extra" "$PC_WS" \
    "git commit -q -m second" "$PC_SIBLING"

# Edge: a symlinked root — identity is the Git directory, not the path string.
PC_LINK="$PC_OUTSIDE/sibling-link"
ln -s "$PC_SIBLING" "$PC_LINK"
pc_registry "$PC_LINK"
assert_deny_env "symlinked root: the clone behind the link is denied by its real path" "$PC_WS" \
    "git commit -q -m second" "$PC_SIBLING"
assert_deny_env "symlinked root: and reached through the link" "$PC_WS" \
    "git commit -q -m second" "$PC_LINK"

# Edge: a registry root that is itself a linked worktree path — the clone
# behind it is protected, the worktree itself stays allowed (as for
# LOOM_WORKSPACE naming a linked worktree, above).
pc_registry "$PC_SIBLING_WT"
assert_deny_env "registered linked worktree: a commit in the clone behind it is denied" "$PC_WS" \
    "git commit -q -m second" "$PC_SIBLING"
assert_allow_env "registered linked worktree: a commit inside the worktree is allowed" "$PC_WS" \
    "git commit -q -m second" "$PC_SIBLING_WT"

# Edge: a registered root with a separate Git directory (.git is a file, so the
# directory identity must be resolved rather than compared) — and the
# repository merely holding that metadata stays a stranger.
pc_registry "$PC_SEPARATE"
assert_deny_env "registered separate Git dir: its primary checkout is denied" "$PC_WS" \
    "git commit -m x" "$PC_SEPARATE"
assert_allow_env "registered separate Git dir: the repository holding that metadata is allowed" "$PC_WS" \
    "git commit -m x" "$PC_FIXTURE"

# Cost: the registry is read only once a command has matched the mutation
# prefilter AND resolved to a primary checkout outside LOOM_WORKSPACE — so the
# workspace's own primary, a worktree, and a non-mutation command never pay for
# it. A FIFO as the registry path blocks any reader, so a prompt verdict proves
# no read happened (the denies above are the positive control).
pc_registry
PC_FIFO="$PC_REGISTRY_DIR/registry.fifo"
mkfifo "$PC_FIFO"
pc_no_read() {   # $1 = description, $2 = command, $3 = cwd: the hook must finish unaided
    local desc="$1" cmd="$2" cwd="$3" rc="$PC_REGISTRY_DIR/rc" i
    rm -f "$rc"
    # This shell is the FIFO's only holder, so the release below can never
    # block, and closing fd 3 is the EOF that ends a reader for good.
    exec 3<>"$PC_FIFO"
    ( exec 3>&-; make_input "$cmd" "$cwd" | env LOOM_WORKSPACE="$PC_REPO" LOOM_WORKSPACES_PATH="$PC_FIFO" \
        "$GUARD" >"$PC_REGISTRY_DIR/out" 2>&1 || true; : > "$rc" ) &
    for ((i = 0; i < 100; i++)); do [[ -f "$rc" ]] && break; sleep 0.1; done
    TOTAL=$((TOTAL + 1))
    if [[ -f "$rc" ]]; then
        PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: $desc"
    else
        echo '{}' > "$PC_FIFO"   # release a reader that must never have opened the registry
        FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: $desc"
        echo -e "       The hook blocked reading the registry: $cmd (cwd: $cwd)"
    fi
    exec 3>&-
    wait
}
pc_no_read "no registry read: the workspace's own primary (denied by LOOM_WORKSPACE alone)" \
    "git commit -m x" "$PC_REPO"
pc_no_read "no registry read: a commit inside a linked worktree" "git commit -m x" "$PC_WT"
pc_no_read "no registry read: a non-mutation command in a stranger's primary" "git status" "$PC_SIBLING"
pc_no_read "no registry read: quoted text mentioning git commit" "echo 'git commit -m x'" "$PC_SIBLING"

# FAIL CLOSED: an unusable LOOM_WORKSPACE keeps the wider rule (any primary checkout)
assert_deny_env "LOOM_WORKSPACE unset: a commit in an independent repository is still denied" "" \
    "git commit -q -m second" "$PC_FIXTURE"
assert_deny_env "LOOM_WORKSPACE unset: git -C <independent> commit is still denied" "" \
    "git -C $PC_FIXTURE commit -q -m second" "$PC_OUTSIDE"
assert_deny_env "LOOM_WORKSPACE empty: a commit in an independent repository is still denied" "LOOM_WORKSPACE=" \
    "git commit -q -m second" "$PC_FIXTURE"
assert_deny_env "LOOM_WORKSPACE naming a missing directory: an independent repository is still denied" \
    "LOOM_WORKSPACE=$PC_OUTSIDE/no-such-dir" "git commit -q -m second" "$PC_FIXTURE"
assert_deny_env "LOOM_WORKSPACE relative: an independent repository is still denied" "LOOM_WORKSPACE=." \
    "git commit -q -m second" "$PC_FIXTURE"
assert_deny_env "LOOM_WORKSPACE naming a directory outside any repository: an independent repository is still denied" \
    "LOOM_WORKSPACE=$PC_OUTSIDE" "git commit -q -m second" "$PC_FIXTURE"
PC_BARE="$PC_OUTSIDE/bare.git"   # a repository with no working tree at all
git init -q --bare "$PC_BARE" >/dev/null 2>&1
assert_deny_env "LOOM_WORKSPACE naming a bare repository: an independent repository is still denied" \
    "LOOM_WORKSPACE=$PC_BARE" "git commit -q -m second" "$PC_FIXTURE"
assert_deny_env "LOOM_WORKSPACE naming a bare repository: a workspace's primary checkout is still denied" \
    "LOOM_WORKSPACE=$PC_BARE" "git commit -m x" "$PC_REPO"
assert_allow_env "a directory the same command creates does not exist at scan time: not scanned" "" \
    "mkdir -p $PC_OUTSIDE/fresh && cd $PC_OUTSIDE/fresh && git init -q -b main && git commit --allow-empty -q -m first" "$PC_OUTSIDE"

unset LOOM_SWEEP_ID
rm -rf "$PC_OUTSIDE" "$PC_FIXTURE" "$PC_NESTED"

# --- not an agent step / toggle off ---
assert_allow_env "operator session (no agent env) is untouched" "" "git commit -m x" "$PC_REPO"
TOTAL=$((TOTAL + 1))
PC_OUT=$(make_input "git commit -m x" "$PC_REPO" | env LOOM_SWEEP_ID=s LOOM_GUARD_PRIMARY_CHECKOUT_MUTATION=0 "$GUARD" 2>&1) || true
if ! echo "$PC_OUT" | jq -e '.hookSpecificOutput.permissionDecision' >/dev/null 2>&1; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: toggle off via env allows"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: toggle off via env allows: $PC_OUT"
fi

# --- #16371: a role-runner step is an agent step too ---
# The role runner starts every tick in the workspace's PRIMARY checkout
# (role_runner/launch.rs: current_dir(workspace_root)) and exports LOOM_WORKSPACE,
# LOOM_ROLE and LOOM_RUNTIME into it — never LOOM_SWEEP_ID or LOOM_WORKTREE_PATH,
# the two markers this guard gated on. So a reviewer that fetched a PR head and
# ran `git checkout prN` in the cwd it was given was allowed, and the primary
# checkout stayed parked on that PR branch (three chip checkouts, 17–22 h).
# LOOM_WORKSPACE is the third marker: every Loom-spawned session exports it
# (sweep dispatch, role-runner tick, tmux/MOM launch, phase run) and an
# operator's interactive session has none. LOOM_SWEEP_ID is unset here.
RR_ENV=(LOOM_WORKSPACE="$PC_REPO" LOOM_ROLE=ratification-ee LOOM_RUNTIME=claude)
pc_verdict deny "role-runner step: git commit in the primary is denied" "git commit -m x" "$PC_REPO" "${RR_ENV[@]}"
pc_verdict deny "role-runner step: git fetch :prN && git checkout prN in the primary is denied" \
    "git fetch origin pull/7/head:pr7 && git checkout pr7" "$PC_REPO" "${RR_ENV[@]}"
pc_verdict deny "role-runner step: git checkout <branch> in the primary is denied" "git checkout other" "$PC_REPO" "${RR_ENV[@]}"
pc_verdict deny "role-runner step: git checkout <sha> in the primary is denied" \
    "git checkout $(git -C "$PC_REPO" rev-parse HEAD)" "$PC_REPO" "${RR_ENV[@]}"
pc_verdict deny "role-runner step: git switch <branch> in the primary is denied" "git switch other" "$PC_REPO" "${RR_ENV[@]}"
pc_verdict deny "role-runner step: gh pr checkout in the primary is denied" "gh pr checkout 7" "$PC_REPO" "${RR_ENV[@]}"
pc_verdict deny "role-runner step: git -C <primary> checkout from a worktree cwd is denied" \
    "git -C $PC_REPO checkout other" "$PC_WT" "${RR_ENV[@]}"
pc_verdict deny "role-runner step: cd <primary> && git commit from a worktree cwd is denied" \
    "cd $PC_REPO && git commit -m x" "$PC_WT" "${RR_ENV[@]}"
# #17149: the same through a -C operand the scan cannot resolve, and a pushd.
pc_verdict deny "role-runner step: git -C \"\$PRIMARY\" commit from a worktree cwd is denied" \
    "git -C \"\$PRIMARY\" commit -m x" "$PC_WT" "${RR_ENV[@]}"
pc_verdict deny "role-runner step: pushd <primary> >/dev/null && git commit from a worktree cwd is denied" \
    "pushd $PC_REPO >/dev/null && git commit -m x" "$PC_WT" "${RR_ENV[@]}"
pc_verdict deny "role-runner step: LOOM_WORKSPACE alone (no role or runtime) marks the step" \
    "git checkout other" "$PC_REPO" "LOOM_WORKSPACE=$PC_REPO"
pc_verdict deny "role-runner step: an unusable LOOM_WORKSPACE value still marks the step (fail closed)" \
    "git checkout other" "$PC_REPO" "LOOM_WORKSPACE=." "LOOM_ROLE=judge"
# The deny a reviewer sees names the sanctioned way to read a PR tree.
RR_OUT=$(make_input "git checkout pr7" "$PC_REPO" | env "${RR_ENV[@]}" "$GUARD" 2>&1) || true
TOTAL=$((TOTAL + 1))
if echo "$RR_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason' | grep -q 'pr-worktree.sh <PR>' \
   && echo "$RR_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason' | grep -q 'git show'; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: role-runner deny names pr-worktree.sh and git show"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: role-runner deny names pr-worktree.sh and git show: $RR_OUT"
fi

pc_verdict allow "role-runner step: git checkout main in the primary is allowed" "git checkout main" "$PC_REPO" "${RR_ENV[@]}"
pc_verdict allow "role-runner step: git checkout -B main origin/main (the Auditor's refresh) is allowed" \
    "git checkout -B main origin/main" "$PC_REPO" "${RR_ENV[@]}"
pc_verdict allow "role-runner step: a file restore in the primary is allowed" "git checkout -- somefile" "$PC_REPO" "${RR_ENV[@]}"
pc_verdict allow "role-runner step: git show <ref>:<path> in the primary is allowed" "git show other:somefile" "$PC_REPO" "${RR_ENV[@]}"
pc_verdict allow "role-runner step: a fetch and git show FETCH_HEAD in the primary is allowed" \
    "git fetch origin pull/7/head && git show FETCH_HEAD:somefile" "$PC_REPO" "${RR_ENV[@]}"
pc_verdict allow "role-runner step: pr-worktree.sh from the primary is allowed" "./.loom/scripts/pr-worktree.sh 7" "$PC_REPO" "${RR_ENV[@]}"
pc_verdict allow "role-runner step: git commit inside a linked worktree is allowed" "git commit -m x" "$PC_WT" "${RR_ENV[@]}"
pc_verdict allow "role-runner step: git checkout <branch> inside a linked worktree is allowed" "git checkout other" "$PC_WT" "${RR_ENV[@]}"
pc_verdict allow "role-runner step: gh pr checkout inside a linked worktree is allowed" "gh pr checkout 7" "$PC_WT" "${RR_ENV[@]}"
pc_verdict allow "role-runner step: git -C <worktree> commit from the primary cwd is allowed" \
    "git -C $PC_WT commit -m x" "$PC_REPO" "${RR_ENV[@]}"
pc_verdict allow "role-runner step: LOOM_WORKSPACE naming a linked worktree allows a commit there" \
    "git commit -m x" "$PC_WT" "LOOM_WORKSPACE=$PC_WT" "LOOM_ROLE=judge"
pc_verdict allow "role-runner step: LOOM_GUARD_PRIMARY_CHECKOUT_MUTATION=0 still opts out" \
    "git checkout other" "$PC_REPO" "${RR_ENV[@]}" "LOOM_GUARD_PRIMARY_CHECKOUT_MUTATION=0"

# The predicate widened, the operator's session did not: no dispatcher marker.
pc_verdict allow "operator session git checkout <branch> (no agent env) is untouched" "git checkout other" "$PC_REPO"
pc_verdict allow "operator session git switch <branch> (no agent env) is untouched" "git switch other" "$PC_REPO"

PC_CFG=$(make_wt_repo_linked)
mkdir -p "$PC_CFG/.loom"
printf '%s' '{"guards":{"primaryCheckoutMutation":false}}' > "$PC_CFG/.loom/config.json"
assert_allow_env "toggle off via config allows" "$AGENT" "git commit -m x" "$PC_CFG"

rm -rf "$PC_REPO" "$PC_CFG" "$PC_REGISTRY_DIR"
echo ""
print_summary
